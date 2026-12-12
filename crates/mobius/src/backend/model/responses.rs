//! Shared Responses HTTP transport and event normalization.

use crate::backend::model::endpoints::EndpointApi;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use reqwest::Client;
use serde_json::Value;

use super::GeneratedImage;
use super::ImageGenerationRequest;
use super::Model;
use super::ModelEventSink;
use super::ModelOutput;
use super::ModelRequest;
use super::PromptCacheMode;
use super::ToolDefinition;
use super::authorization::ApiKeyAuthorization;
use super::authorization::OpenAiAuthorization;
use super::authorization::UnauthorizedRetry;
use super::image_generation::{ImageApi, image_api};
use super::provider::BaseUrl;
use super::realtime::RealtimeTransport;
use super::responses_wire::{RequestMetadata, ResponsesBody, WireInput, WireTools};
use super::transport::SseDecoder;
use super::transport::frame_data;
use super::transport::read_limited;
use super::transport::{ErrorMapping, status_error};
use super::usage_i64;
use super::{RealtimeVoiceCall, RealtimeVoiceRequest};
use crate::BoxFuture;
use crate::Error;
use crate::ProviderError;
use crate::Result;
use crate::protocol::ModelEvent;
use crate::protocol::ModelInfo;
use crate::protocol::ModelStepAnnotation;
use crate::protocol::TokenUsage;
use crate::protocol::ToolDiscoveryMode;
use crate::protocol::WebSearchAction;
use crate::protocol::{HostedCallId, HostedToolExecution};

const MAX_IMAGE_RESPONSE_BYTES: usize = 65 * 1024 * 1024;
const MAX_STREAM_OUTPUT_ITEMS: usize = 1_024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolDiscoveryWire {
    Rebuild,
    AdditionalTools,
    InlineDeferred(&'static str),
}

impl ToolDiscoveryWire {
    const fn mode(self) -> ToolDiscoveryMode {
        match self {
            Self::Rebuild => ToolDiscoveryMode::Rebuild,
            Self::AdditionalTools | Self::InlineDeferred(_) => ToolDiscoveryMode::Native,
        }
    }
}

pub(super) static CATALOG: std::sync::LazyLock<super::provider::ModelCatalog> =
    std::sync::LazyLock::new(|| {
        super::provider::ModelCatalog::load("openai.toml", include_str!("openai.toml"))
    });

/// OpenAI Responses API configuration.
pub struct OpenAi {
    error_mapping: ErrorMapping,
    client: Client,
    transport: super::ModelTransportSettings,
    auth: Option<Arc<dyn OpenAiAuthorization>>,
    realtime: Option<Arc<RealtimeTransport>>,
    base_url: BaseUrl,
    model: Arc<str>,
    reasoning_effort: Option<Arc<str>>,
    service_tier: Option<String>,
    max_output_tokens: Option<u64>,
    headers: Option<&'static std::collections::BTreeMap<String, String>>,
    reasoning_summary: bool,
    hosted_tools: Vec<Value>,
    image_input: bool,
    image_api: Option<&'static ImageApi>,
    decisions_path: Option<&'static str>,
    required_tool_choice: Option<&'static Value>,
    tool_discovery: ToolDiscoveryWire,
    web_search_event_type: &'static str,
}

impl std::fmt::Debug for OpenAi {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenAi")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("service_tier", &self.service_tier)
            .finish_non_exhaustive()
    }
}

pub(super) fn openai_model(model: impl Into<String>) -> Result<String> {
    let model = model.into();
    if model.trim().is_empty() {
        return Err(Error::Invalid("OPENAI_MODEL is empty".into()));
    }
    Ok(model)
}

impl OpenAi {
    /// Creates an OpenAI or Responses-compatible provider.
    /// # Errors
    ///
    /// Returns an error if configuration is invalid or a required resource cannot be initialized.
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

    /// Creates a provider with explicit HTTP, socket and retry policy.
    /// # Errors
    /// Returns invalid provider policy or HTTP client construction errors.
    pub fn new_with_transport(
        api_key: impl Into<String>,
        base_url: BaseUrl,
        model: impl Into<String>,
        settings: super::ModelTransportSettings,
    ) -> Result<Self> {
        let model = openai_model(model)?;
        Self::from_api_key(
            Some(api_key.into()),
            base_url,
            model,
            settings.streaming_client()?,
            settings,
        )?
        .with_openai_realtime_voice()
    }

    pub(super) fn from_api_key(
        api_key: Option<String>,
        base_url: BaseUrl,
        model: String,
        client: Client,
        settings: super::ModelTransportSettings,
    ) -> Result<Self> {
        super::authorization::validate_api_key(api_key.as_deref())?;
        let auth = api_key
            .map(|key| Arc::new(ApiKeyAuthorization::new(key)) as Arc<dyn OpenAiAuthorization>);
        Self::from_authorization(auth, base_url, model, client, settings)
    }

