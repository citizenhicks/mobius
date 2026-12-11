//! Shared Chat Completions model and wire primitives for native providers.

use crate::backend::model::endpoints::EndpointApi;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::Arc;

use serde::Serialize;
use serde::ser::SerializeSeq as _;
use serde_json::Value;

use super::provider::{BaseUrl, ProviderBuildConfig};
use super::transport::{ApiKeyModel, ErrorFields, ErrorMapping, SseHandler};
use super::{
    ImageDataUrl, MAX_TOOL_CALLS, MediaPreparation, Model, ModelEventSink, ModelOutput,
    ModelRequest, PromptCacheMode, ToolDefinition, image_input, usage_i64,
};
use crate::protocol::{ModelEvent, ModelInfo, TokenUsage, ToolDiscoveryMode};
use crate::{BoxFuture, Error, Result};

/// Provider-specific wire behavior of a native Chat Completions model.
pub(super) trait Dialect: Send + Sync + 'static {
    /// Provider name used in errors and request admission.
    const NAME: &'static str;
    /// Built-in provider manifest ID.
    const ID: &'static str;
    /// Whether the stream ends with a usage chunk only when requested.
    const STREAM_USAGE: bool;
    /// Whether tool results may carry images.
    const TOOL_IMAGES: bool;
    /// Provider fields of one wire message.
    type Message<'a>: Default + Serialize;
    /// Accumulates one streamed response.
    type Stream: ChatStream;

    /// The manifest's documented value for forcing a request's required tool, when it has one.
    fn required_tool_choice() -> Option<&'static Value> {
        None
    }

    /// Whether a configured model ID accepts native image input.
    fn supports_image_input(_model: &str) -> bool {
        true
    }

    /// Encodes one message payload.
    /// # Errors
    /// Returns content the provider cannot represent.
    fn message(source: MessageSource<'_>) -> Result<Self::Message<'_>>;
}

/// A streamed Chat Completions response that normalizes into model output.
pub(super) trait ChatStream: SseHandler + Default {
    fn state_mut(&mut self) -> &mut ChatStreamState;

    /// Validates the completed stream.
    /// # Errors
    /// Returns an incomplete or invalid stream.
    fn finish(self) -> Result<ModelOutput>;
}

/// A native Chat Completions model speaking one provider dialect.
#[derive(Debug)]
pub struct ChatCompletions<D> {
    pub(super) config: ApiKeyModel,
    dialect: PhantomData<D>,
    error_mapping: ErrorMapping,
    headers: Option<&'static BTreeMap<String, String>>,
    service_tier: Option<String>,
    max_tokens: Option<u64>,
    search_tool: Option<&'static str>,
    image_input: bool,
}

impl<D> ChatCompletions<D> {
    /// Creates a provider for an API root or compatible endpoint.
    /// # Errors
    /// Returns invalid credentials, endpoint or model configuration.
    pub fn new(
        api_key: impl Into<String>,
        base_url: BaseUrl,
        model: impl Into<String>,
    ) -> Result<Self> {
        Self::new_with_transport(
            api_key,
            base_url,
            model,
            super::ModelTransportSettings::default(),
        )
    }

    /// Creates a provider with explicit HTTP and retry policy.
    /// # Errors
    /// Returns invalid provider configuration or HTTP client construction errors.
    pub fn new_with_transport(
        api_key: impl Into<String>,
        base_url: BaseUrl,
        model: impl Into<String>,
        settings: super::ModelTransportSettings,
    ) -> Result<Self> {
        ApiKeyModel::from_settings(api_key.into(), base_url, model.into(), settings)
            .map(Self::from_config)
    }

    pub(super) const fn from_config(config: ApiKeyModel) -> Self {
        Self {
            config,
            dialect: PhantomData,
            error_mapping: super::openai::classify_error,
            headers: None,
            service_tier: None,
            max_tokens: None,
            search_tool: None,
            image_input: true,
        }
    }

