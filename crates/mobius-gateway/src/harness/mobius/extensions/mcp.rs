//! Remote Streamable HTTP MCP client and `mobius::middleware::tools::Tool` adapter.

use std::sync::Arc;

use hyper::Method;
use hyper::header::{HeaderName, HeaderValue};
use mobius::backend::model::ToolDefinition;
use mobius::middleware::extensions::ConnectorWritePolicy;
use mobius::middleware::tools::{
    ApprovalRequirement, ExecutionMode, Tool, ToolContext, ToolExposure,
};
use mobius::protocol::{ContentPart, ToolContent, ToolResponse};
use mobius::{BoxFuture, Error as MobiusError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use super::credentials::ConnectorCredentialStore;
use super::{http, oauth};
use crate::wire::{ConnectorAuthSpec, ExtensionToolRecord};
use crate::{Error, Result};

const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const MCP_SESSION_HEADER: &str = "mcp-session-id";
const MAX_TOOLS_PER_CONNECTOR: usize = 128;
const MAX_TOOL_NAME_BYTES: usize = 64;
const MAX_TOOL_OUTPUT_CHARS: usize = 64_000;

/// One discovered remote MCP tool persisted on an installed Connector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DiscoveredMcpTool {
    pub(crate) remote_name: Arc<str>,
    pub(crate) exposed_name: Arc<str>,
    pub(crate) description: Arc<str>,
    pub(crate) parameters: Value,
    pub(crate) read_only: bool,
}

impl DiscoveredMcpTool {
    pub(crate) fn to_record(&self) -> ExtensionToolRecord {
        ExtensionToolRecord {
            name: Arc::clone(&self.exposed_name),
            description: Arc::clone(&self.description),
            read_only: self.read_only,
        }
    }
}

/// Discovers tools from a remote Streamable HTTP MCP server (`initialize` + `tools/list`).
pub(crate) async fn list_tools(
    mcp_url: &str,
    connector_name: &str,
    auth_spec: &ConnectorAuthSpec,
    secret: Option<&str>,
) -> Result<Vec<DiscoveredMcpTool>> {
    let url = http::validate_remote_url(mcp_url, false)?;
    let auth_header = secret
        .map(|token| oauth::auth_header(auth_spec, token))
        .transpose()?;
    let session_id = initialize_session(&url, auth_header.as_ref(), secret).await?;

    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    let mut request_id: u64 = 2;
    loop {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let payload = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "tools/list",
            "params": params,
        });
        request_id += 1;
        let result = post_rpc(
            &url,
            &payload,
            auth_header.as_ref(),
            session_id.as_deref(),
            secret,
        )
        .await?;
        let Some(entries) = result.get("tools").and_then(Value::as_array) else {
            break;
        };
        for entry in entries {
            if tools.len() >= MAX_TOOLS_PER_CONNECTOR {
                break;
            }
            let Some(remote_name) = entry
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(1_024)
                .collect::<String>();
            let parameters = normalize_schema(entry.get("inputSchema"));
            // Fail closed: tools without an explicit readOnlyHint = true are treated as writes.
            let read_only = entry
                .pointer("/annotations/readOnlyHint")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let exposed_name = exposed_tool_name(connector_name, remote_name, tools.len());
            tools.push(DiscoveredMcpTool {
                remote_name: remote_name.into(),
                exposed_name: exposed_name.into(),
                description: description.into(),
                parameters,
                read_only,
            });
        }
        if tools.len() >= MAX_TOOLS_PER_CONNECTOR {
            break;
        }
        cursor = result
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    Ok(tools)
}

/// Host-side `Tool` adapter that executes a remote MCP tool outside the agent sandbox.
pub(crate) struct RemoteMcpTool {
    definition: Arc<ToolDefinition>,
    mcp_url: Arc<str>,
    remote_name: Arc<str>,
    auth_spec: Arc<ConnectorAuthSpec>,
    auth_key: Arc<str>,
    credentials: Arc<ConnectorCredentialStore>,
    read_only: bool,
    write_policy: ConnectorWritePolicy,
}