    pub(super) fn from_authorization(
        auth: Option<Arc<dyn OpenAiAuthorization>>,
        base_url: BaseUrl,
        model: String,
        client: Client,
        settings: super::ModelTransportSettings,
    ) -> Result<Self> {
        let image_api = Some(image_api("openai")?);
        Ok(Self {
            client,
            transport: settings,
            auth,
            realtime: None,
            base_url,
            model: model.into(),
            reasoning_effort: None,
            service_tier: None,
            max_output_tokens: None,
            headers: None,
            reasoning_summary: false,
            hosted_tools: Vec::new(),
            image_input: true,
            image_api,
            decisions_path: None,
            required_tool_choice: None,
            tool_discovery: ToolDiscoveryWire::Rebuild,
            error_mapping: super::openai::classify_error,
            web_search_event_type: "web_search_call",
        })
    }

    pub(super) fn with_codex_realtime_voice(mut self, default_endpoint: bool) -> Result<Self> {
        let auth = self
            .auth
            .as_ref()
            .ok_or_else(|| Error::Invalid("Codex voice requires authorization".into()))?;
        self.realtime = Some(Arc::new(RealtimeTransport::new_codex(
            &self.base_url,
            default_endpoint,
            Arc::clone(auth),
            self.transport,
        )?));
        Ok(self)
    }

    pub(super) fn with_openai_realtime_voice(mut self) -> Result<Self> {
        self.realtime = self
            .auth
            .as_ref()
            .map(|auth| {
                RealtimeTransport::new_openai(&self.base_url, Arc::clone(auth), self.transport)
                    .map(Arc::new)
            })
            .transpose()?;
        Ok(self)
    }

    pub(super) const fn with_error_mapping(mut self, mapping: ErrorMapping) -> Self {
        self.error_mapping = mapping;
        self
    }

    pub(super) fn with_service_tier(mut self, service_tier: Option<String>) -> Self {
        self.service_tier = service_tier;
        self
    }

    pub(super) fn service_tier(&self) -> Option<&str> {
        self.service_tier.as_deref()
    }

    /// Sets the manifest's documented value for forcing a request's required tool.
    #[must_use]
    pub(super) const fn with_required_tool_choice(
        mut self,
        choice: Option<&'static Value>,
    ) -> Self {
        self.required_tool_choice = choice;
        self
    }