    /// Sets whether this model accepts native image input.
    #[must_use]
    pub(super) const fn with_image_input(mut self, enabled: bool) -> Self {
        self.image_input = enabled;
        self
    }

    /// Selects an operator-configured reasoning effort.
    /// # Errors
    /// Returns an error when the effort is empty.
    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Result<Self> {
        self.config.set_reasoning(effort)?;
        Ok(self)
    }
}

pub(super) fn request_body<'a, D: Dialect>(
    model: &'a ChatCompletions<D>,
    request: ModelRequest<'a>,
) -> Result<RequestBody<'a, D::Message<'a>>> {
    let mut body = RequestBody::new(
        &model.config.model,
        model.config.reasoning_effort.as_deref(),
        request,
        D::NAME,
        D::message,
    )?;
    if let Some(choice) = &mut body.tool_choice {
        *choice =
            super::provider::ToolChoice::new(D::required_tool_choice(), request.required_tool());
    }
    if D::STREAM_USAGE {
        body.stream_options = Some(StreamOptions {
            include_usage: true,
        });
    }
    body.service_tier = model.service_tier.as_deref();
    body.max_completion_tokens = model.max_tokens;
    if request.allow_hosted_tools
        && let Some(search) = model.search_tool
    {
        body.tools = Some(WireTools {
            functions: request.tools,
            search: Some(search),
        });
    }
    Ok(body)
}

/// Runs one streamed request: admits and encodes the body, posts it, and reads the stream.
async fn send_response<D: Dialect>(
    model: &ChatCompletions<D>,
    request: ModelRequest<'_>,
    events: ModelEventSink,
    media: Option<MediaPreparation<'_>>,
) -> Result<ModelOutput> {
    let body = super::admission::encode_request(model, request, media, true, |input| {
        Ok(serde_json::to_vec(&request_body(
            model,
            ModelRequest { input, ..request },
        )?)?)
    })
    .await?;
    let response = post(
        &model.config.client,
        &model.config.base_url,
        model.config.api_key.as_deref(),
        body,
        D::NAME,
        model.headers,
        model.error_mapping,
    )
    .await?;
    let mut stream = D::Stream::default();
    stream.state_mut().error_mapping = Some(model.error_mapping);
    super::transport::read_sse(response, D::NAME, &events, &mut stream).await?;
    stream.finish()
}

impl<D: Dialect> Model for ChatCompletions<D> {
    fn transport_settings(&self) -> super::ModelTransportSettings {
        self.config.transport
    }

    fn info(&self) -> ModelInfo {
        self.config.info()
    }

    fn supports_image_input(&self) -> bool {
        self.image_input
    }

    fn supports_tool_image_input(&self) -> bool {
        self.image_input && D::TOOL_IMAGES
    }

    fn prompt_cache_capability(&self) -> PromptCacheMode {
        PromptCacheMode::Implicit
    }

    fn respond_prepared<'a>(
        &'a self,
        request: ModelRequest<'a>,
        events: ModelEventSink,
        media: MediaPreparation<'a>,
    ) -> BoxFuture<'a, Result<ModelOutput>> {
        Box::pin(send_response(self, request, events, Some(media)))
    }

    fn respond<'a>(
        &'a self,
        request: ModelRequest<'a>,
        events: ModelEventSink,
    ) -> BoxFuture<'a, Result<ModelOutput>> {
        Box::pin(send_response(self, request, events, None))
    }
}

/// Builds a catalogued Chat Completions provider from resolved settings.
/// These transports implement only rebuild discovery, which provider assembly has checked.
pub(super) fn build<D: Dialect>(
    config: ProviderBuildConfig,
    base_url: BaseUrl,
    _tool_discovery: ToolDiscoveryMode,
) -> Result<Arc<dyn Model>> {
    let api_key = config.credential.into_optional_api_key(D::ID)?;
    let image_input = D::supports_image_input(&config.model);
    let mut provider = ChatCompletions::<D>::from_config(ApiKeyModel::new(
        api_key,
        base_url,
        config.model,
        config.http,
        config.transport,
    )?)
    .with_image_input(image_input);
    if let Some(effort) = config.reasoning_effort {
        provider = provider.with_reasoning_effort(effort)?;
    }
    Ok(Arc::new(provider))
}

