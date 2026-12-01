use super::super::chat_completions::ChatStream as _;
use super::super::transport::SseHandler as _;
use crate::backend::model::ToolDefinition;
use crate::protocol::ModelEvent;
use serde_json::json;
use std::sync::Arc;

use super::*;
use crate::backend::model::ModelRequest;
use crate::backend::model::ModelTransportSettings;
use crate::backend::model::PromptCacheIdentity;
use crate::backend::model::chat_completions::request_body;
use crate::backend::model::provider::BaseUrl;
use crate::backend::model::test_support::capture_http_request;
use crate::backend::model::transport::ApiKeyModel;
use crate::backend::model::user_message;

#[tokio::test]
async fn credentialless_post_uses_custom_path_and_omits_authorization() {
    let (address, server) = capture_http_request().await;
    let provider = Kimi::from_config(
        ApiKeyModel::new(
            None,
            BaseUrl::new(format!("http://{address}/proxy")).unwrap(),
            "test-model".into(),
            crate::backend::model::ModelTransportSettings::default()
                .streaming_client()
                .unwrap(),
            ModelTransportSettings::default(),
        )
        .expect("credentialless provider"),
    );

    super::super::chat_completions::post(
        &provider.config.client,
        &provider.config.base_url,
        provider.config.api_key.as_deref(),
        b"{}".to_vec(),
        "Kimi",
        None,
        super::super::openai::classify_error,
    )
    .await
    .expect("credentialless request");

    let request = server.await.expect("HTTP server").to_ascii_lowercase();
    assert!(request.starts_with("post /proxy/chat/completions http/1.1\r\n"));
    assert!(!request.contains("authorization:"));
}

#[test]
fn responses_history_becomes_kimi_messages_and_tools() {
    let provider = Kimi::new(
        "test-key",
        MANIFEST.base_url.share(),
        CATALOG.default_model.as_deref().expect("default model"),
    )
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

    assert_eq!(body["model"], "kimi-k3.1-pro");
    assert_eq!(body["reasoning_effort"], "high");
    assert_eq!(body["prompt_cache_key"], "hashed-session-7");
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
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
    assert_eq!(
        body["tools"],
        json!([{
            "type": "function",
            "function": {
                "name": "read",
                "description": "Read a file",
                "parameters": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }
            }
        }])
    );
}

#[tokio::test]
async fn stream_normalizes_deltas_tools_usage_and_errors() {
    let (events, seen) = crate::backend::model::test_support::record_events();
    let mut stream = TextStream::default();
    stream
        .apply_data(
            &json!({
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
                }]
            })
            .to_string(),
            &events,
        )
        .await
        .expect("first delta");
    stream
        .apply_data(
            &json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": {"arguments": "\"README.md\"}"}
                        }]
                    }
                }],
                "usage": {
                    "prompt_tokens": 10,
                    "prompt_tokens_details": {"cached_tokens": 4},
                    "completion_tokens": 3,
                    "total_tokens": 13
                }
            })
            .to_string(),
            &events,
        )
        .await
        .expect("second delta");
    stream.apply_data("[DONE]", &events).await.expect("done");

    let output = stream.finish().expect("normalized output");
    assert_eq!(output.text(), "");
    assert_eq!(output.output()[0]["phase"], "commentary");
    assert_eq!(output.tool_calls()[0].arguments["path"], "README.md");
    assert_eq!(output.usage().cached_input_tokens, 4);
    assert!(matches!(
        seen.lock().expect("events lock").as_slice(),
        [ModelEvent::ReasoningDelta(_), ModelEvent::TextDelta(_)]
    ));

    let mut failed = TextStream::default();
    let error = failed
        .apply_data(r#"{"error":{"message":"quota"}} "#, &events)
        .await
        .expect_err("stream error");
    assert!(error.to_string().contains("quota"));
}

#[tokio::test]
async fn stream_accepts_null_usage_before_the_final_usage_chunk() {
    let (events, _seen) = crate::backend::model::test_support::record_events();
    let mut stream = TextStream::default();
    for chunk in [
        json!({"choices": [{"delta": {"content": "Done."}}], "usage": null}),
        json!({"choices": [{"delta": {}}], "usage": {"prompt_tokens": 118, "completion_tokens": 53}}),
    ] {
        stream
            .apply_data(&chunk.to_string(), &events)
            .await
            .expect("stream chunk");
    }
    stream.apply_data("[DONE]", &events).await.expect("done");

    assert_eq!(stream.finish().expect("output").usage().input_tokens, 118);
}