    pub(super) fn tool_choice<'a>(
        &self,
        request: &ModelRequest<'a>,
    ) -> super::provider::ToolChoice<'a> {
        super::provider::ToolChoice::new(self.required_tool_choice, request.required_tool())
    }

    pub(super) const fn with_max_output_tokens(mut self, tokens: Option<u64>) -> Self {
        self.max_output_tokens = tokens;
        self
    }

    pub(super) const fn with_headers(
        mut self,
        headers: &'static std::collections::BTreeMap<String, String>,
    ) -> Self {
        self.headers = Some(headers);
        self
    }

    pub(super) fn with_image_api(mut self, api: Option<&'static ImageApi>) -> Self {
        self.image_api = api;
        self
    }

    pub(super) const fn with_decisions(mut self, path: Option<&'static str>) -> Self {
        self.decisions_path = path;
        self
    }

    /// Selects a Responses reasoning effort.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Result<Self> {
        self.reasoning_effort = Some(super::transport::parse_reasoning_effort(effort)?);
        Ok(self)
    }

    /// Applies the reasoning effort a provider configuration selected, if any.
    pub(super) fn with_selected_effort(self, effort: Option<String>) -> Result<Self> {
        match effort {
            Some(effort) => self.with_reasoning_effort(effort),
            None => Ok(self),
        }
    }

    pub(super) fn reasoning_effort(&self) -> Option<&str> {
        self.reasoning_effort.as_deref()
    }

    /// Requests automatic reasoning summaries from an endpoint known to support them.
    #[must_use]
    pub fn with_reasoning_summary(mut self) -> Self {
        self.reasoning_summary = true;
        self
    }

    /// Enables provider-hosted live web search.
    #[must_use]
    pub fn with_web_search(self) -> Self {
        self.with_hosted_tool(serde_json::json!({"type": "web_search"}))
    }

    /// Enables provider-hosted cached-only web search.
    #[must_use]
    pub fn with_cached_web_search(self) -> Self {
        self.with_hosted_tool(serde_json::json!({
            "type": "web_search",
            "external_web_access": false
        }))
    }

    /// Adds one provider-specific hosted tool to Responses requests.
    #[must_use]
    pub fn with_hosted_tool(mut self, tool: Value) -> Self {
        self.hosted_tools.push(tool);
        self
    }

    /// Sets image input support for a Responses-compatible model.
    #[must_use]
    pub(super) fn with_image_input(mut self, enabled: bool) -> Self {
        self.image_input = enabled;
        self
    }

    pub(super) fn model_id(&self) -> &str {
        &self.model
    }

    pub(super) fn hosted_tools(&self) -> &[Value] {
        &self.hosted_tools
    }

    pub(super) fn with_tool_discovery(mut self, mode: ToolDiscoveryMode) -> Self {
        self.tool_discovery = match mode {
            ToolDiscoveryMode::Native => ToolDiscoveryWire::AdditionalTools,
            ToolDiscoveryMode::Rebuild => ToolDiscoveryWire::Rebuild,
        };
        self
    }

    pub(super) fn with_inline_tool_search(mut self, kind: &'static str) -> Self {
        self.tool_discovery = ToolDiscoveryWire::InlineDeferred(kind);
        self
    }

    pub(super) fn with_web_search_event_type(mut self, kind: &'static str) -> Self {
        self.web_search_event_type = kind;
        self
    }

    async fn send_response(
        &self,
        request: ModelRequest<'_>,
        events: ModelEventSink,
        media: Option<super::MediaPreparation<'_>>,
    ) -> Result<ModelOutput> {
        let session_id = request.session_id.map_or("", crate::SessionId::as_str);
        let deferred_tools = request.deferred_tools;
        let body = super::admission::encode_request(self, request, media, true, |input| {
            Ok(serde_json::to_vec(
                &self.response_body(ModelRequest { input, ..request })?,
            )?)
        })
        .await?;
        let template = self
            .client
            .post(
                self.base_url
                    .operation_url(super::endpoints::default_path(EndpointApi::Responses)?),
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        let mut response = self
            .send_authorized_with(true, Some(session_id), || {
                // A refreshed authorization retries the same immutable bytes, sharing reqwest's body buffer.
                template.try_clone().ok_or_else(|| {
                    Error::Provider("prepared Responses body cannot be retried".into())
                })
            })
            .await?;
        if !response.status().is_success() {
            return Err(status_error(response, "Responses", self.error_mapping).await);
        }

        let mut sse = SseDecoder::default();
        let mut stream = ResponsesStream::new(self.web_search_event_type);
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| super::transport::request_error(error, "Responses"))?
        {
            sse.push(&chunk, "Responses")?;
            while let Some(frame) = sse.next_frame()? {
                let Some(data) = frame_data(frame) else {
                    continue;
                };
                if data == "[DONE]" {
                    continue;
                }
                match stream.apply(serde_json::from_str(&data)?, &events).await? {
                    StreamStep::Pending => {}
                    StreamStep::Completed(completed) => {
                        let output = self.decode_response(completed.response, deferred_tools)?;
                        emit_citation_web_search(&output, completed.web_search_reported, &events)
                            .await?;
                        return Ok(output);
                    }
                    StreamStep::Failed(event) => {
                        return Err(Error::Provider(mapped_response_error(
                            &event,
                            None,
                            self.error_mapping,
                        )));
                    }
                }
            }
        }
        Err(Error::Provider(ProviderError::stream_interrupted(None)))
    }

    async fn send_image(&self, request: ImageGenerationRequest<'_>) -> Result<GeneratedImage> {
        request.validate(super::ImageInputLimits::default())?;
        let api = self.image_api.ok_or_else(|| {
            Error::Provider("image generation is unavailable for this provider".into())
        })?;
        let response = if api.uses_multipart(&request) {
            self.send_authorized_with(false, None, || {
                Ok(self
                    .client
                    .post(self.base_url.operation_url(&api.edit_path))
                    .multipart(request.edit_form()?))
            })
            .await?
        } else {
            let (endpoint, body) = api.wire(&request)?;
            self.send_authorized(endpoint, &body, false, None).await?
        };
        if !response.status().is_success() {
            return Err(status_error(response, "Images", self.error_mapping).await);
        }
        api.decode(&read_limited(response, MAX_IMAGE_RESPONSE_BYTES, "Images").await?)
    }

    async fn send_decision(
        &self,
        request: super::decisions::DecisionRequest<'_>,
    ) -> Result<super::decisions::DecisionAnswers> {
        let path = self.decisions_path.ok_or_else(|| {
            Error::Provider("decision models are unavailable for this provider".into())
        })?;
        let body = super::decisions::Body::new(&self.model, request);
        let response = self.send_authorized(path, &body, false, None).await?;
        if !response.status().is_success() {
            return Err(status_error(response, "Decisions", self.error_mapping).await);
        }
        let bytes =
            read_limited(response, super::decisions::MAX_RESPONSE_BYTES, "Decisions").await?;
        super::decisions::decode(&bytes, request, "Decisions")
    }

    fn response_body<'a>(&'a self, request: ModelRequest<'a>) -> Result<ResponsesBody<'a>> {
        let additional_tools = match self.tool_discovery {
            ToolDiscoveryWire::AdditionalTools => request.deferred_tools,
            ToolDiscoveryWire::Rebuild | ToolDiscoveryWire::InlineDeferred(_) => &[],
        };
        let mut metadata = RequestMetadata::new(
            &self.model,
            request,
            self.reasoning_effort(),
            self.reasoning_summary,
        );
        metadata.service_tier = self.service_tier();
        metadata.max_output_tokens = self.max_output_tokens;
        metadata.tool_choice = self.tool_choice(&request);
        Ok(ResponsesBody {
            metadata,
            tools: self.wire_request_tools(&request),
            input: WireInput::new(
                request.input,
                self.image_input,
                request.catalog_revision,
                additional_tools,
            )?,
        })
    }

    fn wire_request_tools<'a>(&'a self, request: &ModelRequest<'a>) -> WireTools<'a> {
        let native_search = match self.tool_discovery {
            ToolDiscoveryWire::InlineDeferred(kind) => Some(kind),
            ToolDiscoveryWire::Rebuild | ToolDiscoveryWire::AdditionalTools => None,
        };
        WireTools {
            functions: request.tools,
            deferred: if native_search.is_some() {
                request.deferred_tools
            } else {
                &[]
            },
            hosted: if request.allow_hosted_tools {
                &self.hosted_tools
            } else {
                &[]
            },
            native_search,
        }
    }

    fn decode_response(
        &self,
        response: Value,
        deferred_tools: &[Arc<ToolDefinition>],
    ) -> Result<ModelOutput> {
        let output = decode_response(response)?;
        if !matches!(self.tool_discovery, ToolDiscoveryWire::InlineDeferred(_)) {
            return Ok(output);
        }
        let deferred = deferred_tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<BTreeSet<_>>();
        let loaded = output
            .tool_calls
            .iter()
            .filter(|call| deferred.contains(call.name.as_ref()))
            .map(|call| call.name.to_string()) // rules-allow: the call keeps its name; the materialized-tool set owns a copy
            .collect::<Vec<_>>();
        output.with_materialized_tools(loaded)
    }

    async fn send_authorized(
        &self,
        endpoint: &str,
        body: &(impl serde::Serialize + Sync),
        streaming: bool,
        session_id: Option<&str>,
    ) -> Result<reqwest::Response> {
        self.send_authorized_with(streaming, session_id, || {
            Ok(self
                .client
                .post(self.base_url.operation_url(endpoint))
                .json(body))
        })
        .await
    }

    async fn send_authorized_with(
        &self,
        streaming: bool,
        session_id: Option<&str>,
        mut body: impl FnMut() -> Result<reqwest::RequestBuilder>,
    ) -> Result<reqwest::Response> {
        let mut retry = UnauthorizedRetry::default();
        loop {
            let request = body()?;
            let Some(auth) = &self.auth else {
                return super::transport::provider_request(request, self.headers, None)
                    .send()
                    .await
                    .map_err(|error| super::transport::request_error(error, "OpenAI"));
            };
            let authorization = auth.authorize_http(streaming, session_id).await?;
            let mut request = super::transport::provider_request(
                request,
                self.headers,
                Some(&authorization.token),
            );
            for (name, value) in authorization.headers {
                request = request.header(name, value.as_ref());
            }
            let response = request
                .send()
                .await
                .map_err(|error| super::transport::request_error(error, "OpenAI"))?;
            if response.status() != reqwest::StatusCode::UNAUTHORIZED
                || !retry
                    .retry_unauthorized(auth.as_ref(), &authorization.token)
                    .await?
            {
                return Ok(response);
            }
        }
    }
}

