use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::Barrier;

use super::*;
use crate::protocol::{
    ContentPart, FrontendBlockFormat, MessageAuthor, MessageSource, SessionFileReference,
    ToolCallBeginEvent, ToolContent, ToolResponse,
};

struct EchoReadTool {
    definition: Arc<ToolDefinition>,
    barrier: Option<Arc<Barrier>>,
    calls: Arc<AtomicUsize>,
}

impl EchoReadTool {
    fn new(name: &str, barrier: Option<Arc<Barrier>>) -> Self {
        Self {
            definition: Arc::new(ToolDefinition {
                name: name.into(),
                description: "Read and echo a value.\nSecond line.".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "required": ["value"],
                    "additionalProperties": false,
                    "properties": {
                        "value": { "type": "string" },
                        "tag": { "type": "string" },
                        "mode": { "type": "string", "enum": ["short", "full"] },
                        "items": { "type": "array", "items": { "type": "integer" } }
                    }
                }),
            }),
            barrier,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl Tool for EchoReadTool {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &self.definition
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn read_only(&self) -> bool {
        true
    }

    fn call(&self, _context: ToolContext, arguments: Value) -> BoxFuture<'_, Result<ToolResponse>> {
        let barrier = self.barrier.as_ref().map(Arc::clone);
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            if let Some(barrier) = barrier {
                barrier.wait().await;
            }
            let value = arguments
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let tag = arguments
                .get("tag")
                .and_then(Value::as_str)
                .unwrap_or("none");
            Ok(format!("{value}:{tag}").into())
        })
    }
}

struct MutatingTool {
    definition: Arc<ToolDefinition>,
    exposure: ToolExposure,
    calls: Arc<AtomicUsize>,
}

impl MutatingTool {
    fn new(name: &str, exposure: ToolExposure) -> Self {
        Self {
            definition: Arc::new(ToolDefinition {
                name: name.into(),
                description: "Mutate workspace state.".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "required": ["value"],
                    "additionalProperties": false,
                    "properties": {
                        "value": { "type": "string" }
                    }
                }),
            }),
            exposure,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl Tool for MutatingTool {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &self.definition
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn approval(&self) -> ApprovalRequirement {
        ApprovalRequirement::Always
    }

    fn call(&self, context: ToolContext, arguments: Value) -> BoxFuture<'_, Result<ToolResponse>> {
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            let _permit = context.permissions.mutation()?;
            calls.fetch_add(1, Ordering::SeqCst);
            let value = arguments
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Ok(format!("mutated:{value}").into())
        })
    }
}

struct DeferredReadTool {
    definition: Arc<ToolDefinition>,
}

impl DeferredReadTool {
    fn new(name: &str, description: &str) -> Self {
        Self {
            definition: Arc::new(ToolDefinition {
                name: name.into(),
                description: description.into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "required": ["key"],
                    "additionalProperties": false,
                    "properties": {
                        "key": { "type": "string" }
                    }
                }),
            }),
        }
    }
}

impl Tool for DeferredReadTool {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &self.definition
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Deferred
    }

    fn read_only(&self) -> bool {
        true
    }

    fn call(&self, _context: ToolContext, arguments: Value) -> BoxFuture<'_, Result<ToolResponse>> {
        Box::pin(async move {
            let key = arguments
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Ok(format!("secret:{key}").into())
        })
    }
}

struct PaidAndBinaryTool {
    definition: Arc<ToolDefinition>,
    route: &'static str,
    tokens: i64,
    emit_file: bool,
}

impl Tool for PaidAndBinaryTool {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &self.definition
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    fn read_only(&self) -> bool {
        true
    }

    fn call(&self, context: ToolContext, _arguments: Value) -> BoxFuture<'_, Result<ToolResponse>> {
        let route = self.route;
        let tokens = self.tokens;
        let emit_file = self.emit_file;
        Box::pin(async move {
            context.report_usage(
                route,
                TokenUsage {
                    total_tokens: tokens,
                    ..TokenUsage::default()
                },
            )?;
            let mut parts = vec![ContentPart::Text {
                text: format!("billed:{route}"),
            }];
            if emit_file {
                parts.push(ContentPart::File {
                    file: SessionFileReference {
                        id: "file-1".into(),
                        name: "report.bin".into(),
                        media_type: "application/octet-stream".into(),
                        size: 12,
                    },
                });
            }
            Ok(ToolResponse::Completed {
                content: ToolContent(parts),
                is_error: false,
            })
        })
    }
}

