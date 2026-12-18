//! Sandboxed in-process Python execution for Code Mode.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::fmt::{self, Write as _};
use std::ops::ControlFlow;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use monty::{MontyRun, RunProgress};
use monty_types::{
    CallArgs, CompileOptions, ExcType, ExtFunctionResult, IMPORT_STUBS_CALL, MontyException,
    MontyObject, NameLookupResult, ObjectRef, OsFunctionCall, OsPolicy, PrintWriter, ProcessTime,
    ResourceLimits, ResourceTracker, SleepMode,
};
use serde::Deserialize;
use serde_json::{Map, Number, Value};

use super::{
    ApprovalRequirement, Catalog, ReportedToolUsage, ToolResult, ToolStep, validate_tool_text,
};
use crate::backend::model::{MAX_TOOL_CALLS, TOOLS_SEARCH_NAME, ToolDefinition};
use crate::backend::sandbox::{Sandbox, SandboxPermissions};
use crate::protocol::{
    ContentPart, EventMsg, FrontendBlock, FrontendBlockFormat, ToolCall, ToolContent,
};
use crate::{Error, Result};

/// Stable semantic name of the Code Mode execution tool.
pub const EXECUTE_CODE_NAME: &str = "execute_code";

const MAX_JSON_DEPTH: usize = 64;
const MAX_FSTRING_DEPTH: usize = 16;
const MIN_PRINT_COLLECT_BYTES: usize = 64 * 1024;

const DYNAMIC_BUILTINS: &[&str] = &[
    "__import__",
    "builtins",
    "compile",
    "eval",
    "exec",
    "getattr",
    "globals",
    "locals",
    "vars",
];

const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    execute_code: super::ToolSpec,
    max_code_bytes: usize,
    max_feed_duration_ms: u64,
    max_turn_duration_ms: u64,
    max_recursion_depth: usize,
    max_suspensions: usize,
    prompt_code_mode: String,
    stubs_header: String,
    stubs_footer: String,
    modules_prefix: String,
    deferred_hint: String,
}

crate::embedded_config! { static DEFINITION: Definition = include_str!("code_mode.toml") => fill_limits; }

fn fill_limits(definition: &mut Definition) {
    super::fill_max_bytes(
        &mut definition.execute_code.tool,
        "/properties/code/description",
        definition.max_code_bytes,
    );
    super::limit_schema(
        &mut definition.execute_code.tool,
        [(
            "/properties/code",
            "maxLength",
            definition.max_code_bytes.into(),
        )],
    );
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecuteCodeArgs {
    code: String,
}

/// Step-local availability captured when binding an `execute_code` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CodeModeScope {
    pub(super) available: BTreeSet<String>,
    pub(super) searchable: BTreeSet<String>,
    pub(super) materialized: BTreeSet<String>,
}

/// Completed result and forwarded side effects from one `execute_code` invocation.
pub(super) struct CodeModeOutput {
    pub(super) content: ToolContent,
    pub(super) is_error: bool,
    pub(super) additional_input: Vec<Value>,
    pub(super) events: Vec<EventMsg>,
    pub(super) usage: Vec<ReportedToolUsage>,
}

/// Returns the static `execute_code` schema definition before per-step stub projection.
pub(super) fn definition() -> Arc<ToolDefinition> {
    Arc::clone(&DEFINITION.execute_code.tool)
}

/// Returns Code Mode system-prompt guidance.
pub(super) fn prompt_section() -> &'static str {
    &DEFINITION.prompt_code_mode
}

/// Renders lifecycle and approval-preview blocks for `execute_code`.
pub(super) fn render_event(event: &EventMsg) -> Option<FrontendBlock> {
    let mut block = DEFINITION.execute_code.render(event)?;
    if matches!(event, EventMsg::ToolCallBegin(_)) {
        block.format = FrontendBlockFormat::PlainText;
    }
    Some(block)
}

/// Builds the step-projected `execute_code` tool definition with typed Python stubs
/// for all currently callable tools.
pub(super) fn project_definition<'a>(
    callable: impl IntoIterator<Item = &'a ToolDefinition>,
    has_deferred: bool,
) -> Arc<ToolDefinition> {
    let tools: Vec<&ToolDefinition> = callable.into_iter().collect();
    let modules = builtin_modules_list();
    let mut description = String::with_capacity(
        DEFINITION.execute_code.tool.description.len()
            + DEFINITION.stubs_header.len()
            + DEFINITION.stubs_footer.len()
            + DEFINITION.modules_prefix.len()
            + modules.len()
            + tools.len().saturating_mul(160),
    );
    description.push_str(&DEFINITION.execute_code.tool.description);
    if !tools.is_empty() {
        description.push_str(&DEFINITION.stubs_header);
        let py_names = assign_python_names(tools.iter().map(|tool| tool.name.as_str()));
        for tool in &tools {
            let py_name = py_names
                .get(tool.name.as_str())
                .map_or(tool.name.as_str(), String::as_str);
            if write_python_stub(&mut description, py_name, tool).is_err() {
                break;
            }
        }
        description.push_str(&DEFINITION.stubs_footer);
    }
    description.push_str(&DEFINITION.modules_prefix);
    description.push_str(modules);
    if has_deferred {
        description.push_str(&DEFINITION.deferred_hint);
    }
    Arc::new(ToolDefinition {
        name: EXECUTE_CODE_NAME.into(),
        description,
        parameters: execute_code_parameters(),
    })
}

fn builtin_modules_list() -> &'static str {
    static MODULES: OnceLock<String> = OnceLock::new();
    MODULES.get_or_init(|| {
        let mut names = monty::builtin_module_names();
        names.sort_unstable();
        names.dedup();
        names.join(", ")
    })
}