impl Model for OpenAi {
    fn transport_settings(&self) -> super::ModelTransportSettings {
        self.transport
    }

    fn info(&self) -> ModelInfo {
        ModelInfo {
            model: Arc::clone(&self.model),
            reasoning_effort: self.reasoning_effort.as_ref().map(Arc::clone),
        }
    }

    fn supports_tool_image_input(&self) -> bool {
        self.supports_image_input()
    }

    fn supports_image_input(&self) -> bool {
        self.image_input
    }

    fn supports_image_generation(&self) -> bool {
        self.image_api.is_some()
    }

    fn generate_image<'a>(
        &'a self,
        request: ImageGenerationRequest<'a>,
    ) -> BoxFuture<'a, Result<GeneratedImage>> {
        Box::pin(self.send_image(request))
    }

    fn decide<'a>(
        &'a self,
        request: super::decisions::DecisionRequest<'a>,
    ) -> BoxFuture<'a, Result<super::decisions::DecisionAnswers>> {
        Box::pin(self.send_decision(request))
    }

    fn supports_realtime_voice(&self) -> bool {
        self.realtime.is_some()
    }

    fn start_realtime_voice(
        &self,
        request: RealtimeVoiceRequest,
    ) -> BoxFuture<'_, Result<RealtimeVoiceCall>> {
        Box::pin(async move {
            self.realtime
                .as_ref()
                .ok_or_else(|| {
                    Error::Provider("realtime voice is unavailable for this provider".into())
                })?
                .start(request)
                .await
        })
    }

    fn prompt_cache_capability(&self) -> PromptCacheMode {
        PromptCacheMode::Implicit
    }

    fn tool_discovery(&self) -> ToolDiscoveryMode {
        self.tool_discovery.mode()
    }

    fn respond_prepared<'a>(
        &'a self,
        request: ModelRequest<'a>,
        events: ModelEventSink,
        media: super::MediaPreparation<'a>,
    ) -> BoxFuture<'a, Result<ModelOutput>> {
        Box::pin(self.send_response(request, events, Some(media)))
    }

    fn respond<'a>(
        &'a self,
        request: ModelRequest<'a>,
        events: ModelEventSink,
    ) -> BoxFuture<'a, Result<ModelOutput>> {
        Box::pin(self.send_response(request, events, None))
    }
}