struct DynamicPolicyTool {
    definition: Arc<ToolDefinition>,
}

impl Tool for DynamicPolicyTool {
    fn definition(&self) -> &Arc<ToolDefinition> {
        &self.definition
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    fn approval(&self) -> ApprovalRequirement {
        ApprovalRequirement::Always
    }

    fn approval_for(&self, arguments: &Value) -> ApprovalRequirement {
        if arguments.get("mode").and_then(Value::as_str) == Some("read") {
            ApprovalRequirement::Never
        } else {
            ApprovalRequirement::Always
        }
    }

    fn read_only_for(&self, arguments: &Value) -> bool {
        arguments.get("mode").and_then(Value::as_str) == Some("read")
    }

    fn call(&self, context: ToolContext, arguments: Value) -> BoxFuture<'_, Result<ToolResponse>> {
        Box::pin(async move {
            let mode = arguments
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("write");
            if mode != "read" {
                let _permit = context.permissions.mutation()?;
            }
            Ok(format!("mode:{mode}").into())
        })
    }
}

fn build_code_catalog(tools: Vec<Arc<dyn Tool>>) -> Catalog {
    let mut catalog = Catalog::default();
    for tool in tools {
        catalog.register(tool).expect("register tool");
    }
    catalog.register_code_mode().expect("register execute_code");
    catalog.register_search().expect("register tools_search");
    catalog.finalize().expect("finalize catalog");
    catalog
}

fn code_call(call_id: &str, code: &str) -> ToolCall {
    ToolCall {
        call_id: call_id.into(),
        name: EXECUTE_CODE_NAME.into(),
        arguments: serde_json::json!({ "code": code }),
    }
}

#[test]
fn code_mode_projects_single_tool_with_python_stubs_and_rejects_direct_calls() {
    let mut catalog = Catalog::default();
    assert!(
        catalog
            .register(Arc::new(EchoReadTool::new(EXECUTE_CODE_NAME, None)))
            .is_err(),
        "execute_code name must be reserved"
    );
    catalog
        .register(Arc::new(EchoReadTool::new("echo-tool", None)))
        .expect("register hyphenated direct tool");
    catalog
        .register(Arc::new(DeferredReadTool::new(
            "secret_lookup",
            "Find secret values",
        )))
        .expect("register deferred tool");
    catalog
        .register(Arc::new(MutatingTool::new(
            "hidden_tool",
            ToolExposure::Hidden,
        )))
        .expect("register hidden tool");
    catalog.register_code_mode().expect("register execute_code");
    catalog.register_search().expect("register tools_search");
    catalog.finalize().expect("finalize catalog");

    let prepared = catalog
        .prepare((&[]).into(), Cow::Owned(catalog.exposed_names()))
        .expect("prepare code catalog");
    assert_eq!(prepared.direct().len(), 1);
    assert_eq!(prepared.direct()[0].name, EXECUTE_CODE_NAME);
    assert!(prepared.deferred().is_empty());

    let description = &prepared.direct()[0].description;
    assert!(
        description.contains(
            "async def echo_tool(value: str, tag: str | None = None, mode: Literal[\"short\", \"full\"] | None = None, items: list[int] | None = None) -> str:"
        ),
        "expected sanitized typed Python stub, got:\n{description}"
    );
    assert!(description.contains("async def tools_search(query: str) -> str:"));
    assert!(description.contains("Built-in Python modules"));
    assert!(description.contains("json"));
    assert!(description.contains("Optional deferred tools exist"));
    assert!(!description.contains("secret_lookup"));
    assert!(!description.contains("hidden_tool"));

    let expected_bytes = crate::serialized_len(&prepared.direct()[0]).expect("len") + 2;
    assert_eq!(
        prepared.serialized_schema_bytes().expect("schema bytes"),
        expected_bytes
    );

    let mut direct_call = ToolCall {
        call_id: "c1".into(),
        name: "echo-tool".into(),
        arguments: serde_json::json!({ "value": "hi" }),
    };
    let error = catalog
        .bind_in_place(&mut direct_call, &prepared)
        .expect_err("direct call must be rejected in code mode");
    assert!(error.to_string().contains(EXECUTE_CODE_NAME));

    let mut script_call = code_call("c2", "1 + 1");
    catalog
        .bind_in_place(&mut script_call, &prepared)
        .expect("execute_code binds cleanly");
}