impl RemoteMcpTool {
    pub(crate) fn build(
        tool: &DiscoveredMcpTool,
        mcp_url: Arc<str>,
        auth_spec: Arc<ConnectorAuthSpec>,
        auth_key: Arc<str>,
        credentials: Arc<ConnectorCredentialStore>,
        write_policy: ConnectorWritePolicy,
    ) -> Self {
        let definition = Arc::new(ToolDefinition {
            name: tool.exposed_name.to_string(),
            description: tool.description.to_string(),
            parameters: tool.parameters.clone(), // rules-allow: ToolDefinition owns its JSON schema once per prepared Bot
        });
        Self {
            definition,
            mcp_url,
            remote_name: Arc::clone(&tool.remote_name),
            auth_spec,
            auth_key,
            credentials,
            read_only: tool.read_only,
            write_policy,
        }
    }

    async fn invoke(&self, arguments: Value) -> mobius::Result<ToolResponse> {
        let url = http::validate_remote_url(&self.mcp_url, false)
            .map_err(|error| MobiusError::Tool(error.to_string()))?;
        let token = oauth::resolve_api_token(&self.credentials, &self.auth_key, false)
            .await
            .map_err(|error| MobiusError::Tool(error.to_string()))?;
        if !matches!(*self.auth_spec, ConnectorAuthSpec::None) && token.is_none() {
            return Ok(ToolResponse::Completed {
                content: text_content(
                    "This connector is disconnected. Reconnect it in Connectors settings.".into(),
                ),
                is_error: true,
            });
        }
        match self
            .invoke_with_token(&url, token.as_deref(), &arguments)
            .await
        {
            Ok(response) => Ok(response),
            Err(McpCallError::Unauthorized) => {
                // Retry once after forcing an OAuth token refresh.
                let refreshed = oauth::resolve_api_token(&self.credentials, &self.auth_key, true)
                    .await
                    .map_err(|error| MobiusError::Tool(error.to_string()))?;
                match self
                    .invoke_with_token(&url, refreshed.as_deref(), &arguments)
                    .await
                {
                    Ok(response) => Ok(response),
                    Err(error) => Ok(ToolResponse::Completed {
                        content: text_content(error.message()),
                        is_error: true,
                    }),
                }
            }
            Err(error) => Ok(ToolResponse::Completed {
                content: text_content(error.message()),
                is_error: true,
            }),
        }
    }

    async fn invoke_with_token(
        &self,
        url: &Url,
        token: Option<&str>,
        arguments: &Value,
    ) -> std::result::Result<ToolResponse, McpCallError> {
        let auth_header = token
            .map(|secret| oauth::auth_header(&self.auth_spec, secret))
            .transpose()
            .map_err(|error| McpCallError::Other(error.to_string()))?;
        let session_id = initialize_session_raw(url, auth_header.as_ref(), token).await?;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": &*self.remote_name,
                "arguments": arguments,
            }
        });
        let result = post_rpc_raw(
            url,
            &payload,
            auth_header.as_ref(),
            session_id.as_deref(),
            token,
        )
        .await?;
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = format_tool_result(&result);
        Ok(ToolResponse::Completed {
            content: text_content(text),
            is_error,
        })
    }
}

fn text_content(text: String) -> ToolContent {
    ToolContent(vec![ContentPart::Text { text }])
}

impl Tool for RemoteMcpTool {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &self.definition
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Deferred
    }

    fn execution_mode(&self) -> ExecutionMode {
        if self.read_only {
            ExecutionMode::Parallel
        } else {
            ExecutionMode::Exclusive
        }
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn approval(&self) -> ApprovalRequirement {
        if self.read_only {
            ApprovalRequirement::Never
        } else {
            match self.write_policy {
                ConnectorWritePolicy::Allow => ApprovalRequirement::Never,
                ConnectorWritePolicy::Ask | ConnectorWritePolicy::ReadOnly => {
                    ApprovalRequirement::Always
                }
            }
        }
    }

    fn call(
        &self,
        _context: ToolContext,
        arguments: Value,
    ) -> BoxFuture<'_, mobius::Result<ToolResponse>> {
        Box::pin(async move { self.invoke(arguments).await })
    }
}