fn execute_code_parameters() -> Value {
    let code_description = DEFINITION
        .execute_code
        .tool
        .parameters
        .pointer("/properties/code/description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    serde_json::json!({
        "type": "object",
        "required": ["code"],
        "additionalProperties": false,
        "properties": {
            "code": {
                "type": "string",
                "minLength": 1,
                "maxLength": DEFINITION.max_code_bytes,
                "description": code_description,
            }
        }
    })
}

/// Returns whether an `execute_code` call may invoke a tool that requires approval.
pub(super) fn requires_approval(catalog: &Catalog, arguments: &Value) -> bool {
    let Some(code) = arguments.get("code").and_then(Value::as_str) else {
        return true;
    };
    let aliases = non_identifier_aliases(catalog);
    scan_identifiers(code, |ident| {
        if !ident.is_ascii() || is_dynamic_builtin(ident) {
            return ControlFlow::Break(());
        }
        let target = aliases
            .as_ref()
            .and_then(|map| map.get(ident).map(String::as_str))
            .unwrap_or(ident);
        if catalog
            .get(target)
            .is_some_and(|tool| tool.approval == ApprovalRequirement::Always)
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    })
    .is_break()
}

/// Returns whether an `execute_code` call can only invoke read-only tools.
pub(super) fn is_read_only(catalog: &Catalog, arguments: &Value) -> bool {
    let Some(code) = arguments.get("code").and_then(Value::as_str) else {
        return false;
    };
    let aliases = non_identifier_aliases(catalog);
    scan_identifiers(code, |ident| {
        if !ident.is_ascii() || is_dynamic_builtin(ident) {
            return ControlFlow::Break(());
        }
        let target = aliases
            .as_ref()
            .and_then(|map| map.get(ident).map(String::as_str))
            .unwrap_or(ident);
        if catalog.get(target).is_some_and(|tool| !tool.read_only) {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    })
    .is_continue()
}

fn non_identifier_aliases(catalog: &Catalog) -> Option<HashMap<String, String>> {
    if catalog
        .tool_names()
        .all(|name| name == EXECUTE_CODE_NAME || is_valid_python_identifier(name))
    {
        return None;
    }
    let assigned = assign_python_names(
        catalog
            .tool_names()
            .filter(|&name| name != EXECUTE_CODE_NAME),
    );
    let mut aliases = HashMap::new();
    for (catalog_name, py_name) in assigned {
        if py_name != catalog_name {
            aliases.insert(py_name, catalog_name.to_owned());
        }
    }
    Some(aliases)
}

/// Assigns unique Python identifiers to tool names, preserving valid Python identifiers
/// verbatim before sanitizing non-identifier names.
fn assign_python_names<'a>(names: impl IntoIterator<Item = &'a str>) -> HashMap<&'a str, String> {
    let names: Vec<&'a str> = names.into_iter().collect();
    let mut used = BTreeSet::new();
    let mut assigned = HashMap::with_capacity(names.len());
    for &name in &names {
        if is_valid_python_identifier(name) && used.insert(name.to_owned()) {
            assigned.insert(name, name.to_owned());
        }
    }
    for name in names {
        if assigned.contains_key(name) {
            continue;
        }
        let py_name = python_identifier(name, &mut used).into_owned();
        assigned.insert(name, py_name);
    }
    assigned
}

fn is_dynamic_builtin(ident: &str) -> bool {
    DYNAMIC_BUILTINS.contains(&ident)
}

fn is_valid_python_identifier(name: &str) -> bool {
    monty_types::is_identifier(name) && !PYTHON_KEYWORDS.contains(&name)
}

fn python_identifier<'a>(name: &'a str, used: &mut BTreeSet<String>) -> Cow<'a, str> {
    if is_valid_python_identifier(name) && !used.contains(name) {
        used.insert(name.to_owned());
        return Cow::Borrowed(name);
    }
    let mut base = String::with_capacity(name.len() + 2);
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            base.push(ch);
        } else {
            base.push('_');
        }
    }
    if base.is_empty()
        || base.bytes().next().is_some_and(|b| b.is_ascii_digit())
        || PYTHON_KEYWORDS.contains(&base.as_str())
    {
        base.insert(0, '_');
    }
    if !used.contains(&base) {
        used.insert(base.as_str().to_owned());
        return Cow::Owned(base);
    }
    let mut suffix = 2_usize;
    loop {
        let candidate = format!("{base}_{suffix}");
        if !used.contains(&candidate) {
            used.insert(candidate.as_str().to_owned());
            return Cow::Owned(candidate);
        }
        suffix = suffix.saturating_add(1);
    }
}

fn write_python_stub(out: &mut String, py_name: &str, definition: &ToolDefinition) -> fmt::Result {
    write!(out, "async def {py_name}(")?;
    let params = parameter_order(&definition.parameters);
    for (index, param) in params.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(param.name);
        out.push_str(": ");
        write_schema_type(out, param.schema)?;
        if !param.required {
            out.push_str(" | None = None");
        }
    }
    out.push_str(") -> str:\n    \"\"\"");
    write_single_line_doc(out, &definition.description);
    out.push_str("\"\"\"\n");
    Ok(())
}

