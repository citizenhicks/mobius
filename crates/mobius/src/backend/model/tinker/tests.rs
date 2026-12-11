use std::sync::Arc;

use serde_json::json;

use super::super::chat_completions::ChatStream as _;
use super::super::transport::SseHandler as _;
use super::*;
use crate::backend::model::chat_completions::{ChatCompletions, request_body};
use crate::backend::model::provider::{
    BaseUrl, HostedWebSearch, ProviderBuildConfig, ProviderCredential,
};
use crate::backend::model::test_support::{capture_http_request, record_events};
use crate::backend::model::transport::ApiKeyModel;
use crate::backend::model::{
    ModelRequest, ModelTransportSettings, PromptCacheIdentity, ToolDefinition, user_message,
};
use crate::protocol::ModelEvent;

type Tinker = ChatCompletions<TinkerDialect>;

#[test]
fn image_input_is_enabled_only_for_inkling_base_and_lora_models() {
    let definition = provider();
    assert!(definition.supports_image_input());
    for base_url in [
        MANIFEST.base_url.as_str(),
        "https://tinker.thinkingmachines.dev/services/tinker-prod/oai/api/v1",
        "https://custom.example/v1",
    ] {
        for (id, supports_images) in [
            ("thinkingmachines/Inkling-2-Small:peft:262144:serving", true),
            (
                "thinkingmachines/Inkling-2-Small:peft:262144:serving;tinker://run-123/sampler_weights/step-50",
                true,
            ),
            ("thinkingmachines/Inkling-2-Mini:peft:262144:serving", true),
            (
                "thinkingmachines/Inkling-2-Mini:peft:262144:serving;tinker://run-456/sampler_weights/final",
                true,
            ),
            ("zai-org/GLM-5.3:peft:262144:serving", false),
            (
                "zai-org/GLM-5.3:peft:262144:serving;tinker://run-789/sampler_weights/final",
                false,
            ),
            ("zai-org/GLM-5.3-Flash:peft:262144:serving", false),
            (
                "deepseek-ai/DeepSeek-V4.1-Flash-1017:peft:262144:serving",
                false,
            ),
            ("Qwen/Qwen4-35B-A3B:peft:262144:serving", false),
            ("Qwen/Qwen3.8-27B:peft:262144:serving", false),
            (
                "thinkingmachines/Inkling-2-Small:peft:262144:serving-other",
                false,
            ),
            ("custom-model", false),
        ] {
            let model = definition
                .build(ProviderBuildConfig {
                    capability: None,
                    tool_discovery: None,
                    credential: ProviderCredential::ApiKey("test-key".into()),
                    model: id.into(),
                    base_url: Some(BaseUrl::new(base_url).expect("endpoint")),
                    reasoning_effort: None,
                    service_tier: None,
                    web_search: HostedWebSearch::Off,
                    http: ModelTransportSettings::default()
                        .streaming_client()
                        .expect("streaming client"),
                    transport: ModelTransportSettings::default(),
                })
                .expect("build provider");
            assert_eq!(model.supports_image_input(), supports_images, "{id}");
            assert!(!model.supports_tool_image_input(), "{id}");
        }
    }
}

#[tokio::test]
async fn credentialless_post_uses_custom_path_and_omits_authorization() {
    let (address, server) = capture_http_request().await;
    let provider = Tinker::from_config(
        ApiKeyModel::new(
            None,
            BaseUrl::new(format!("http://{address}/prod/oai/api/v1")).expect("loopback URL"),
            "thinkingmachines/Inkling-2-Small:peft:262144:serving".into(),
            ModelTransportSettings::default()
                .streaming_client()
                .expect("streaming client"),
            ModelTransportSettings::default(),
        )
        .expect("credentialless provider"),
    );

    super::super::chat_completions::post(
        &provider.config.client,
        &provider.config.base_url,
        provider.config.api_key.as_deref(),
        b"{}".to_vec(),
        "Tinker",
        None,
        super::super::openai::classify_error,
    )
    .await
    .expect("credentialless request");

    let request = server.await.expect("HTTP server").to_ascii_lowercase();
    assert!(request.starts_with("post /prod/oai/api/v1/chat/completions http/1.1\r\n"));
    assert!(!request.contains("authorization:"));
}