#[derive(Serialize)]
pub(super) struct RequestBody<'a, C> {
    model: &'a str,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) stream_options: Option<StreamOptions>,
    messages: Vec<WireMessage<'a, C>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<WireTools<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tool_choice: Option<super::provider::ToolChoice<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
}

#[derive(Serialize)]
struct WireMessage<'a, C> {
    role: &'a str,
    #[serde(flatten)]
    payload: C,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<WireToolCall<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
}

#[derive(Serialize)]
pub(super) struct StreamOptions {
    pub(super) include_usage: bool,
}

/// One history entry encoded as a Chat Completions message.
#[derive(Clone, Copy)]
pub(super) enum MessageSource<'a> {
    /// System instructions.
    System(&'a str),
    /// A history message with its normalized role.
    History {
        /// The wire role.
        role: &'a str,
        /// The provider-neutral item.
        item: &'a Value,
    },
    /// A tool result's output.
    Tool(&'a Value),
}

impl<'a, C: Default> RequestBody<'a, C> {
    pub(super) fn new(
        model: &'a str,
        reasoning_effort: Option<&'a str>,
        request: super::ModelRequest<'a>,
        provider: &str,
        content: impl FnMut(MessageSource<'a>) -> Result<C>,
    ) -> Result<Self> {
        let has_tools = !request.tools.is_empty();
        Ok(Self {
            model,
            stream: true,
            service_tier: None,
            max_completion_tokens: None,
            stream_options: None,
            messages: wire_messages(request.instructions, request.input, provider, content)?,
            tools: has_tools.then_some(WireTools {
                functions: request.tools,
                search: None,
            }),
            tool_choice: has_tools.then_some(super::provider::ToolChoice::AUTO),
            parallel_tool_calls: has_tools.then_some(true),
            reasoning_effort,
            prompt_cache_key: request.prompt_cache.map(|cache| cache.key),
        })
    }
}

#[derive(Serialize)]
struct WireToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireFunction<'a>,
}

#[derive(Serialize)]
struct WireFunction<'a> {
    name: &'a str,
    arguments: Cow<'a, str>,
}

fn wire_messages<'a, C: Default>(
    instructions: &'a str,
    input: super::ModelInput<'a>,
    provider: &str,
    mut content: impl FnMut(MessageSource<'a>) -> Result<C>,
) -> Result<Vec<WireMessage<'a, C>>> {
    let mut messages = Vec::new();
    if !instructions.trim().is_empty() {
        messages.push(WireMessage {
            role: "system",
            payload: content(MessageSource::System(instructions))?,
            tool_calls: Vec::new(),
            tool_call_id: None,
        });
    }
    for item in input.iter() {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                let call = WireToolCall {
                    id: required_string(item, "call_id", provider)?,
                    kind: "function",
                    function: WireFunction {
                        name: required_string(item, "name", provider)?,
                        arguments: argument_text(item.get("arguments"))?,
                    },
                };
                match messages.last_mut() {
                    Some(message) if message.role == "assistant" => message.tool_calls.push(call),
                    _ => messages.push(WireMessage {
                        role: "assistant",
                        payload: C::default(),
                        tool_calls: vec![call],
                        tool_call_id: None,
                    }),
                }
            }
            Some("function_call_output") => messages.push(WireMessage {
                role: "tool",
                tool_calls: Vec::new(),
                tool_call_id: Some(required_string(item, "call_id", provider)?),
                payload: content(MessageSource::Tool(
                    item.get("output")
                        .ok_or_else(|| Error::Provider("tool result omitted content".into()))?,
                ))?,
            }),
            Some("message") | None if item.get("role").is_some() => {
                let role = match required_string(item, "role", provider)? {
                    "developer" => "system",
                    role @ ("system" | "user" | "assistant" | "tool") => role,
                    role => {
                        return Err(Error::Provider(
                            format!("unsupported {provider} message role `{role}`").into(),
                        ));
                    }
                };
                messages.push(WireMessage {
                    role,
                    payload: content(MessageSource::History { role, item })?,
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                });
            }
            Some(_) | None => {}
        }
    }
    if !messages
        .iter()
        .any(|message| matches!(message.role, "user" | "assistant" | "tool"))
    {
        return Err(Error::Provider(
            format!("{provider} request has no conversation messages").into(),
        ));
    }
    Ok(messages)
}