fn write_single_line_doc(out: &mut String, text: &str) {
    let mut prev_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else if ch == '"' {
            out.push('\'');
            prev_space = false;
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
}

fn write_schema_type(out: &mut String, schema: &Value) -> fmt::Result {
    if let Some(variants) = schema.get("enum").and_then(Value::as_array)
        && !variants.is_empty()
        && variants.iter().all(Value::is_string)
    {
        out.push_str("Literal[");
        for (index, variant) in variants.iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            if let Some(text) = variant.as_str() {
                write!(out, "{text:?}")?;
            }
        }
        out.push(']');
        return Ok(());
    }
    if let Some(union) = schema
        .get("anyOf")
        .or_else(|| schema.get("oneOf"))
        .and_then(Value::as_array)
        && !union.is_empty()
    {
        for (index, branch) in union.iter().enumerate() {
            if index > 0 {
                out.push_str(" | ");
            }
            write_schema_type(out, branch)?;
        }
        return Ok(());
    }
    match schema.get("type") {
        Some(Value::String(kind)) => write_json_type_name(out, kind, schema),
        Some(Value::Array(kinds)) if !kinds.is_empty() => {
            for (index, kind) in kinds.iter().enumerate() {
                if index > 0 {
                    out.push_str(" | ");
                }
                if let Some(name) = kind.as_str() {
                    write_json_type_name(out, name, schema)?;
                } else {
                    out.push_str("Any");
                }
            }
            Ok(())
        }
        _ => {
            out.push_str("Any");
            Ok(())
        }
    }
}

fn write_json_type_name(out: &mut String, kind: &str, schema: &Value) -> fmt::Result {
    match kind {
        "string" => out.push_str("str"),
        "integer" => out.push_str("int"),
        "number" => out.push_str("float"),
        "boolean" => out.push_str("bool"),
        "null" => out.push_str("None"),
        "array" => {
            out.push_str("list[");
            if let Some(items) = schema.get("items") {
                write_schema_type(out, items)?;
            } else {
                out.push_str("Any");
            }
            out.push(']');
        }
        "object" => out.push_str("dict[str, Any]"),
        _ => out.push_str("Any"),
    }
    Ok(())
}

struct ParameterSpec<'a> {
    name: &'a str,
    schema: &'a Value,
    required: bool,
}

fn parameter_order(parameters: &Value) -> Vec<ParameterSpec<'_>> {
    let Some(properties) = parameters.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: BTreeSet<&str> = parameters
        .get("required")
        .and_then(Value::as_array)
        .map_or_default(|items| items.iter().filter_map(Value::as_str).collect());
    let mut ordered = Vec::with_capacity(properties.len());
    for (name, schema) in properties {
        if required.contains(name.as_str()) {
            ordered.push(ParameterSpec {
                name: name.as_str(),
                schema,
                required: true,
            });
        }
    }
    for (name, schema) in properties {
        if !required.contains(name.as_str()) {
            ordered.push(ParameterSpec {
                name: name.as_str(),
                schema,
                required: false,
            });
        }
    }
    ordered
}

fn schema_allows_null(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(kind)) if kind == "null" => return true,
        Some(Value::Array(kinds)) if kinds.iter().any(|kind| kind.as_str() == Some("null")) => {
            return true;
        }
        _ => {}
    }
    schema
        .get("anyOf")
        .or_else(|| schema.get("oneOf"))
        .and_then(Value::as_array)
        .is_some_and(|branches| branches.iter().any(schema_allows_null))
}

struct ToolNamespace {
    py_to_catalog: HashMap<String, Arc<str>>,
    catalog_to_py: HashMap<String, String>,
}

impl ToolNamespace {
    fn from_scope(catalog: &Catalog, scope: &CodeModeScope) -> Self {
        let mut names = BTreeSet::new();
        for name in &scope.available {
            if name != EXECUTE_CODE_NAME {
                names.insert(name.as_str());
            }
        }
        for name in &scope.searchable {
            if name != EXECUTE_CODE_NAME {
                names.insert(name.as_str());
            }
        }
        let assigned = assign_python_names(names.iter().copied());
        let mut py_to_catalog = HashMap::with_capacity(names.len());
        let mut catalog_to_py = HashMap::with_capacity(names.len());
        for (name, py_name) in assigned {
            let Some(tool) = catalog.get(name) else {
                continue;
            };
            catalog_to_py.insert(name.to_owned(), py_name.as_str().to_owned());
            py_to_catalog.insert(py_name, Arc::from(tool.definition.name.as_str()));
        }
        Self {
            py_to_catalog,
            catalog_to_py,
        }
    }

    fn py_names(&self) -> BTreeSet<String> {
        self.py_to_catalog
            .keys()
            .map(|name| name.as_str().to_owned())
            .collect()
    }

    fn resolve(&self, py_name: &str) -> Option<&Arc<str>> {
        self.py_to_catalog.get(py_name)
    }

    fn py_name<'a>(&'a self, catalog_name: &'a str) -> &'a str {
        self.catalog_to_py
            .get(catalog_name)
            .map_or(catalog_name, String::as_str)
    }
}

struct VmCall {
    monty_call_id: u32,
    name: String,
    args: CallArgs,
}

enum VmRequest {
    Single(VmCall),
    Batch(Vec<VmCall>),
}

enum VmReply {
    Single(std::result::Result<MontyObject, MontyException>),
    Batch(Vec<(u32, ExtFunctionResult)>),
}

struct VmOutcome {
    stdout: String,
    final_value: MontyObject,
    unawaited: Vec<String>,
}

struct VmScope {
    known_py_names: BTreeSet<String>,
    available_py_names: BTreeSet<String>,
    has_deferred: bool,
}

struct VmFailure {
    stdout: String,
    error: String,
}