enum McpCallError {
    Unauthorized,
    Other(String),
}

impl McpCallError {
    fn message(self) -> String {
        match self {
            Self::Unauthorized => {
                "Connector authentication expired or was revoked. Reconnect it in Connectors settings.".into()
            }
            Self::Other(msg) => msg,
        }
    }
}

async fn initialize_session(
    url: &Url,
    auth_header: Option<&(HeaderName, HeaderValue)>,
    secret: Option<&str>,
) -> Result<Option<String>> {
    initialize_session_raw(url, auth_header, secret)
        .await
        .map_err(|error| Error::Invalid(error.message()))
}

async fn initialize_session_raw(
    url: &Url,
    auth_header: Option<&(HeaderName, HeaderValue)>,
    secret: Option<&str>,
) -> std::result::Result<Option<String>, McpCallError> {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "mobius", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    let mut headers = Vec::new();
    if let Some((name, value)) = auth_header {
        headers.push((
            HeaderName::from_bytes(name.as_str().as_bytes())
                .map_err(|e| McpCallError::Other(e.to_string()))?,
            HeaderValue::from_bytes(value.as_bytes())
                .map_err(|e| McpCallError::Other(e.to_string()))?,
        ));
    }
    let response = http::send_json(Method::POST, url, &headers, &payload)
        .await
        .map_err(|e| McpCallError::Other(http::redact_secret(&e.to_string(), secret)))?;
    if response.status == 401 {
        return Err(McpCallError::Unauthorized);
    }
    if !(200..300).contains(&response.status) {
        return Err(McpCallError::Other(format!(
            "MCP initialize failed with HTTP {}",
            response.status
        )));
    }
    drop(parse_jsonrpc_result(
        &response.headers,
        &response.body,
        1,
        secret,
    )?);
    let session_id = response
        .headers
        .get(MCP_SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    // Notify initialized (best effort, per MCP Streamable HTTP spec).
    let mut notify_headers = headers;
    if let Some(sid) = session_id.as_deref()
        && let Ok(val) = HeaderValue::from_str(sid)
    {
        notify_headers.push((HeaderName::from_static(MCP_SESSION_HEADER), val));
    }
    drop(
        http::send_json(
            Method::POST,
            url,
            &notify_headers,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await,
    );
    Ok(session_id)
}

async fn post_rpc(
    url: &Url,
    payload: &Value,
    auth_header: Option<&(HeaderName, HeaderValue)>,
    session_id: Option<&str>,
    secret: Option<&str>,
) -> Result<Value> {
    post_rpc_raw(url, payload, auth_header, session_id, secret)
        .await
        .map_err(|error| Error::Invalid(error.message()))
}

async fn post_rpc_raw(
    url: &Url,
    payload: &Value,
    auth_header: Option<&(HeaderName, HeaderValue)>,
    session_id: Option<&str>,
    secret: Option<&str>,
) -> std::result::Result<Value, McpCallError> {
    let mut headers = Vec::new();
    if let Some((name, value)) = auth_header {
        headers.push((
            HeaderName::from_bytes(name.as_str().as_bytes())
                .map_err(|e| McpCallError::Other(e.to_string()))?,
            HeaderValue::from_bytes(value.as_bytes())
                .map_err(|e| McpCallError::Other(e.to_string()))?,
        ));
    }
    if let Some(sid) = session_id {
        let val = HeaderValue::from_str(sid)
            .map_err(|e| McpCallError::Other(format!("invalid MCP session header: {e}")))?;
        headers.push((HeaderName::from_static(MCP_SESSION_HEADER), val));
    }
    let response = http::send_json(Method::POST, url, &headers, payload)
        .await
        .map_err(|e| McpCallError::Other(http::redact_secret(&e.to_string(), secret)))?;
    if response.status == 401 {
        return Err(McpCallError::Unauthorized);
    }
    if !(200..300).contains(&response.status) {
        return Err(McpCallError::Other(format!(
            "MCP request failed with HTTP {}",
            response.status
        )));
    }
    let expected_id = payload.get("id").and_then(Value::as_u64).unwrap_or(1);
    parse_jsonrpc_result(&response.headers, &response.body, expected_id, secret)
}

fn parse_jsonrpc_result(
    headers: &hyper::HeaderMap,
    body: &[u8],
    expected_id: u64,
    secret: Option<&str>,
) -> std::result::Result<Value, McpCallError> {
    let content_type = headers
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let message: Value = if content_type.contains("text/event-stream") {
        parse_sse_jsonrpc(body, expected_id)?
    } else {
        serde_json::from_slice(body)
            .map_err(|e| McpCallError::Other(format!("invalid MCP JSON response: {e}")))?
    };
    if let Some(err) = message.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("MCP server returned an error");
        return Err(McpCallError::Other(http::redact_secret(msg, secret)));
    }
    message
        .get("result")
        .and_then(|value| serde_json::from_str(&value.to_string()).ok())
        .ok_or_else(|| McpCallError::Other("MCP response was missing `result`".into()))
}

fn parse_sse_jsonrpc(body: &[u8], expected_id: u64) -> std::result::Result<Value, McpCallError> {
    let text = String::from_utf8_lossy(body);
    let mut last_value = None;
    let mut data_buf = String::new();
    for line in text.lines().chain(std::iter::once("")) {
        if let Some(rest) = line.strip_prefix("data:") {
            if !data_buf.is_empty() {
                data_buf.push('\n');
            }
            data_buf.push_str(rest.trim());
        } else if line.trim().is_empty() && !data_buf.is_empty() {
            if let Ok(val) = serde_json::from_str::<Value>(&data_buf) {
                if val.get("id").and_then(Value::as_u64) == Some(expected_id) {
                    return Ok(val);
                }
                if val.get("result").is_some() || val.get("error").is_some() {
                    last_value = Some(val);
                }
            }
            data_buf.clear();
        }
    }
    last_value.ok_or_else(|| {
        McpCallError::Other("MCP event stream ended without a JSON-RPC response".into())
    })
}

fn normalize_schema(raw: Option<&Value>) -> Value {
    let Some(Value::Object(map)) = raw else {
        return json!({ "type": "object", "properties": {} });
    };
    let mut object = serde_json::Map::new();
    for (k, v) in map {
        if let Ok(copied) = serde_json::from_str::<Value>(&v.to_string()) {
            object.insert(k.to_owned(), copied);
        }
    }
    object
        .entry("type".to_owned())
        .or_insert_with(|| Value::String("object".into()));
    Value::Object(object)
}

fn exposed_tool_name(connector: &str, remote: &str, index: usize) -> String {
    let sanitize = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect()
    };
    let prefix = sanitize(connector);
    let suffix = sanitize(remote);
    let full = format!("mcp_{prefix}_{suffix}");
    if full.len() <= MAX_TOOL_NAME_BYTES {
        return full;
    }
    let tag = format!("_{index}");
    let cut = MAX_TOOL_NAME_BYTES.saturating_sub(tag.len());
    format!("{}{tag}", full.get(..cut).unwrap_or(&full))
}

fn format_tool_result(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        parts.push(text.to_owned());
                    }
                }
                Some("resource") => {
                    if let Some(text) = item.pointer("/resource/text").and_then(Value::as_str) {
                        parts.push(text.to_owned());
                    } else if let Some(uri) = item.pointer("/resource/uri").and_then(Value::as_str)
                    {
                        parts.push(format!("[resource: {uri}]"));
                    }
                }
                Some(kind) => parts.push(format!("[{kind}]")),
                None => {}
            }
        }
    }
    if parts.is_empty()
        && let Some(structured) = result.get("structuredContent")
        && let Ok(rendered) = serde_json::to_string_pretty(structured)
    {
        parts.push(rendered);
    }
    let joined = if parts.is_empty() {
        "OK".to_owned()
    } else {
        parts.join("\n")
    };
    if joined.chars().count() > MAX_TOOL_OUTPUT_CHARS {
        let truncated: String = joined.chars().take(MAX_TOOL_OUTPUT_CHARS).collect();
        format!("{truncated}\n...[truncated]")
    } else {
        joined
    }
}