pub(super) struct WireTools<'a> {
    functions: &'a [Arc<ToolDefinition>],
    search: Option<&'static str>,
}

impl Serialize for WireTools<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Function<'a> {
            description: &'a str,
            name: &'a str,
            parameters: &'a Value,
        }
        #[derive(Serialize)]
        struct Tool<'a> {
            function: Function<'a>,
            #[serde(rename = "type")]
            kind: &'static str,
        }
        let mut sequence = serializer.serialize_seq(Some(
            self.functions.len() + usize::from(self.search.is_some()),
        ))?;
        if let Some(search) = self.search {
            sequence.serialize_element(&serde_json::json!({"type":search}))?;
        }
        for tool in self.functions {
            sequence.serialize_element(&Tool {
                function: Function {
                    description: &tool.description,
                    name: &tool.name,
                    parameters: &tool.parameters,
                },
                kind: "function",
            })?;
        }
        sequence.end()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum WireContent<'a> {
    Text(Cow<'a, str>),
    Parts(Vec<WireContentPart<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum WireContentPart<'a> {
    Text { text: Cow<'a, str> },
    ImageUrl { image_url: ImageUrl<'a> },
}

#[derive(Serialize)]
pub(super) struct ImageUrl<'a> {
    url: ImageDataUrl<'a>,
}

impl<'a> WireContent<'a> {
    pub(super) fn tool_result(output: &'a Value, provider: &str) -> Result<Self> {
        let Some(parts) = output.as_array().filter(|parts| {
            parts
                .iter()
                .any(|part| part.get("type").and_then(Value::as_str) == Some("input_image"))
        }) else {
            return Ok(Self::Text(tool_text(output)?));
        };
        let mut content = Vec::with_capacity(parts.len());
        for part in parts {
            match part.get("type").and_then(Value::as_str) {
                Some("input_text") => content.push(WireContentPart::Text {
                    text: part
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| Error::Provider("invalid tool text".into()))?
                        .into(),
                }),
                Some("file") => content.push(WireContentPart::Text {
                    text: Cow::Owned(super::StoredFile(&part["file"]).to_string()),
                }),
                Some("input_image") => {
                    if let Some((media_type, data)) = image_input(part, provider)? {
                        content.push(WireContentPart::ImageUrl {
                            image_url: ImageUrl {
                                url: ImageDataUrl(media_type, data),
                            },
                        });
                    }
                }
                _ => {
                    return Err(Error::Provider(
                        "selected provider cannot represent this tool observation".into(),
                    ));
                }
            }
        }
        Ok(Self::Parts(content))
    }

    pub(super) fn new(content: Option<&'a Value>, provider: &str) -> Result<Self> {
        let Some(Value::Array(parts)) = content else {
            return Ok(Self::Text(content_text(content)));
        };
        if !parts
            .iter()
            .any(|part| part.get("type").and_then(Value::as_str) == Some("input_image"))
        {
            return Ok(Self::Text(content_text(content)));
        }
        let mut output = Vec::with_capacity(parts.len());
        for part in parts {
            match part.get("type").and_then(Value::as_str) {
                Some("input_text" | "output_text" | "text") => output.push(WireContentPart::Text {
                    text: part
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .into(),
                }),
                Some("input_image") => {
                    if let Some((media_type, data)) = image_input(part, provider)? {
                        output.push(WireContentPart::ImageUrl {
                            image_url: ImageUrl {
                                url: ImageDataUrl(media_type, data),
                            },
                        });
                    }
                }
                None | Some(_) => {}
            }
        }
        Ok(Self::Parts(output))
    }
}

pub(super) fn content_text(content: Option<&Value>) -> Cow<'_, str> {
    match content {
        Some(Value::String(text)) => Cow::Borrowed(text),
        Some(Value::Array(parts)) => {
            let mut text = parts
                .iter()
                .filter(|part| {
                    matches!(
                        part.get("type").and_then(Value::as_str),
                        Some("input_text" | "output_text" | "text")
                    )
                })
                .filter_map(|part| part.get("text").and_then(Value::as_str));
            match (text.next(), text.next()) {
                (None, _) => Cow::Borrowed(""),
                (Some(first), None) => Cow::Borrowed(first),
                (Some(first), Some(second)) => {
                    Cow::Owned([first, second].into_iter().chain(text).collect())
                }
            }
        }
        Some(value) => Cow::Owned(value.to_string()),
        None => Cow::Borrowed(""),
    }
}