/// Runs one `execute_code` invocation inside a bounded Monty sandbox and routes every tool
/// call through Mobius's catalog, approval/permission checks, and `execute_batch`.
pub(super) async fn execute(
    catalog: &Catalog,
    parent_call_id: &str,
    arguments: Value,
    mut scope: CodeModeScope,
    sandbox: &Arc<Sandbox>,
    permissions: &SandboxPermissions,
    step: &ToolStep<'_>,
) -> Result<CodeModeOutput> {
    let args: ExecuteCodeArgs = serde_json::from_value(arguments)?;
    validate_tool_text("code", &args.code, DEFINITION.max_code_bytes)?;
    let namespace = ToolNamespace::from_scope(catalog, &scope);
    let vm_scope = VmScope {
        known_py_names: namespace.py_names(),
        available_py_names: scope
            .available
            .iter()
            .filter(|name| {
                let name = name.as_str();
                name != EXECUTE_CODE_NAME
                    && (!scope.searchable.contains(name) || scope.materialized.contains(name))
            })
            .map(|name| namespace.py_name(name).to_owned())
            .collect(),
        has_deferred: !scope.searchable.is_empty(),
    };
    let output_limit = sandbox.output_limit();
    let print_cap = output_limit.saturating_mul(4).clamp(
        MIN_PRINT_COLLECT_BYTES,
        monty_types::DEFAULT_MAX_PRINT_COLLECT_BYTES,
    );

    let (req_tx, mut req_rx) = tokio::sync::mpsc::channel::<VmRequest>(1);
    let (rep_tx, rep_rx) = tokio::sync::mpsc::channel::<VmReply>(1);

    let vm_task = tokio::task::spawn_blocking(move || {
        run_monty_vm(args.code, &vm_scope, print_cap, &req_tx, rep_rx)
    });

    let mut driver = HostDriver {
        catalog,
        parent_call_id,
        namespace: &namespace,
        scope: &mut scope,
        sandbox,
        permissions,
        step,
        next_seq: 0,
        extra_parts: Vec::new(),
        additional_input: Vec::new(),
        events: Vec::new(),
        usage: Vec::new(),
    };

    while let Some(request) = req_rx.recv().await {
        let reply = match request {
            VmRequest::Single(call) => VmReply::Single(driver.dispatch_single(call).await),
            VmRequest::Batch(calls) => VmReply::Batch(driver.dispatch_batch(calls).await),
        };
        if rep_tx.send(reply).await.is_err() {
            break;
        }
    }
    drop(rep_tx);

    let vm_result = vm_task
        .await
        .map_err(|error| Error::Tool(format!("python sandbox task failed: {error}")))?;
    let (text, is_error) = match vm_result {
        Ok(outcome) => format_vm_outcome(outcome),
        Err(failure) => (format_vm_failure(failure), true),
    };

    let mut parts = Vec::with_capacity(1 + driver.extra_parts.len());
    parts.push(ContentPart::Text { text });
    parts.extend(driver.extra_parts);
    Ok(CodeModeOutput {
        content: ToolContent(parts),
        is_error,
        additional_input: driver.additional_input,
        events: driver.events,
        usage: driver.usage,
    })
}

struct HostDriver<'a> {
    catalog: &'a Catalog,
    parent_call_id: &'a str,
    namespace: &'a ToolNamespace,
    scope: &'a mut CodeModeScope,
    sandbox: &'a Arc<Sandbox>,
    permissions: &'a SandboxPermissions,
    step: &'a ToolStep<'a>,
    next_seq: usize,
    extra_parts: Vec<ContentPart>,
    additional_input: Vec<Value>,
    events: Vec<EventMsg>,
    usage: Vec<ReportedToolUsage>,
}