/// Normalizes one Responses event stream shared by the HTTP and WebSocket transports.
pub(super) struct ResponsesStream {
    web_search_event_type: &'static str,
    web_searches: BTreeSet<String>,
    commentary: BTreeSet<String>,
    reasoning_part: Option<ReasoningPart>,
    output: BTreeMap<u64, Value>,
    next_output_index: u64,
}

/// What one applied stream event concluded.
pub(super) enum StreamStep {
    /// The response continues.
    Pending,
    /// The response completed; its streamed items fill any omitted output.
    Completed(CompletedResponse),
    /// The provider reported a failed response with this event.
    Failed(Value),
}

pub(super) struct CompletedResponse {
    pub(super) response: Value,
    /// Whether the stream already reported web search activity.
    pub(super) web_search_reported: bool,
}

impl ResponsesStream {
    pub(super) fn new(web_search_event_type: &'static str) -> Self {
        Self {
            web_search_event_type,
            web_searches: BTreeSet::new(),
            commentary: BTreeSet::new(),
            reasoning_part: None,
            output: BTreeMap::new(),
            next_output_index: 0,
        }
    }

    /// Forwards one event's normalized deltas and collects its completed output item.
    pub(super) async fn apply(
        &mut self,
        mut event: Value,
        events: &ModelEventSink,
    ) -> Result<StreamStep> {
        let pending = validate_stream_output(&event, &self.output)?;
        emit_ready_tool_calls(
            &self.output,
            pending.map(|index| (index, event.get("item").unwrap_or(&Value::Null))),
            &mut self.next_output_index,
            events,
        )
        .await?;
        let handled = emit_web_event(
            &event,
            &mut self.web_searches,
            events,
            self.web_search_event_type,
        )
        .await?
            || emit_reasoning_event(&event, &mut self.reasoning_part, events).await?
            || emit_text_event(&event, &mut self.commentary, events).await?;
        collect_stream_output(&mut event, &mut self.output, pending);
        if handled {
            return Ok(StreamStep::Pending);
        }
        Ok(match event.get("type").and_then(Value::as_str) {
            Some("response.completed") => {
                let response = event
                    .get_mut("response")
                    .map(Value::take)
                    .ok_or_else(|| Error::Provider("completion omitted response".into()))?;
                // Some providers only include discovery in the final output. Do not report
                // searches already delivered by output_item.done a second time.
                if let Some(items) = response.get("output").and_then(Value::as_array) {
                    let mut reported: BTreeSet<_> = self
                        .output
                        .values()
                        .filter(|item| is_discovery(item))
                        .filter_map(|item| hosted_call_id(item).ok())
                        .collect();
                    for (index, item) in items
                        .iter()
                        .enumerate()
                        .filter(|(_, item)| is_discovery(item))
                    {
                        if reported.insert(hosted_call_id(item)?)
                            && let Some(mut execution) =
                                hosted_execution(Some(item), self.web_search_event_type)?
                        {
                            execution.output_index = Some(index);
                            events(ModelEvent::HostedToolCompleted(execution)).await?;
                        }
                    }
                }
                StreamStep::Completed(CompletedResponse {
                    response: attach_stream_output(response, std::mem::take(&mut self.output)),
                    web_search_reported: !self.web_searches.is_empty(),
                })
            }
            Some("error" | "response.failed" | "response.incomplete") => StreamStep::Failed(event),
            _ => StreamStep::Pending,
        })
    }
}

fn validate_stream_output(event: &Value, output: &BTreeMap<u64, Value>) -> Result<Option<u64>> {
    if event.get("type").and_then(Value::as_str) != Some("response.output_item.done") {
        return Ok(None);
    }
    event
        .get("item")
        .ok_or_else(|| Error::Provider("completed output item omitted item".into()))?;
    let index = event
        .get("output_index")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            output
                .last_key_value()
                .map_or(0, |(index, _)| index.saturating_add(1))
        });
    if output.len() >= MAX_STREAM_OUTPUT_ITEMS && !output.contains_key(&index) {
        return Err(Error::Provider(
            format!("response returned more than {MAX_STREAM_OUTPUT_ITEMS} output items").into(),
        ));
    }
    if output.contains_key(&index) {
        return Err(Error::Provider(
            format!("response repeated output item index {index}").into(),
        ));
    }
    Ok(Some(index))
}

fn collect_stream_output(event: &mut Value, output: &mut BTreeMap<u64, Value>, index: Option<u64>) {
    if let Some(index) = index {
        output.insert(index, event["item"].take());
    }
}

async fn emit_ready_tool_calls(
    output: &BTreeMap<u64, Value>,
    pending: Option<(u64, &Value)>,
    next_output_index: &mut u64,
    events: &ModelEventSink,
) -> Result<()> {
    // A newly completed item can release buffered calls before its borrowed event handlers run.
    while let Some(item) = output.get(next_output_index).or_else(|| {
        pending
            .filter(|(index, _)| *index == *next_output_index)
            .map(|(_, item)| item)
    }) {
        if item.get("type").and_then(Value::as_str) == Some("function_call") {
            let call = super::decode_tool_call(item)?;
            events(ModelEvent::ToolCallReady(call)).await?;
        }
        *next_output_index = next_output_index
            .checked_add(1)
            .ok_or_else(|| Error::Provider("Responses output index overflowed".into()))?;
    }
    Ok(())
}