#[derive(Default)]
pub(super) struct ChatStreamState {
    error_mapping: Option<ErrorMapping>,
    tools: BTreeMap<usize, PendingTool>,
    usage: TokenUsage,
    done: bool,
}

#[derive(Default)]
struct PendingTool {
    id: String,
    name: String,
    arguments: String,
}

impl ChatStreamState {
    pub(super) fn read_chunk(&mut self, data: &str, provider: &str) -> Result<Option<Value>> {
        if data == "[DONE]" {
            self.done = true;
            return Ok(None);
        }
        let chunk: Value = serde_json::from_str(data)?;
        if chunk
            .get("error")
            .or_else(|| chunk.pointer("/choices/0/error"))
            .is_some_and(|error| !error.is_null())
        {
            let fields = ErrorFields::parse(&chunk);
            let message = fields.message.unwrap_or("request failed");
            let mapping = self.error_mapping.unwrap_or(super::openai::classify_error);
            return Err(Error::Provider(mapping(
                crate::ProviderError::new(format!("{provider} stream error: {message}"))
                    .with_request_id(fields.request_id.map(str::to_owned)),
                fields,
            )));
        }
        // OpenAI-compatible servers send `"usage": null` on every chunk before the last.
        if let Some(usage) = chunk.get("usage").filter(|usage| !usage.is_null()) {
            self.usage = decode_usage(Some(usage), provider)?;
        }
        Ok(Some(chunk))
    }

    pub(super) fn append_tools(&mut self, delta: &Value, provider: &str) -> Result<()> {
        for (position, call) in delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let index = super::wire_index(call).unwrap_or(position);
            if self.tools.len() >= MAX_TOOL_CALLS && !self.tools.contains_key(&index) {
                return Err(Error::Provider(
                    format!("{provider} returned more than {MAX_TOOL_CALLS} tool calls").into(),
                ));
            }
            let pending = self.tools.entry(index).or_default();
            set_fragment(
                &mut pending.id,
                call.get("id").and_then(Value::as_str),
                "ID",
                provider,
            )?;
            set_fragment(
                &mut pending.name,
                call.pointer("/function/name").and_then(Value::as_str),
                "name",
                provider,
            )?;
            if let Some(arguments) = call.pointer("/function/arguments").and_then(Value::as_str) {
                if pending.arguments.len().saturating_add(arguments.len())
                    > super::MAX_TOOL_ARGUMENT_BYTES
                {
                    return Err(Error::Provider(
                        format!("{provider} tool call arguments exceeded size limit").into(),
                    ));
                }
                pending.arguments.push_str(arguments);
            }
        }
        Ok(())
    }

    pub(super) fn finish(self, provider: &str) -> Result<(Vec<Value>, TokenUsage)> {
        if !self.done {
            return Err(Error::Provider(crate::ProviderError::stream_interrupted(
                None,
            )));
        }
        let calls = self
            .tools
            .into_values()
            .map(|call| {
                let arguments = if call.arguments.is_empty() {
                    "{}".into()
                } else {
                    call.arguments
                };
                Ok(super::function_call_item(
                    &required(call.id, "tool-call ID", provider)?,
                    &required(call.name, "tool name", provider)?,
                    &arguments,
                ))
            })
            .collect::<Result<_>>()?;
        Ok((calls, self.usage))
    }
}