impl HostDriver<'_> {
    async fn dispatch_single(
        &mut self,
        call: VmCall,
    ) -> std::result::Result<MontyObject, MontyException> {
        let mut results = self.dispatch_batch(vec![call]).await;
        match results.pop() {
            Some((_, ExtFunctionResult::Return(value))) => Ok(value),
            Some((_, ExtFunctionResult::Error(error))) => Err(error),
            _ => Err(MontyException::runtime_error(
                "tool call returned no result",
            )),
        }
    }

    async fn dispatch_batch(&mut self, calls: Vec<VmCall>) -> Vec<(u32, ExtFunctionResult)> {
        let mut settled = Vec::with_capacity(calls.len());
        let mut bound_ids = Vec::with_capacity(calls.len());
        let mut bound_calls = Vec::with_capacity(calls.len());

        for call in calls {
            let monty_call_id = call.monty_call_id;
            match self.bind_vm_call(&call) {
                Ok(bound) => {
                    bound_ids.push(monty_call_id);
                    bound_calls.push(bound);
                }
                Err(exception) => {
                    settled.push((monty_call_id, ExtFunctionResult::Error(exception)));
                }
            }
        }

        if !bound_calls.is_empty() {
            let inner_permissions = self.permissions.derive_for_subcalls(
                self.parent_call_id,
                bound_calls
                    .iter()
                    .map(|call| Arc::clone(&call.as_call().call_id)),
            );
            let results = super::execute_batch(
                self.catalog,
                bound_calls,
                Arc::clone(self.sandbox),
                &inner_permissions,
                self.step,
            )
            .await;
            for (monty_call_id, result) in bound_ids.into_iter().zip(results) {
                settled.push((monty_call_id, self.absorb_result(result)));
            }
        }

        settled
    }

    fn bind_vm_call(
        &mut self,
        call: &VmCall,
    ) -> std::result::Result<super::BoundToolCall, MontyException> {
        let Some(catalog_name) = self.namespace.resolve(&call.name) else {
            return Err(ExtFunctionResult::not_found_exception(&call.name));
        };
        if catalog_name.as_ref() == EXECUTE_CODE_NAME {
            return Err(MontyException::new(
                ExcType::PermissionError,
                Some("nested execute_code calls are not allowed".into()),
            ));
        }
        let Some(registered) = self.catalog.get(catalog_name) else {
            return Err(ExtFunctionResult::not_found_exception(&call.name));
        };
        let arguments = call_args_to_json(&call.args, &registered.definition)?;
        self.next_seq = self.next_seq.saturating_add(1);
        let inner_call = ToolCall {
            call_id: format!("{}:py:{}", self.parent_call_id, self.next_seq).into(),
            name: Arc::clone(catalog_name),
            arguments,
        };
        if !self.scope.available.contains(catalog_name.as_ref()) {
            return Err(MontyException::runtime_error(format!(
                "tool `{catalog_name}` is unavailable for this model step"
            )));
        }
        if self.step.author.is_external_report() && !self.catalog.call_is_read_only(&inner_call) {
            return Err(MontyException::new(
                ExcType::PermissionError,
                Some(
                    "External reports can inspect and summarize. A user turn is required for this action."
                        .into(),
                ),
            ));
        }
        self.catalog
            .bind_call(inner_call, &self.scope.materialized, &self.scope.searchable)
            .map_err(|error| MontyException::runtime_error(error.to_string()))
    }

    fn absorb_result(&mut self, mut result: ToolResult) -> ExtFunctionResult {
        self.additional_input.append(&mut result.additional_input);
        self.usage.append(&mut result.usage);

        let mut loaded_tools = Vec::new();
        for event in &result.events {
            if let EventMsg::ToolLoad(load) = event {
                for name in &load.tools {
                    self.scope.materialized.insert(name.as_str().to_owned());
                    loaded_tools.push(name.as_str().to_owned());
                }
            }
        }
        self.events.append(&mut result.events);

        let text = result.output.text();
        if result.is_error {
            return ExtFunctionResult::Error(MontyException::runtime_error(text));
        }

        for part in result.output.0 {
            if !matches!(part, ContentPart::Text { .. }) {
                self.extra_parts.push(part);
            }
        }

        if result.name.as_ref() == TOOLS_SEARCH_NAME && !loaded_tools.is_empty() {
            let mut signatures = String::new();
            for name in &loaded_tools {
                if let Some(tool) = self.catalog.get(name) {
                    let py_name = self.namespace.py_name(name);
                    if write_python_stub(&mut signatures, py_name, &tool.definition).is_err() {
                        break;
                    }
                }
            }
            if let Ok(enriched) = serde_json::to_string(&serde_json::json!({
                "loaded_tools": loaded_tools,
                "signatures": signatures,
            })) {
                return ExtFunctionResult::Return(MontyObject::string(enriched));
            }
        }

        ExtFunctionResult::Return(MontyObject::string(text))
    }
}

struct VmLoop<'a> {
    vm_scope: &'a VmScope,
    print_cap: usize,
    req_tx: &'a tokio::sync::mpsc::Sender<VmRequest>,
    rep_rx: tokio::sync::mpsc::Receiver<VmReply>,
    stdout: String,
    pending_calls: Vec<VmCall>,
    tool_calls: usize,
    suspensions: usize,
}

fn run_monty_vm(
    code: String,
    vm_scope: &VmScope,
    print_cap: usize,
    req_tx: &tokio::sync::mpsc::Sender<VmRequest>,
    rep_rx: tokio::sync::mpsc::Receiver<VmReply>,
) -> std::result::Result<VmOutcome, VmFailure> {
    let vm = VmLoop {
        vm_scope,
        print_cap,
        req_tx,
        rep_rx,
        stdout: String::new(),
        pending_calls: Vec::new(),
        tool_calls: 0,
        suspensions: 0,
    };
    vm.run(code)
}