#[test]
fn responses_history_becomes_tinker_messages_and_tools() {
    let lora_model =
        "thinkingmachines/Inkling-2-Small:peft:262144:serving;tinker://run-1/sampler_weights/v1";
    let provider = Tinker::new("test-key", MANIFEST.base_url.share(), lora_model)
        .expect("provider")
        .with_reasoning_effort("high")
        .expect("reasoning");
    let input = vec![
        user_message("Inspect both files."),
        json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "I will inspect them."}],
            (REPLAY_REASONING_FIELD): "Use parallel reads."
        }),
        json!({
            "type": "function_call",
            "call_id": "call-a",
            "name": "read",
            "arguments": "{\"path\":\"a.rs\"}"
        }),
        json!({
            "type": "function_call",
            "call_id": "call-b",
            "name": "read",
            "arguments": "{\"path\":\"b.rs\"}"
        }),
        json!({"type": "function_call_output", "call_id": "call-a", "output": [{"type": "input_text", "text": "A"}]}),
        json!({"type": "function_call_output", "call_id": "call-b", "output": [{"type": "input_text", "text": "B"}]}),
    ];
    let tools = [Arc::new(ToolDefinition {
        name: "read".into(),
        description: "Read a file".into(),
        parameters: json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
    })];
    let request = ModelRequest {
        session_id: None,
        cancellation: None,
        prompt_cache: Some(PromptCacheIdentity {
            key: "hashed-session-7",
            context_epoch: 0,
        }),
        instructions: "Be precise.",
        input: (&input).into(),
        catalog_revision: "catalog-1",
        tools: &tools,
        deferred_tools: &[],
        allow_hosted_tools: true,
        allow_continuation: true,
    };

    let body = serde_json::to_value(request_body(&provider, request).expect("request body"))
        .expect("JSON body");

    assert_eq!(body["model"], lora_model);
    assert_eq!(body["reasoning_effort"], "high");
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(body["parallel_tool_calls"], true);
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": "Be precise."},
            {"role": "user", "content": "Inspect both files."},
            {
                "role": "assistant",
                "content": "I will inspect them.",
                "reasoning_content": "Use parallel reads.",
                "tool_calls": [
                    {
                        "id": "call-a",
                        "type": "function",
                        "function": {"name": "read", "arguments": "{\"path\":\"a.rs\"}"}
                    },
                    {
                        "id": "call-b",
                        "type": "function",
                        "function": {"name": "read", "arguments": "{\"path\":\"b.rs\"}"}
                    }
                ]
            },
            {"role": "tool", "tool_call_id": "call-a", "content": "A"},
            {"role": "tool", "tool_call_id": "call-b", "content": "B"}
        ])
    );
}

#[tokio::test]
async fn stream_normalizes_deltas_tools_cached_usage_and_errors() {
    let (events, seen) = record_events();
    let mut stream = TextStream::default();
    for chunk in [
        json!({
            "choices": [{
                "delta": {
                    "reasoning_content": "Plan.",
                    "content": "Reading.",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-1",
                        "function": {"name": "read", "arguments": "{\"path\":"}
                    }]
                }
            }],
            "usage": null
        }),
        json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {"arguments": "\"README.md\"}"}
                    }]
                }
            }],
            "usage": {
                "prompt_tokens": 100,
                "prompt_tokens_details": {"cached_tokens": 80},
                "completion_tokens": 12,
                "total_tokens": 112
            }
        }),
    ] {
        stream
            .apply_data(&chunk.to_string(), &events)
            .await
            .expect("chunk");
    }
    stream.apply_data("[DONE]", &events).await.expect("done");

    let output = stream.finish().expect("normalized output");
    assert_eq!(output.tool_calls()[0].arguments["path"], "README.md");
    assert_eq!(output.usage().input_tokens, 100);
    assert_eq!(output.usage().cached_input_tokens, 80);
    assert_eq!(output.usage().output_tokens, 12);
    assert!(matches!(
        seen.lock().expect("events lock").as_slice(),
        [ModelEvent::ReasoningDelta(_), ModelEvent::TextDelta(_)]
    ));

    let mut failed = TextStream::default();
    let error = failed
        .apply_data(
            r#"{"error":{"message":"invalid reasoning_effort","type":"invalid_request_error","request_id":"req_123"}}"#,
            &events,
        )
        .await
        .expect_err("stream error");
    assert!(error.to_string().contains("invalid reasoning_effort"));
}