pub(super) fn argument_text(arguments: Option<&Value>) -> Result<Cow<'_, str>> {
    match arguments {
        Some(Value::String(arguments)) => {
            serde_json::from_str::<serde::de::IgnoredAny>(arguments)?;
            Ok(Cow::Borrowed(arguments))
        }
        Some(arguments) => Ok(Cow::Owned(serde_json::to_string(arguments)?)),
        None => Err(Error::Provider("function call omitted arguments".into())),
    }
}

pub(super) fn required_string<'a>(
    value: &'a Value,
    field: &str,
    provider: &str,
) -> Result<&'a str> {
    super::nonempty_string(value, field)
        .ok_or_else(|| Error::Provider(format!("{provider} value omitted {field}").into()))
}

fn required(value: String, field: &str, provider: &str) -> Result<String> {
    (!value.is_empty())
        .then_some(value)
        .ok_or_else(|| Error::Provider(format!("{provider} response omitted {field}").into()))
}

fn set_fragment(
    target: &mut String,
    fragment: Option<&str>,
    field: &str,
    provider: &str,
) -> Result<()> {
    let Some(fragment) = fragment.filter(|fragment| !fragment.is_empty()) else {
        return Ok(());
    };
    if target.is_empty() {
        target.push_str(fragment);
    } else if target != fragment {
        return Err(Error::Provider(
            format!("{provider} changed a streamed tool-call {field}").into(),
        ));
    }
    Ok(())
}

fn decode_usage(usage: Option<&Value>, provider: &str) -> Result<TokenUsage> {
    let value =
        |pointer| -> Result<i64> { Ok(usage_i64(usage, pointer, provider)?.unwrap_or_default()) };
    let cached_input_tokens =
        value("/cached_tokens")?.max(value("/prompt_tokens_details/cached_tokens")?);
    Ok(TokenUsage {
        input_tokens: value("/prompt_tokens")?,
        cached_input_tokens,
        cache_write_input_tokens: value("/prompt_tokens_details/cache_write_tokens")?,
        output_tokens: value("/completion_tokens")?,
        reasoning_output_tokens: value("/completion_tokens_details/reasoning_tokens")?,
        total_tokens: value("/total_tokens")?,
    })
}

pub(super) async fn post(
    client: &reqwest::Client,
    base_url: &BaseUrl,
    api_key: Option<&str>,
    body: Vec<u8>,
    provider: &str,
    headers: Option<&BTreeMap<String, String>>,
    mapping: ErrorMapping,
) -> Result<reqwest::Response> {
    let request = client
        .post(base_url.operation_url(super::endpoints::default_path(
            EndpointApi::ChatCompletions,
        )?))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body);
    super::transport::send_checked(
        super::transport::provider_request(request, headers, api_key),
        provider,
        mapping,
    )
    .await
}