impl VmLoop<'_> {
    fn run(mut self, code: String) -> std::result::Result<VmOutcome, VmFailure> {
        let runner = MontyRun::new(code, "code_mode.py", Vec::new(), CompileOptions::default())
            .map_err(|error| VmFailure {
                stdout: String::new(),
                error: error.to_string(),
            })?
            .with_os_policy(OsPolicy {
                sleep: SleepMode::CallHost,
                process_time: ProcessTime::Elapsed,
                ..OsPolicy::default()
            });
        let limits = ResourceLimits::default()
            .max_feed_duration(Duration::from_millis(DEFINITION.max_feed_duration_ms))
            .max_turn_duration(Duration::from_millis(DEFINITION.max_turn_duration_ms))
            .max_recursion_depth(DEFINITION.max_recursion_depth)
            .max_suspensions(DEFINITION.max_suspensions);
        let started = runner.start(
            Vec::new(),
            ResourceTracker::new(limits),
            PrintWriter::CollectString(&mut self.stdout, Some(self.print_cap)),
        );
        let mut progress = self.resume_or_fail(started)?;

        loop {
            match progress {
                RunProgress::Complete(final_value) => {
                    let unawaited = self
                        .pending_calls
                        .into_iter()
                        .map(|call| call.name)
                        .collect();
                    return Ok(VmOutcome {
                        stdout: self.stdout,
                        final_value,
                        unawaited,
                    });
                }
                RunProgress::NameLookup(lookup) => {
                    self.bump_suspensions()?;
                    let answer = if lookup.object_id().is_none()
                        && self.vm_scope.known_py_names.contains(&lookup.name)
                    {
                        NameLookupResult::Value(MontyObject::function(lookup.name.as_str(), None))
                    } else {
                        NameLookupResult::Undefined
                    };
                    let next = lookup.resume(
                        answer,
                        PrintWriter::CollectString(&mut self.stdout, Some(self.print_cap)),
                    );
                    progress = self.resume_or_fail(next)?;
                }
                RunProgress::OsCall(os_call) => {
                    self.bump_suspensions()?;
                    progress = self.handle_os_call(os_call)?;
                }
                RunProgress::FunctionCall(call) => {
                    self.bump_suspensions()?;
                    progress = self.handle_function_call(call)?;
                }
                RunProgress::ResolveFutures(waiting) => {
                    self.bump_suspensions()?;
                    progress = self.handle_resolve_futures(waiting)?;
                }
            }
        }
    }

    fn handle_os_call(
        &mut self,
        os_call: monty::OsCall,
    ) -> std::result::Result<RunProgress, VmFailure> {
        let response = match &os_call.function_call {
            OsFunctionCall::Import(import_args) => {
                let module = import_args.module.as_str();
                let message = if module == EXECUTE_CODE_NAME
                    || self.vm_scope.known_py_names.contains(module)
                {
                    format!(
                        "No module named '{module}'; workspace tools are already pre-bound global async functions—call them directly with `await` without importing"
                    )
                } else {
                    format!(
                        "No module named '{module}'; available built-in modules: {}",
                        builtin_modules_list()
                    )
                };
                ExtFunctionResult::Error(MontyException::new(
                    ExcType::ModuleNotFoundError,
                    Some(message),
                ))
            }
            OsFunctionCall::GetTypeHints(_) => ExtFunctionResult::Return(MontyObject::dict([])),
            OsFunctionCall::ImportStubs(_) => {
                ExtFunctionResult::NotFound(IMPORT_STUBS_CALL.to_owned())
            }
            other => ExtFunctionResult::Error(MontyException::new(
                ExcType::PermissionError,
                Some(format!(
                    "direct OS operation '{}' is disabled in code mode; use the provided workspace tools",
                    other.name()
                )),
            )),
        };
        let next = os_call.resume(
            response,
            PrintWriter::CollectString(&mut self.stdout, Some(self.print_cap)),
        );
        self.resume_or_fail(next)
    }

    fn handle_function_call(
        &mut self,
        mut call: monty::FunctionCall,
    ) -> std::result::Result<RunProgress, VmFailure> {
        if call.object_id.is_some() {
            let denied = MontyException::new(
                ExcType::TypeError,
                Some("host object methods are not supported".into()),
            );
            let next = call.resume(
                ExtFunctionResult::Error(denied),
                PrintWriter::CollectString(&mut self.stdout, Some(self.print_cap)),
            );
            return self.resume_or_fail(next);
        }
        if !self.vm_scope.known_py_names.contains(&call.function_name) {
            let error = unknown_callable_error(&call.function_name, self.vm_scope);
            let next = call.resume(
                ExtFunctionResult::Error(error),
                PrintWriter::CollectString(&mut self.stdout, Some(self.print_cap)),
            );
            return self.resume_or_fail(next);
        }
        self.tool_calls = self.tool_calls.saturating_add(1);
        if self.tool_calls > MAX_TOOL_CALLS {
            return Err(VmFailure {
                stdout: std::mem::take(&mut self.stdout),
                error: format!("script exceeded the maximum of {MAX_TOOL_CALLS} tool calls"),
            });
        }
        let vm_call = VmCall {
            monty_call_id: call.call_id,
            name: std::mem::take(&mut call.function_name),
            args: std::mem::take(&mut call.args),
        };
        if call.allow_eager_await {
            let reply = self.exchange_host(VmRequest::Single(vm_call))?;
            let VmReply::Single(result) = reply else {
                return Err(VmFailure {
                    stdout: std::mem::take(&mut self.stdout),
                    error: "unexpected host reply for single tool call".into(),
                });
            };
            let next = call.resume_eager(
                result,
                PrintWriter::CollectString(&mut self.stdout, Some(self.print_cap)),
            );
            return self.resume_or_fail(next);
        }
        self.pending_calls.push(vm_call);
        let next = call.resume_pending(PrintWriter::CollectString(
            &mut self.stdout,
            Some(self.print_cap),
        ));
        self.resume_or_fail(next)
    }

    fn handle_resolve_futures(
        &mut self,
        waiting: monty::ResolveFutures,
    ) -> std::result::Result<RunProgress, VmFailure> {
        let wanted: BTreeSet<u32> = waiting.pending_call_ids().iter().copied().collect();
        let mut batch = Vec::with_capacity(wanted.len());
        let mut remaining = Vec::new();
        for call in std::mem::take(&mut self.pending_calls) {
            if wanted.contains(&call.monty_call_id) {
                batch.push(call);
            } else {
                remaining.push(call);
            }
        }
        self.pending_calls = remaining;
        let reply = self.exchange_host(VmRequest::Batch(batch))?;
        let VmReply::Batch(results) = reply else {
            return Err(VmFailure {
                stdout: std::mem::take(&mut self.stdout),
                error: "unexpected host reply for concurrent tool calls".into(),
            });
        };
        let next = waiting.resume(
            results,
            PrintWriter::CollectString(&mut self.stdout, Some(self.print_cap)),
        );
        self.resume_or_fail(next)
    }

    fn bump_suspensions(&mut self) -> std::result::Result<(), VmFailure> {
        self.suspensions = self.suspensions.saturating_add(1);
        if self.suspensions > DEFINITION.max_suspensions {
            return Err(VmFailure {
                stdout: std::mem::take(&mut self.stdout),
                error: format!(
                    "script exceeded the maximum of {} host suspensions",
                    DEFINITION.max_suspensions
                ),
            });
        }
        Ok(())
    }

    fn exchange_host(&mut self, request: VmRequest) -> std::result::Result<VmReply, VmFailure> {
        self.req_tx
            .blocking_send(request)
            .map_err(|_closed| VmFailure {
                stdout: std::mem::take(&mut self.stdout),
                error: "code mode execution was cancelled".into(),
            })?;
        self.rep_rx.blocking_recv().ok_or_else(|| VmFailure {
            stdout: std::mem::take(&mut self.stdout),
            error: "code mode execution was cancelled".into(),
        })
    }

    fn resume_or_fail(
        &mut self,
        result: std::result::Result<RunProgress, MontyException>,
    ) -> std::result::Result<RunProgress, VmFailure> {
        result.map_err(|error| VmFailure {
            stdout: std::mem::take(&mut self.stdout),
            error: error.to_string(),
        })
    }
}