#[tokio::test]
async fn code_mode_runs_sequential_and_concurrent_asyncio_gather_calls() {
    let barrier = Arc::new(Barrier::new(2));
    let parallel_tool = Arc::new(EchoReadTool::new(
        "echo_parallel",
        Some(Arc::clone(&barrier)),
    ));
    let sequential_tool = Arc::new(EchoReadTool::new("echo_seq", None));
    let catalog = build_code_catalog(vec![
        Arc::clone(&parallel_tool) as Arc<dyn Tool>,
        Arc::clone(&sequential_tool) as Arc<dyn Tool>,
    ]);
    let prepared = catalog
        .prepare((&[]).into(), Cow::Owned(catalog.exposed_names()))
        .expect("prepare");
    let mut call = code_call(
        "c-gather",
        r#"
import asyncio

first = await echo_seq("hello", tag=None)
a, b = await asyncio.gather(
    echo_parallel(value="left", tag="1"),
    echo_parallel("right", "2"),
)
print(first)
{"a": a, "b": b}
"#,
    );
    let binding = catalog
        .bind_in_place(&mut call, &prepared)
        .expect("bind execute_code");
    let results = tokio::time::timeout(
        Duration::from_secs(5),
        run_calls(
            &catalog,
            [binding.bind(call)],
            test_sandbox(),
            &test_permissions("session", &[]),
        ),
    )
    .await
    .expect("asyncio.gather must execute parallel tools concurrently without deadlocking");

    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].output.text());
    let text = results[0].output.text();
    assert!(text.contains("hello:none"), "output:\n{text}");
    assert!(text.contains("\"a\": \"left:1\""), "output:\n{text}");
    assert!(text.contains("\"b\": \"right:2\""), "output:\n{text}");
    assert_eq!(sequential_tool.calls.load(Ordering::SeqCst), 1);
    assert_eq!(parallel_tool.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn code_mode_approval_and_read_only_scanner_handles_comments_strings_fstrings_and_dynamic_builtins()
{
    let catalog = build_code_catalog(vec![
        Arc::new(EchoReadTool::new("read_tool", None)),
        Arc::new(MutatingTool::new("write_tool", ToolExposure::Direct)),
    ]);

    let safe_scripts = [
        "await read_tool(value='ok')",
        "# write_tool(value='in comment')\nawait read_tool(value='write_tool')",
        "msg = \"\"\"write_tool() in triple string\"\"\"\nawait read_tool(value=msg)",
        "msg = f'do not call write_tool; value is {await read_tool(value=\"hi\")}'",
    ];
    for script in safe_scripts {
        let call = code_call("safe", script);
        assert!(
            !catalog.call_requires_approval(&call),
            "should not require approval: {script}"
        );
        assert!(
            catalog.call_is_read_only(&call),
            "should be read-only: {script}"
        );
    }

    let approval_scripts = [
        "await write_tool(value='mut')",
        "x = f'{await write_tool(value=\"inside fstring\")}'",
        "fn = globals()['write_tool']",
        "eval('write_tool(value=\"x\")')",
        "getattr(x, 'y')",
        "ｂａｓｈ = 1",
    ];
    for script in approval_scripts {
        let call = code_call("mut", script);
        assert!(
            catalog.call_requires_approval(&call),
            "must require approval: {script}"
        );
        assert!(
            !catalog.call_is_read_only(&call),
            "must not be read-only: {script}"
        );
    }
}

#[tokio::test]
async fn code_mode_enforces_mutation_permit_and_external_report_isolation_at_runtime() {
    let mutating = Arc::new(MutatingTool::new("write_tool", ToolExposure::Direct));
    let reader = Arc::new(EchoReadTool::new("read_tool", None));
    let catalog = build_code_catalog(vec![
        Arc::clone(&mutating) as Arc<dyn Tool>,
        Arc::clone(&reader) as Arc<dyn Tool>,
    ]);
    let prepared = catalog
        .prepare((&[]).into(), Cow::Owned(catalog.exposed_names()))
        .expect("prepare");

    // 1. Without mutation authority, even a direct call to write_tool is rejected.
    let mut call = code_call("c-denied", "await write_tool(value='blocked')");
    let binding = catalog.bind_in_place(&mut call, &prepared).expect("bind");
    let results = run_calls(
        &catalog,
        [binding.bind(call)],
        test_sandbox(),
        &test_permissions("session", &[]),
    )
    .await;
    assert!(results[0].is_error);
    assert!(
        results[0]
            .output
            .text()
            .contains("not authorized to mutate state")
    );
    assert_eq!(mutating.calls.load(Ordering::SeqCst), 0);

    // 2. With parent call mutation authority, inner mutating call inherits its permit.
    let mut call = code_call("c-allowed", "await write_tool(value='ok')");
    let binding = catalog.bind_in_place(&mut call, &prepared).expect("bind");
    let results = run_calls(
        &catalog,
        [binding.bind(call)],
        test_sandbox(),
        &test_permissions("session", &["c-allowed"]),
    )
    .await;
    assert!(!results[0].is_error, "{}", results[0].output.text());
    assert_eq!(results[0].output.text(), "mutated:ok");
    assert_eq!(mutating.calls.load(Ordering::SeqCst), 1);

    // 3. Under an external report author, read-only calls succeed and non-read-only calls fail.
    let external_author = Arc::new(MessageAuthor::Source {
        message_id: "msg-1".into(),
        source: MessageSource::External {
            source_id: "webhook".into(),
            event_id: "evt-1".into(),
        },
        cause_id: None,
        ancestry: Vec::new(),
        handle: "hook".into(),
        symbol: None,
    });
    let mut read_call = code_call("c-ext-read", "await read_tool(value='ok')");
    let read_binding = catalog
        .bind_in_place(&mut read_call, &prepared)
        .expect("bind");
    let read_results = execute_batch(
        &catalog,
        [read_binding.bind(read_call)],
        test_sandbox(),
        &test_permissions("session", &[]),
        &ToolStep {
            turn_id: &"turn".into(),
            model_step_id: Some(&"step".into()),
            model_route: &"test".into(),
            author: &external_author,
        },
    )
    .await;
    assert!(
        !read_results[0].is_error,
        "{}",
        read_results[0].output.text()
    );

    let mut write_call = code_call("c-ext-write", "await write_tool(value='nope')");
    let write_binding = catalog
        .bind_in_place(&mut write_call, &prepared)
        .expect("bind");
    let write_results = execute_batch(
        &catalog,
        [write_binding.bind(write_call)],
        test_sandbox(),
        &test_permissions("session", &["c-ext-write"]),
        &ToolStep {
            turn_id: &"turn".into(),
            model_step_id: Some(&"step".into()),
            model_route: &"test".into(),
            author: &external_author,
        },
    )
    .await;
    assert!(write_results[0].is_error);
    assert!(
        write_results[0].output.text().contains("PermissionError"),
        "{}",
        write_results[0].output.text()
    );
    assert_eq!(mutating.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn code_mode_blocks_direct_os_calls_and_sleeps_and_enforces_unawaited_error() {
    let catalog = build_code_catalog(vec![Arc::new(EchoReadTool::new("read_tool", None))]);
    let prepared = catalog
        .prepare((&[]).into(), Cow::Owned(catalog.exposed_names()))
        .expect("prepare");

    for (id, script, expected) in [
        ("c-open", "open('/etc/passwd')", "PermissionError"),
        ("c-sleep", "import time\ntime.sleep(1)", "PermissionError"),
        (
            "c-unawaited",
            "read_tool(value='forgot_await')",
            "unawaited tool call(s): read_tool",
        ),
        (
            "c-rec",
            "print('before')\ndef f():\n    return f()\nf()",
            "before",
        ),
    ] {
        let mut call = code_call(id, script);
        let binding = catalog.bind_in_place(&mut call, &prepared).expect("bind");
        let results = run_calls(
            &catalog,
            [binding.bind(call)],
            test_sandbox(),
            &test_permissions("session", &[]),
        )
        .await;
        assert!(results[0].is_error, "expected error for {id}");
        assert!(
            results[0].output.text().contains(expected),
            "case {id} output: {}",
            results[0].output.text()
        );
    }
}

#[tokio::test]
async fn code_mode_supports_mid_script_tools_search_materialization_and_forwards_effects() {
    let catalog = build_code_catalog(vec![
        Arc::new(EchoReadTool::new("read_tool", None)),
        Arc::new(DeferredReadTool::new(
            "vault_secret",
            "Retrieve a secret key from the vault",
        )),
    ]);
    let prepared = catalog
        .prepare((&[]).into(), Cow::Owned(catalog.exposed_names()))
        .expect("prepare");
    let mut call = code_call(
        "c-search",
        r#"
import json
found = json.loads(await tools_search(query="vault secret"))
assert "vault_secret" in found["loaded_tools"]
assert "async def vault_secret" in found["signatures"]
await vault_secret(key="alpha")
"#,
    );
    let binding = catalog.bind_in_place(&mut call, &prepared).expect("bind");
    let results = run_calls(
        &catalog,
        [binding.bind(call)],
        test_sandbox(),
        &test_permissions("session", &[]),
    )
    .await;
    assert!(!results[0].is_error, "{}", results[0].output.text());
    assert_eq!(results[0].output.text(), "secret:alpha");
    assert_eq!(results[0].additional_input.len(), 1);
    assert!(results[0].events.iter().any(|event| {
        matches!(
            event,
            EventMsg::ToolLoad(load) if load.tools == ["vault_secret"]
        )
    }));
}

#[tokio::test]
async fn code_mode_forwards_paid_tool_usage_and_binary_content_parts() {
    let tool_a = Arc::new(PaidAndBinaryTool {
        definition: named_tool_definition("paid_a"),
        route: "route-a",
        tokens: 11,
        emit_file: true,
    });
    let tool_b = Arc::new(PaidAndBinaryTool {
        definition: named_tool_definition("paid_b"),
        route: "route-b",
        tokens: 23,
        emit_file: false,
    });
    let catalog = build_code_catalog(vec![tool_a, tool_b]);
    let prepared = catalog
        .prepare((&[]).into(), Cow::Owned(catalog.exposed_names()))
        .expect("prepare");
    let mut call = code_call("c-paid", "a = await paid_a()\nb = await paid_b()\n[a, b]");
    let binding = catalog.bind_in_place(&mut call, &prepared).expect("bind");
    let results = run_calls(
        &catalog,
        [binding.bind(call)],
        test_sandbox(),
        &test_permissions("session", &[]),
    )
    .await;
    assert!(!results[0].is_error, "{}", results[0].output.text());
    assert_eq!(results[0].usage.len(), 2);
    assert_eq!(&*results[0].usage[0].route, "route-a");
    assert_eq!(results[0].usage[0].usage.total_tokens, 11);
    assert_eq!(&*results[0].usage[1].route, "route-b");
    assert_eq!(results[0].usage[1].usage.total_tokens, 23);
    assert!(results[0].output.files().any(|file| &*file.id == "file-1"));
}

#[test]
fn code_mode_renders_approval_preview_and_transcript_blocks() {
    let middleware = Tools::new(vec![]).tool_mode(ToolMode::Code);
    let section = middleware.section();
    assert!(format!("{section:?}").contains("Code Mode"));

    let event = EventMsg::ToolCallBegin(ToolCallBeginEvent {
        output_index: None,
        model_step_id: None,
        turn_id: "turn-1".into(),
        call_id: "call-1".into(),
        name: EXECUTE_CODE_NAME.into(),
        arguments: serde_json::json!({ "code": "await read_file(path='src/lib.rs')" }),
    });
    let block = middleware
        .render(&event, "session-1")
        .expect("render execute_code block");
    assert_eq!(block.title, "Python");
    assert_eq!(block.format, FrontendBlockFormat::PlainText);
    assert_eq!(block.text, "await read_file(path='src/lib.rs')");
}

#[tokio::test]
async fn generic_tool_approval_for_and_read_only_for_work_outside_code_mode() {
    let mut catalog = Catalog::default();
    catalog
        .register(Arc::new(DynamicPolicyTool {
            definition: Arc::new(ToolDefinition {
                name: "dynamic_tool".into(),
                description: "Reads or writes based on mode".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "required": ["mode"],
                    "additionalProperties": false,
                    "properties": {
                        "mode": { "type": "string", "enum": ["read", "write"] }
                    }
                }),
            }),
        }))
        .expect("register dynamic tool");
    catalog.register_search().expect("search");
    catalog.finalize().expect("finalize");

    let read_call = ToolCall {
        call_id: "dyn-read".into(),
        name: "dynamic_tool".into(),
        arguments: serde_json::json!({ "mode": "read" }),
    };
    let write_call = ToolCall {
        call_id: "dyn-write".into(),
        name: "dynamic_tool".into(),
        arguments: serde_json::json!({ "mode": "write" }),
    };

    assert!(catalog.requires_approval("dynamic_tool"));
    assert!(!catalog.call_requires_approval(&read_call));
    assert!(catalog.call_requires_approval(&write_call));
    assert!(catalog.call_is_read_only(&read_call));
    assert!(!catalog.call_is_read_only(&write_call));

    let bound = [read_call, write_call]
        .into_iter()
        .map(|call| {
            catalog
                .bind_call(call, &BTreeSet::new(), &BTreeSet::new())
                .expect("bind")
        })
        .collect::<Vec<_>>();
    let results = run_calls(
        &catalog,
        bound,
        test_sandbox(),
        &test_permissions("session", &[]),
    )
    .await;
    assert!(!results[0].is_error, "{}", results[0].output.text());
    assert_eq!(results[0].output.text(), "mode:read");
    assert!(results[1].is_error);
    assert!(
        results[1]
            .output
            .text()
            .contains("not authorized to mutate state")
    );
}

#[tokio::test]
async fn code_mode_reports_actionable_import_name_and_os_errors_without_fake_coroutines() {
    let catalog = build_code_catalog(vec![
        Arc::new(EchoReadTool::new("read_tool", None)),
        Arc::new(DeferredReadTool::new("secret_lookup", "Find secret values")),
    ]);
    let prepared = catalog
        .prepare((&[]).into(), Cow::Owned(catalog.exposed_names()))
        .expect("prepare");

    for (id, script, expected_snippets, forbidden_snippets) in [
        (
            "c-import-missing",
            "import os, sys, platform, datetime",
            vec![
                "ModuleNotFoundError",
                "No module named 'platform'",
                "available built-in modules:",
                "datetime",
            ],
            vec!["PermissionError"],
        ),
        (
            "c-import-execute-code",
            "from execute_code import read_tool",
            vec![
                "ModuleNotFoundError",
                "No module named 'execute_code'",
                "pre-bound global async functions",
            ],
            vec!["PermissionError"],
        ),
        (
            "c-import-tool-module",
            "import read_tool",
            vec![
                "ModuleNotFoundError",
                "No module named 'read_tool'",
                "pre-bound global async functions",
            ],
            vec!["PermissionError"],
        ),
        (
            "c-missing-builtin-sync",
            "sieve = bytearray([1]) * 10",
            vec![
                "NameError",
                "name 'bytearray' is not defined in execute_code",
                "Available async tools: read_tool, tools_search",
            ],
            vec!["coroutine", "secret_lookup"],
        ),
        (
            "c-external-tool-awaited",
            "await web_search(query='code mode')",
            vec![
                "NameError",
                "name 'web_search' is not defined in execute_code",
                "Available async tools: read_tool, tools_search",
                "must be called directly",
            ],
            vec!["secret_lookup"],
        ),
        (
            "c-blocked-fs-names-op",
            "open('/etc/passwd')",
            vec!["PermissionError", "direct OS operation 'open' is disabled"],
            vec![],
        ),
        (
            "c-blocked-env-names-op",
            "import os\nos.getenv('HOME')",
            vec![
                "PermissionError",
                "direct OS operation 'os.getenv' is disabled",
            ],
            vec![],
        ),
    ] {
        let mut call = code_call(id, script);
        let binding = catalog.bind_in_place(&mut call, &prepared).expect("bind");
        let results = run_calls(
            &catalog,
            [binding.bind(call)],
            test_sandbox(),
            &test_permissions("session", &[]),
        )
        .await;
        let text = results[0].output.text();
        assert!(results[0].is_error, "expected error for {id}: {text}");
        for expected in expected_snippets {
            assert!(
                text.contains(expected),
                "case {id} missing {expected:?} in:\n{text}"
            );
        }
        for forbidden in forbidden_snippets {
            assert!(
                !text.contains(forbidden),
                "case {id} unexpectedly contained {forbidden:?} in:\n{text}"
            );
        }
    }

    // Verify unknown callables raise catchable NameError (not fake coroutines) and pure stdlib
    // clock/random/process_time work without tripping OS errors.
    let mut ok_call = code_call(
        "c-catch-and-stdlib",
        r#"
import datetime, random, time
try:
    bytearray([1])
    caught = False
except NameError:
    caught = True
now = datetime.datetime.now()
sample = random.randint(1, 10)
elapsed = time.process_time()
f"{caught}:{now.year >= 2020}:{1 <= sample <= 10}:{elapsed >= 0.0}"
"#,
    );
    let binding = catalog
        .bind_in_place(&mut ok_call, &prepared)
        .expect("bind");
    let results = run_calls(
        &catalog,
        [binding.bind(ok_call)],
        test_sandbox(),
        &test_permissions("session", &[]),
    )
    .await;
    assert!(!results[0].is_error, "{}", results[0].output.text());
    assert_eq!(results[0].output.text(), "True:True:True:True");
}