pub(super) fn tool_text(output: &Value) -> Result<Cow<'_, str>> {
    if let Some([part]) = output.as_array().map(Vec::as_slice)
        && part.get("type").and_then(Value::as_str) == Some("input_text")
    {
        return Ok(Cow::Borrowed(
            part.get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Provider("invalid tool text".into()))?,
        ));
    }
    Ok(Cow::Owned(super::media::output_text(output)?))
}
/// Accumulates standard text and tool deltas, including optional reasoning content.
#[derive(Default)]
pub(super) struct TextStream {
    text: String,
    reasoning: String,
    stream: ChatStreamState,
}

impl SseHandler for TextStream {
    async fn apply_data(&mut self, data: &str, events: &ModelEventSink) -> Result<()> {
        let Some(chunk) = self.stream.read_chunk(data, "Chat Completions")? else {
            return Ok(());
        };
        let Some(delta) = chunk.pointer("/choices/0/delta") else {
            return Ok(());
        };
        if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str) {
            self.reasoning.push_str(reasoning);
            if !reasoning.is_empty() {
                events(ModelEvent::ReasoningDelta(reasoning.to_owned())).await?;
            }
        }
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            self.text.push_str(text);
            if !text.is_empty() {
                events(ModelEvent::TextDelta(text.to_owned())).await?;
            }
        }
        self.stream.append_tools(delta, "Chat Completions")?;
        Ok(())
    }
}

impl ChatStream for TextStream {
    fn state_mut(&mut self) -> &mut ChatStreamState {
        &mut self.stream
    }

    fn finish(self) -> Result<ModelOutput> {
        let (calls, usage) = self.stream.finish("Chat Completions")?;
        let has_tools = !calls.is_empty();
        if self.text.is_empty() && self.reasoning.is_empty() && calls.is_empty() {
            return Err(Error::Provider(
                "Chat Completions returned no output".into(),
            ));
        }
        let mut output = Vec::new();
        if !self.text.is_empty() || !self.reasoning.is_empty() {
            output.push(serde_json::json!({
                "type": "message",
                "role": "assistant",
                "content": [{
                    "type": "output_text",
                    "text": self.text
                }],
                (super::REPLAY_REASONING_FIELD): self.reasoning
            }));
        }
        output.extend(calls);
        ModelOutput::from_output(output, !has_tools, usage)
    }
}

struct Compatible;

#[derive(Default, Serialize)]
struct CompatibleMessage<'a> {
    content: Option<WireContent<'a>>,
}

impl Dialect for Compatible {
    const NAME: &'static str = "Chat Completions";
    const ID: &'static str = "chat_completions";
    const STREAM_USAGE: bool = true;
    const TOOL_IMAGES: bool = false;
    type Message<'a> = CompatibleMessage<'a>;
    type Stream = TextStream;

    fn message(source: MessageSource<'_>) -> Result<CompatibleMessage<'_>> {
        let content = match source {
            MessageSource::System(text) => WireContent::Text(text.into()),
            MessageSource::Tool(output) => WireContent::Text(tool_text(output)?),
            MessageSource::History { item, .. } => {
                WireContent::new(item.get("content"), Self::NAME)?
            }
        };
        Ok(CompatibleMessage {
            content: Some(content),
        })
    }
}

pub(super) fn build_compatible(
    definition: &super::provider::ProviderDefinition,
    config: ProviderBuildConfig,
    base: BaseUrl,
) -> Result<Arc<dyn Model>> {
    let mut model = ChatCompletions::<Compatible>::from_config(ApiKeyModel::new(
        config.credential.into_optional_api_key(definition.id())?,
        base,
        config.model,
        config.http,
        config.transport,
    )?);
    if let Some(effort) = config.reasoning_effort {
        model = model.with_reasoning_effort(effort)?;
    }
    model.error_mapping = definition.error_mapping;
    model.headers = Some(definition.headers);
    model.max_tokens = definition.max_output_tokens;
    model.service_tier = config.service_tier;
    if config.web_search != super::provider::HostedWebSearch::Off {
        model.search_tool = definition.web_search_type;
    }
    Ok(Arc::new(model))
}