fn unknown_callable_error(name: &str, vm_scope: &VmScope) -> MontyException {
    let mut message = String::with_capacity(160 + name.len());
    message.push_str("name '");
    message.push_str(name);
    message.push_str("' is not defined in ");
    message.push_str(EXECUTE_CODE_NAME);
    if !vm_scope.available_py_names.is_empty() {
        message.push_str(". Available async tools: ");
        for (index, tool) in vm_scope.available_py_names.iter().enumerate() {
            if index > 0 {
                message.push_str(", ");
            }
            message.push_str(tool);
        }
        if vm_scope.has_deferred {
            message.push_str(" (plus deferred tools via `await ");
            message.push_str(TOOLS_SEARCH_NAME);
            message.push_str("(...)`)");
        }
    }
    message.push_str(". Any other top-level tools exposed outside ");
    message.push_str(EXECUTE_CODE_NAME);
    message.push_str(" must be called directly");
    MontyException::new(ExcType::NameError, Some(message))
}

fn format_vm_outcome(outcome: VmOutcome) -> (String, bool) {
    let mut out = outcome.stdout;
    if !outcome.unawaited.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("error: unawaited tool call(s): ");
        out.push_str(&outcome.unawaited.join(", "));
        out.push_str("; call tools with `await tool(...)` or `await asyncio.gather(...)`");
        return (out, true);
    }
    let value = outcome.final_value.as_ref();
    if value.type_name() != "NoneType" {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if let Some(text) = value.as_str() {
            out.push_str(text);
        } else if let Ok(json) = object_to_json(value, 0)
            && let Ok(serialized) = serde_json::to_string_pretty(&json)
        {
            out.push_str(&serialized);
        } else {
            out.push_str(&value.to_string());
        }
    }
    (out, false)
}

fn format_vm_failure(failure: VmFailure) -> String {
    if failure.stdout.is_empty() {
        return failure.error;
    }
    let mut out = failure.stdout;
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&failure.error);
    out
}

fn call_args_to_json(
    args: &CallArgs,
    definition: &ToolDefinition,
) -> std::result::Result<Value, MontyException> {
    let params = parameter_order(&definition.parameters);
    let properties = definition
        .parameters
        .get("properties")
        .and_then(Value::as_object);
    let positional = args.args();
    if positional.len() > params.len() {
        return Err(MontyException::new(
            ExcType::TypeError,
            Some(format!(
                "{}() takes at most {} positional argument(s) but {} were given",
                definition.name,
                params.len(),
                positional.len()
            )),
        ));
    }

    let mut map = Map::with_capacity(positional.len() + args.kwargs().len());
    for (param, value) in params.iter().zip(positional) {
        let json = object_to_json(value, 0)
            .map_err(|message| MontyException::new(ExcType::TypeError, Some(message)))?;
        if json.is_null() && !param.required && !schema_allows_null(param.schema) {
            continue;
        }
        map.insert(param.name.to_owned(), json);
    }

    for (key, value) in args.kwargs() {
        let Some(name) = key.as_str() else {
            return Err(MontyException::new(
                ExcType::TypeError,
                Some("keyword argument names must be strings".into()),
            ));
        };
        if map.contains_key(name) {
            return Err(MontyException::new(
                ExcType::TypeError,
                Some(format!(
                    "{}() got multiple values for argument '{name}'",
                    definition.name
                )),
            ));
        }
        let json = object_to_json(value, 0)
            .map_err(|message| MontyException::new(ExcType::TypeError, Some(message)))?;
        if json.is_null()
            && let Some(prop_schema) = properties.and_then(|props| props.get(name))
            && !params
                .iter()
                .any(|param| param.name == name && param.required)
            && !schema_allows_null(prop_schema)
        {
            continue;
        }
        map.insert(name.to_owned(), json);
    }

    Ok(Value::Object(map))
}

fn object_to_json(value: ObjectRef<'_>, depth: usize) -> std::result::Result<Value, String> {
    if depth >= MAX_JSON_DEPTH {
        return Err("nested value exceeds maximum JSON depth".into());
    }
    if value.type_name() == "NoneType" {
        return Ok(Value::Null);
    }
    if let Some(boolean) = value.as_bool() {
        return Ok(Value::Bool(boolean));
    }
    if let Some(integer) = value.as_int() {
        return Ok(Value::Number(integer.into()));
    }
    if let Some(float) = value.as_float() {
        return Number::from_f64(float)
            .map(Value::Number)
            .ok_or_else(|| "non-finite float cannot be converted to JSON".into());
    }
    if let Some(text) = value.as_str() {
        return Ok(Value::String(text.to_owned()));
    }
    if let Some(items) = value.items() {
        let mut array = Vec::with_capacity(items.len());
        for item in items {
            array.push(object_to_json(item, depth + 1)?);
        }
        return Ok(Value::Array(array));
    }
    if let Some(pairs) = value.pairs() {
        let mut object = Map::with_capacity(pairs.len());
        for (key, entry) in pairs {
            let Some(key_str) = key.as_str() else {
                return Err(format!(
                    "dict keys must be strings, got `{}`",
                    key.type_name()
                ));
            };
            object.insert(key_str.to_owned(), object_to_json(entry, depth + 1)?);
        }
        return Ok(Value::Object(object));
    }
    Err(format!(
        "unsupported argument type `{}` for tool call",
        value.type_name()
    ))
}