fn attach_stream_output(mut response: Value, output: BTreeMap<u64, Value>) -> Value {
    // Completed output owns its final annotations; item snapshots only fill omitted output.
    let needs_stream_output = response.is_object()
        && response
            .get("output")
            .is_none_or(|value| matches!(value, Value::Array(items) if items.is_empty()));
    if needs_stream_output && !output.is_empty() {
        super::set_field(
            &mut response,
            "output",
            Value::Array(output.into_values().collect()),
        );
    }
    response
}

pub(super) fn wire_tools<'a>(
    tools: &'a [Arc<ToolDefinition>],
    hosted_tools: &'a [Value],
    allow_hosted_tools: bool,
) -> WireTools<'a> {
    WireTools {
        functions: tools,
        deferred: &[],
        hosted: if allow_hosted_tools {
            hosted_tools
        } else {
            &[]
        },
        native_search: None,
    }
}

fn web_search_item<'a>(event: &'a Value, kind: &str) -> Option<&'a Value> {
    event
        .get("item")
        .filter(|item| item.get("type").and_then(Value::as_str) == Some(kind))
}

/// Reports URL citations as web activity when the stream showed no search of its own.
pub(super) async fn emit_citation_web_search(
    output: &ModelOutput,
    web_search_reported: bool,
    events: &ModelEventSink,
) -> Result<()> {
    const CALL_ID: &str = "citations";
    if web_search_reported
        || !output.content().iter().any(|part| {
            part.annotations
                .iter()
                .any(|annotation| matches!(annotation, ModelStepAnnotation::UrlCitation { .. }))
        })
    {
        return Ok(());
    }
    events(ModelEvent::WebSearchStarted {
        call_id: CALL_ID.into(),
    })
    .await?;
    events(ModelEvent::WebSearchCompleted {
        call_id: CALL_ID.into(),
        action: WebSearchAction::Other,
    })
    .await
}

async fn emit_web_event(
    event: &Value,
    seen: &mut BTreeSet<String>,
    events: &ModelEventSink,
    kind: &str,
) -> Result<bool> {
    if event.get("type").and_then(Value::as_str) == Some("response.output_item.added")
        && let Some(item) = event.get("item")
        && item
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| !matches!(*kind, "program_output" | "shell_call_output"))
            .filter(|kind| !super::is_tool_search(kind) || item["execution"] != "client")
            .and_then(|item_kind| hosted_fields(item_kind, kind))
            .is_some()
    {
        events(ModelEvent::HostedToolStarted {
            call_id: HostedCallId::new(hosted_call_id(item)?)?,
        })
        .await?;
    }
    let handled = if let Some(item) = web_search_item(event, kind) {
        let call_id = required_string(item, "id")?;
        if !seen.contains(call_id) {
            seen.insert(call_id.to_owned());
            events(ModelEvent::WebSearchStarted {
                call_id: call_id.into(),
            })
            .await?;
        }
        if event.get("type").and_then(Value::as_str) == Some("response.output_item.done") {
            events(ModelEvent::WebSearchCompleted {
                call_id: call_id.into(),
                action: decode_web_action(item),
            })
            .await?;
        }
        true
    } else {
        false
    };
    if event.get("type").and_then(Value::as_str) == Some("response.output_item.done")
        && event.pointer("/item/type").and_then(Value::as_str) != Some("program")
        && let Some(mut execution) = hosted_execution(event.get("item"), kind)?
    {
        execution.output_index = event["output_index"]
            .as_u64()
            .and_then(|index| usize::try_from(index).ok());
        events(ModelEvent::HostedToolCompleted(execution)).await?;
    }
    Ok(handled)
}

fn hosted_fields(kind: &str, web_kind: &str) -> Option<(&'static str, &'static str)> {
    if kind == web_kind {
        return Some(("web_search", "action"));
    }
    match kind {
        kind if super::is_tool_search(kind) => Some((super::TOOLS_SEARCH_NAME, "arguments")),
        "file_search_call" => Some(("file_search", "queries")),
        "code_interpreter_call" => Some(("code_interpreter", "code")),
        "image_generation_call" => Some(("image_generation", "prompt")),
        "mcp_call" => Some(("mcp", "arguments")),
        "mcp_list_tools" => Some(("mcp_list_tools", "server_label")),
        "program" => Some(("programmatic_tool_calling", "code")),
        "program_output" => Some(("programmatic_tool_calling", "result")),
        "shell_call_output" => Some(("shell", "output")),
        _ => None,
    }
}

fn is_discovery(item: &Value) -> bool {
    item.get("type")
        .and_then(Value::as_str)
        .is_some_and(super::is_tool_search)
        && item["execution"] != "client"
        && item
            .get("status")
            .is_none_or(|status| status == "completed")
}

fn hosted_call_id(item: &Value) -> Result<&str> {
    super::nonempty_string(item, "call_id").map_or_else(|| required_string(item, "id"), Ok)
}