/// Scans Python source in one zero-allocation pass, visiting every identifier outside comments
/// and non-expression string literal segments (including expressions inside f-strings).
fn scan_identifiers(
    source: &str,
    mut visit: impl FnMut(&str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut index = 0_usize;
    scan_range(source, &mut index, source.len(), false, 0, &mut visit)
}

fn scan_range(
    source: &str,
    index: &mut usize,
    end: usize,
    stop_on_close_brace: bool,
    fstring_depth: usize,
    visit: &mut impl FnMut(&str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let bytes = source.as_bytes();
    let mut brace_depth = 0_usize;
    while *index < end {
        let Some(&byte) = bytes.get(*index) else {
            break;
        };
        if byte == b'#' {
            skip_comment(bytes, index, end);
            continue;
        }
        if stop_on_close_brace {
            if byte == b'{' {
                brace_depth = brace_depth.saturating_add(1);
                *index += 1;
                continue;
            }
            if byte == b'}' {
                if brace_depth == 0 {
                    *index += 1;
                    return ControlFlow::Continue(());
                }
                brace_depth -= 1;
                *index += 1;
                continue;
            }
        }
        if let Some(string) = match_string_start(bytes, *index, end) {
            *index = string.body_start;
            scan_string_body(source, index, end, string, fstring_depth, visit)?;
            continue;
        }
        if is_ident_start(byte) {
            let start = *index;
            *index += 1;
            while *index < end && bytes.get(*index).copied().is_some_and(is_ident_continue) {
                *index += 1;
            }
            let Some(ident) = source.get(start..*index) else {
                return ControlFlow::Break(());
            };
            visit(ident)?;
            continue;
        }
        *index += 1;
    }
    if stop_on_close_brace {
        return ControlFlow::Break(());
    }
    ControlFlow::Continue(())
}

#[derive(Clone, Copy)]
struct StringStart {
    quote: u8,
    triple: bool,
    is_fstring: bool,
    body_start: usize,
}

fn match_string_start(bytes: &[u8], index: usize, end: usize) -> Option<StringStart> {
    let b0 = *bytes.get(index)?;
    let (quote_idx, is_fstring) = if matches!(b0, b'\'' | b'"') {
        (index, false)
    } else if is_string_prefix_char(b0) {
        let b1 = *bytes.get(index + 1)?;
        if index + 1 < end && matches!(b1, b'\'' | b'"') {
            (index + 1, matches!(b0, b'f' | b'F'))
        } else if index + 2 < end
            && is_two_char_string_prefix(b0, b1)
            && matches!(bytes.get(index + 2).copied(), Some(b'\'' | b'"'))
        {
            (
                index + 2,
                matches!(b0, b'f' | b'F') || matches!(b1, b'f' | b'F'),
            )
        } else {
            return None;
        }
    } else {
        return None;
    };
    let quote = *bytes.get(quote_idx)?;
    let triple = quote_idx + 2 < end
        && bytes.get(quote_idx + 1) == Some(&quote)
        && bytes.get(quote_idx + 2) == Some(&quote);
    let body_start = quote_idx + if triple { 3 } else { 1 };
    Some(StringStart {
        quote,
        triple,
        is_fstring,
        body_start,
    })
}

fn scan_string_body(
    source: &str,
    index: &mut usize,
    end: usize,
    string: StringStart,
    fstring_depth: usize,
    visit: &mut impl FnMut(&str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let bytes = source.as_bytes();
    while *index < end {
        let Some(&byte) = bytes.get(*index) else {
            break;
        };
        if byte == b'\\' {
            *index = (*index + 2).min(end);
            continue;
        }
        if byte == string.quote {
            if !string.triple {
                *index += 1;
                return ControlFlow::Continue(());
            }
            if *index + 2 < end
                && bytes.get(*index + 1) == Some(&string.quote)
                && bytes.get(*index + 2) == Some(&string.quote)
            {
                *index += 3;
                return ControlFlow::Continue(());
            }
        }
        if !string.triple && byte == b'\n' {
            *index += 1;
            return ControlFlow::Continue(());
        }
        if string.is_fstring && byte == b'{' {
            if bytes.get(*index + 1) == Some(&b'{') {
                *index += 2;
                continue;
            }
            if fstring_depth >= MAX_FSTRING_DEPTH {
                return ControlFlow::Break(());
            }
            *index += 1;
            scan_range(source, index, end, true, fstring_depth + 1, visit)?;
            continue;
        }
        if string.is_fstring && byte == b'}' && bytes.get(*index + 1) == Some(&b'}') {
            *index += 2;
            continue;
        }
        *index += 1;
    }
    ControlFlow::Continue(())
}

fn skip_comment(bytes: &[u8], index: &mut usize, end: usize) {
    while *index < end {
        let byte = bytes.get(*index).copied();
        *index += 1;
        if byte == Some(b'\n') {
            break;
        }
    }
}

const fn is_string_prefix_char(byte: u8) -> bool {
    matches!(byte, b'r' | b'R' | b'b' | b'B' | b'u' | b'U' | b'f' | b'F')
}

const fn is_two_char_string_prefix(first: u8, second: u8) -> bool {
    matches!(
        (first.to_ascii_lowercase(), second.to_ascii_lowercase()),
        (b'r', b'f' | b'b') | (b'f' | b'b', b'r')
    )
}

const fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

const fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}