fn hosted_execution(item: Option<&Value>, web_kind: &str) -> Result<Option<HostedToolExecution>> {
    let Some(item) = item else {
        return Ok(None);
    };
    let Some(kind) = item.get("type").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some((hosted_name, field)) = hosted_fields(kind, web_kind) else {
        return Ok(None);
    };
    // Output-only items prove execution but do not disclose its original inputs.
    let (name, arguments) = if matches!(kind, "program_output" | "shell_call_output") {
        (hosted_name, None)
    } else if kind == web_kind {
        let action = item.get("action");
        let operation = action
            .and_then(|action| action.get("type"))
            .and_then(Value::as_str);
        let name = match operation {
            Some("open_page") => "open_page",
            Some("find_in_page") => "find_in_page",
            _ => "web_search",
        };
        let known_input = match operation {
            Some("search") => action.is_some_and(|action| {
                action
                    .get("query")
                    .and_then(Value::as_str)
                    .is_some_and(|query| !query.is_empty())
                    || action
                        .get("queries")
                        .and_then(Value::as_array)
                        .is_some_and(|queries| {
                            !queries.is_empty()
                                && queries.iter().all(|query| {
                                    query.as_str().is_some_and(|query| !query.is_empty())
                                })
                        })
            }),
            Some("open_page") => {
                action.is_some_and(|action| action.get("url").and_then(Value::as_str).is_some())
            }
            Some("find_in_page") => action.is_some_and(|action| {
                action.get("url").and_then(Value::as_str).is_some()
                    && action.get("pattern").and_then(Value::as_str).is_some()
            }),
            _ => false,
        };
        // Copy only the disclosed inputs; `sources` can be large and is reported separately.
        let arguments = action
            .and_then(Value::as_object)
            .filter(|_| known_input)
            .map(|action| {
                action
                    .iter()
                    .filter(|(key, _)| !matches!(key.as_str(), "type" | "sources"))
                    .map(|(key, value)| (key.to_owned(), super::disclosed(value)))
                    .collect()
            });
        (name, arguments)
    } else if hosted_name == super::TOOLS_SEARCH_NAME {
        if !is_discovery(item) {
            return Ok(None);
        }
        let arguments = item.get(field).filter(|input| !input.is_null());
        let arguments = match arguments {
            Some(Value::String(encoded)) => serde_json::from_str(encoded).ok(),
            other => other.map(super::disclosed),
        };
        let query = item.get("query").and_then(Value::as_str);
        (
            hosted_name,
            query
                .map(|query| serde_json::json!({"query": query}))
                .or(arguments),
        )
    } else {
        let arguments = item.get(field).filter(|input| !input.is_null()).map(|_| {
            std::iter::once(field)
                .chain(
                    ["container_id", "server_label", "name"]
                        .into_iter()
                        .filter(|metadata| *metadata != field),
                )
                .filter_map(|key| {
                    item.get(key)
                        .map(|value| (key.to_owned(), super::disclosed(value)))
                })
                .collect()
        });
        (hosted_name, arguments)
    };
    let sources = item
        .pointer("/action/sources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|source| source.get("url").and_then(Value::as_str));
    HostedToolExecution::new(
        HostedCallId::new(hosted_call_id(item)?)?,
        name,
        arguments,
        None,
        sources,
    )
    .map(Some)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReasoningPartKind {
    Summary,
    Content,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ReasoningPart {
    kind: ReasoningPartKind,
    output_index: usize,
    part_index: usize,
}

async fn emit_reasoning_event(
    event: &Value,
    previous_part: &mut Option<ReasoningPart>,
    events: &ModelEventSink,
) -> Result<bool> {
    let (kind, part_field) = match event.get("type").and_then(Value::as_str) {
        Some("response.reasoning_summary_text.delta") => {
            (ReasoningPartKind::Summary, "summary_index")
        }
        Some("response.reasoning_text.delta") => (ReasoningPartKind::Content, "content_index"),
        _ => return Ok(false),
    };
    let Some(delta) = event
        .get("delta")
        .and_then(Value::as_str)
        .filter(|delta| !delta.is_empty())
    else {
        return Ok(true);
    };
    let part = reasoning_part(event, kind, part_field);
    // The normalized delta is one text stream, so match replay's newline between parts.
    let separator = if let Some(part) = part {
        previous_part
            .replace(part)
            .is_some_and(|previous| previous != part)
    } else {
        *previous_part = None;
        false
    };
    events(ModelEvent::ReasoningDelta(if separator {
        format!("\n{delta}")
    } else {
        delta.to_owned()
    }))
    .await?;
    Ok(true)
}

fn reasoning_part(
    event: &Value,
    kind: ReasoningPartKind,
    part_field: &str,
) -> Option<ReasoningPart> {
    Some(ReasoningPart {
        kind,
        output_index: usize::try_from(event.get("output_index")?.as_u64()?).ok()?,
        part_index: usize::try_from(event.get(part_field)?.as_u64()?).ok()?,
    })
}

async fn emit_text_event(
    event: &Value,
    commentary: &mut BTreeSet<String>,
    events: &ModelEventSink,
) -> Result<bool> {
    match event.get("type").and_then(Value::as_str) {
        Some("response.output_item.added") => {
            let Some(item) = event.get("item").filter(|item| {
                item.get("type").and_then(Value::as_str) == Some("message")
                    && item.get("phase").and_then(Value::as_str) == Some("commentary")
            }) else {
                return Ok(false);
            };
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                return Ok(false);
            };
            commentary.insert(id.to_owned());
            Ok(true)
        }
        Some("response.output_item.done") => Ok(event
            .get("item")
            .and_then(|item| item.get("id"))
            .and_then(Value::as_str)
            .is_some_and(|id| commentary.remove(id))),
        Some("response.output_text.delta") => {
            let Some(delta) = event.get("delta").and_then(Value::as_str) else {
                return Ok(true);
            };
            let is_commentary = event
                .get("item_id")
                .and_then(Value::as_str)
                .is_some_and(|id| commentary.contains(id));
            if is_commentary {
                events(ModelEvent::CommentaryDelta(delta.to_owned())).await?;
            } else {
                events(ModelEvent::TextDelta(delta.to_owned())).await?;
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn decode_web_action(item: &Value) -> WebSearchAction {
    let Some(action) = item.get("action") else {
        return WebSearchAction::Other;
    };
    let string = |field| action.get(field).and_then(Value::as_str).map(str::to_owned);
    match action.get("type").and_then(Value::as_str) {
        Some("search") => {
            let mut queries = action
                .get("queries")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|query| !query.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if queries.is_empty()
                && let Some(query) = string("query").filter(|query| !query.is_empty())
            {
                queries.push(query);
            }
            if queries.is_empty() {
                WebSearchAction::Other
            } else {
                WebSearchAction::Search { queries }
            }
        }
        Some("open_page") => WebSearchAction::OpenPage { url: string("url") },
        Some("find_in_page") => WebSearchAction::FindInPage {
            url: string("url"),
            pattern: string("pattern"),
        },
        _ => WebSearchAction::Other,
    }
}

pub(super) fn decode_response(mut response: Value) -> Result<ModelOutput> {
    let end_turn = response
        .get("end_turn")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut output = response
        .get_mut("output")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .ok_or_else(|| Error::Provider("response omitted output".into()))?;
    for item in &mut output {
        strip_replay_wire_metadata(item);
        if item.get("type").and_then(Value::as_str) != Some("reasoning") {
            continue;
        }
        let text = |field| {
            item.get(field)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let reasoning = text("summary");
        let reasoning = if reasoning.is_empty() {
            text("content")
        } else {
            reasoning
        };
        if !reasoning.is_empty() {
            item[super::REPLAY_REASONING_FIELD] = Value::String(reasoning);
        }
    }
    ModelOutput::from_output(output, end_turn, decode_usage(response.get("usage"))?)
}

fn strip_replay_wire_metadata(item: &mut Value) {
    let item_type = item.get("type").and_then(Value::as_str);
    let strip_format = item_type == Some("reasoning");
    let strip_status = matches!(item_type, Some("message" | "reasoning" | "function_call"));
    let Some(fields) = item.as_object_mut() else {
        return;
    };
    if strip_format {
        fields.remove("format");
    }
    if strip_status {
        fields.remove("status");
    }
}

fn required_string<'a>(item: &'a Value, field: &str) -> Result<&'a str> {
    super::nonempty_string(item, field)
        .ok_or_else(|| Error::Provider(format!("function call omitted {field}").into()))
}

fn decode_usage(usage: Option<&Value>) -> Result<TokenUsage> {
    let value = |pointer| -> Result<i64> {
        Ok(usage_i64(usage, pointer, "Responses")?.unwrap_or_default())
    };
    Ok(TokenUsage {
        input_tokens: value("/input_tokens")?,
        cached_input_tokens: value("/input_tokens_details/cached_tokens")?,
        cache_write_input_tokens: value("/input_tokens_details/cache_write_tokens")?,
        output_tokens: value("/output_tokens")?,
        reasoning_output_tokens: value("/output_tokens_details/reasoning_tokens")?,
        total_tokens: value("/total_tokens")?,
    })
}

#[cfg(test)]
mod tests;

pub(super) fn response_error(event: &Value) -> String {
    super::transport::ErrorFields::parse(event)
        .message
        .unwrap_or("response failed")
        .to_owned()
}

pub(super) fn response_provider_error(event: &Value, retry_after: Option<String>) -> ProviderError {
    mapped_response_error(event, retry_after, super::openai::classify_error)
}

pub(super) fn mapped_response_error(
    event: &Value,
    retry_after: Option<String>,
    mapping: ErrorMapping,
) -> ProviderError {
    let fields = super::transport::ErrorFields::parse(event);
    let message = fields.message.unwrap_or("response failed");
    let error = match event
        .get("status")
        .and_then(Value::as_u64)
        .or(fields.numeric_code)
        .and_then(|status| u16::try_from(status).ok())
        .filter(|status| (400..=599).contains(status))
    {
        Some(status) => ProviderError::http(message, status, retry_after),
        None => ProviderError::new(message),
    };
    mapping(
        error.with_request_id(fields.request_id.map(str::to_owned)),
        fields,
    )
}
