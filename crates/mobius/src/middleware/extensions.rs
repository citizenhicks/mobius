//! Standalone skills and activated Agent Plugin packages.
//!
//! Hooks may return a stable `hookSpecificOutput.deliverOnce` key alongside
//! static `additionalContext`. Only that guidance is delivered once per session;
//! hook commands and permission decisions still run every time. Unchanged startup
//! context is skipped; ordinary message and tool context remains repeatable.

use crate::SessionId;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::env;
use std::fs::File;
use std::io::Write as _;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use serde_json::Value;

use super::CompactContext;
use super::MessageSubmitContext;
use super::Middleware;
use super::PermissionRequestContext;
use super::PostToolUseContext;
use super::PreToolUseContext;
use super::PromptSection;
use super::RuntimeContext;
use super::SessionStartContext;
use super::SessionStartSource;
use super::StopContext;
use super::TurnIdentity;
use super::tools::{Catalog, HookTool, Tool};
use crate::BoxFuture;
use crate::Error;
use crate::Result;
use crate::agent::AgentRole;
use crate::backend::model::internal_user_message;
use crate::backend::sandbox::ApprovalPolicy;
use crate::backend::sandbox::CommandAuthorization;
use crate::backend::sandbox::SandboxBackend;
use crate::protocol::EventMsg;
use crate::protocol::FrontendContribution;
use crate::protocol::FrontendEvent;
use crate::protocol::FrontendReference;
use crate::protocol::FrontendSettingValue;
use crate::protocol::FrontendSlot;
use crate::protocol::FrontendTone;
use crate::protocol::FrontendWidget;
use crate::protocol::TRANSIENT_BLOCK_ID_PREFIX;
use crate::protocol::WarningEvent;
use crate::protocol::internal_message_kind;
use crate::truncate_utf8;

mod hooks;
mod package;

mod text {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Definition {
        pub(super) default_enabled: bool,
        pub(super) fallback_skill_description: String,
        pub(super) manifest_description: String,
        pub(super) manifest_label: String,
        pub(super) manifest_symbol: crate::protocol::FrontendSymbol,
        pub(super) prompt_default: String,
        pub(super) workspace_skill_roots: Vec<String>,
        pub(super) notice_omitted: String,
        pub(super) hook_stopped: String,
        pub(super) hook_conflicting_rewrites: String,
        pub(super) stop_hook_repeated: String,
        pub(super) widget_count: String,
        #[serde(deserialize_with = "crate::middleware::manifest::deserialize_settings")]
        pub(super) settings: Vec<crate::middleware::manifest::MiddlewareSettingManifest>,
    }
    crate::embedded_config! { pub(super) static DEFINITION: Definition = include_str!("extensions.toml"); }
}
const MAX_SKILLS: usize = 64;
const MAX_SKILL_BYTES: u64 = 40_000;
const MAX_PLUGINS: usize = 32;
const MAX_PLUGIN_ID_BYTES: usize = 128;
const MAX_HOOK_CONTEXT_BYTES: usize = 40_000;
const MAX_HOOK_NOTICES: usize = 32;
const SKILL_FILE: &str = "SKILL.md";
const SESSION_HOOK_CONTEXT_KIND: &str = "extension_session_hook";

super::manifest::middleware_manifest! {
/// Configuration and presentation metadata for installed connectors and extensions.
    "extensions", text::DEFINITION, required: false, settings: &text::DEFINITION.settings
}

/// How connector MCP tools that may modify external state are governed for one Bot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConnectorWritePolicy {
    /// Only expose tools explicitly annotated as read-only.
    ReadOnly,
    /// Expose write tools, requiring approval before running them.
    #[default]
    Ask,
    /// Expose write tools without requiring approval.
    Allow,
}

impl ConnectorWritePolicy {
    /// Reads the Bot's `connector_writes` middleware setting, or its default.
    /// # Errors
    ///
    /// Returns an error when the setting has an invalid type or unrecognized value.
    pub fn from_settings<'a>(
        setting: impl Fn(&str) -> Option<&'a FrontendSettingValue>,
    ) -> Result<Self> {
        const ID: &str = "connector_writes";
        let value = match setting(ID) {
            None => "ask",
            Some(FrontendSettingValue::String(value)) => value.as_str(),
            Some(FrontendSettingValue::Integer(_)) => {
                return Err(Error::Invalid(format!(
                    "middleware setting `{}.{ID}` must be string",
                    MANIFEST.id
                )));
            }
        };
        match value {
            "read_only" => Ok(Self::ReadOnly),
            "ask" => Ok(Self::Ask),
            "allow" => Ok(Self::Allow),
            other => Err(Error::Invalid(format!(
                "invalid `{}.{ID}` value `{other}`",
                MANIFEST.id
            ))),
        }
    }
}

/// One remote HTTPS Streamable HTTP MCP server declared by a plugin package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMcpServer {
    /// Stable server name within the package.
    pub name: String,
    /// Validated HTTPS endpoint URL.
    pub url: String,
}

/// One validated package format understood by the extensions middleware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionPackageKind {
    /// Selects the skill case.
    Skill,
    /// Selects the plugin case.
    Plugin,
}

/// Frontend-safe metadata read from one extension package root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionPackage {
    /// The kind.
    pub kind: ExtensionPackageKind,
    /// The name.
    pub name: String,
    /// The version.
    pub version: Option<String>,
    /// The description.
    pub description: String,
    /// The skills.
    pub skills: Vec<String>,
    /// The hooks.
    pub hooks: Vec<ExtensionHook>,
    /// Remote HTTPS MCP servers declared by the package.
    pub mcp_servers: Vec<RemoteMcpServer>,
}

/// One executable hook shown to an owner before trust is granted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionHook {
    /// The event.
    pub event: String,
    /// The matcher.
    pub matcher: Option<String>,
    /// The command.
    pub command: String,
    /// The timeout seconds.
    pub timeout_seconds: u64,
}

/// Validates and inspects one standalone Agent Skill or Agent Plugin package.
/// # Errors
///
/// Returns an error if validation or an operation required by this function fails.
pub fn inspect_package(root: impl AsRef<Path>) -> Result<ExtensionPackage> {
    let root = package::canonical_root(root.as_ref())?;
    Ok(package::load(root)?.metadata)
}

#[derive(Clone)]
struct Skill {
    description: String,
    location: PathBuf,
}

struct AuthorizedHooks {
    set: hooks::HookSet,
    authorization: CommandAuthorization,
}

/// Discovers bounded skill extensions, plugin hooks, and connector tools.
pub struct Extensions {
    skills: BTreeMap<String, Skill>,
    plugins: BTreeSet<String>,
    plugin_roots: BTreeSet<PathBuf>,
    hooks: Vec<AuthorizedHooks>,
    hook_workspace: Option<PathBuf>,
    hook_runtime: Option<hooks::HookRuntime>,
    connectors: usize,
    tools: Vec<Arc<dyn Tool>>,
}

impl std::fmt::Debug for Extensions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Extensions")
            .field("skills", &self.skills.keys().collect::<Vec<_>>())
            .field("plugins", &self.plugins)
            .field("plugin_roots", &self.plugin_roots)
            .field("hook_workspace", &self.hook_workspace)
            .field("connectors", &self.connectors)
            .field("tools", &self.tools.len())
            .finish_non_exhaustive()
    }
}

impl Extensions {
    /// Discovers direct child `SKILL.md` files under each root.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn discover(roots: impl IntoIterator<Item = PathBuf>) -> Result<Self> {
        let mut skills = BTreeMap::new();
        discover_roots(roots, &mut skills, None, false)?;
        Ok(Self {
            skills,
            plugins: BTreeSet::new(),
            plugin_roots: BTreeSet::new(),
            hooks: Vec::new(),
            hook_workspace: None,
            hook_runtime: None,
            connectors: 0,
            tools: Vec::new(),
        })
    }

    /// Attaches gateway-resolved connector tools to be registered in the session's tool catalog.
    #[must_use]
    pub fn with_tools(
        mut self,
        connectors: usize,
        tools: impl IntoIterator<Item = Arc<dyn Tool>>,
    ) -> Self {
        self.connectors = self.connectors.saturating_add(connectors);
        self.tools.extend(tools);
        self
    }

    /// Composes one chat's extensions: the workspace's skill directories, then the explicit
    /// roots, then user-installed skills, then the plugin snapshots and their contributions.
    ///
    /// Installed skill directory symlinks resolve to their canonical resource roots; files
    /// within each skill remain confined to that directory. The optional predicate authorizes
    /// command hooks for that snapshot and is checked immediately before every launch; hooks
    /// run only after [`Self::start_hooks`]. Callers must pass immutable snapshots rather
    /// than paths discovered from a workspace.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn installed(
        workspace: &Path,
        roots: impl IntoIterator<Item = PathBuf>,
        plugins: impl IntoIterator<Item = (PathBuf, Option<CommandAuthorization>)>,
    ) -> Result<Self> {
        Self::discover_installed(Some(workspace), roots)?.load_plugins(plugins, workspace)
    }

    /// Returns the gateway catalog entry for user-installed skills, outside any chat.
    /// # Errors
    ///
    /// Returns an error if an installed skill is invalid.
    pub fn installed_contribution() -> Result<FrontendContribution> {
        Ok(Self::discover_installed(None, [])?.contribution())
    }

    fn discover_installed(
        workspace: Option<&Path>,
        roots: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Self> {
        let workspace_roots = workspace.into_iter().flat_map(|workspace| {
            text::DEFINITION
                .workspace_skill_roots
                .iter()
                .map(move |root| workspace.join(root))
        });
        let mut discovered = Self::discover(workspace_roots.chain(roots))?;
        discover_roots(installed_skill_roots(), &mut discovered.skills, None, true)?;
        Ok(discovered)
    }

    fn load_plugins(
        mut self,
        roots: impl IntoIterator<Item = (PathBuf, Option<CommandAuthorization>)>,
        workspace: impl AsRef<Path>,
    ) -> Result<Self> {
        if !self.plugins.is_empty() {
            return Err(Error::Internal("plugins were activated twice".into()));
        }
        let roots = roots.into_iter().collect::<Vec<_>>();
        if roots.is_empty() {
            return Ok(self);
        }
        let workspace = canonical_directory(workspace.as_ref(), "plugin workspace")?;
        let workspace_dir = Dir::open_ambient_dir(&workspace, ambient_authority())?;
        let data_root = workspace.join(".mobius/extensions");
        workspace_dir.create_dir_all(".mobius/extensions")?;
        let data_root_dir = workspace_dir.open_dir(".mobius/extensions")?;
        let mut ignore = cap_std::fs::OpenOptions::new();
        ignore.write(true).create_new(true);
        match data_root_dir.open_with(".gitignore", &ignore) {
            Ok(mut file) => file.write_all(b"*\n")?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let data_root = canonical_directory(&data_root, "plugin data root")?;
        if !data_root.starts_with(&workspace) {
            return Err(Error::Invalid(
                "plugin data root escapes the workspace".into(),
            ));
        }
        for (root, authorization) in roots {
            if self.plugins.len() == MAX_PLUGINS {
                return Err(Error::Invalid(format!(
                    "plugin count exceeds {MAX_PLUGINS}"
                )));
            }
            let root = package::canonical_root(&root)?;
            if root.starts_with(&workspace) || workspace.starts_with(&root) {
                return Err(Error::Invalid(
                    "plugin snapshot and writable workspace must not overlap".into(),
                ));
            }
            let package::LoadedPackage {
                root,
                metadata: package,
                skills,
                hooks,
            } = package::load(root)?;
            if package.kind != ExtensionPackageKind::Plugin {
                return Err(Error::Internal(
                    "activated extension is not a plugin".into(),
                ));
            }
            let inserted = self.plugins.insert(package.name.clone()); // rules-allow: the plugin set and the hook set each own the name
            if !inserted {
                return Err(Error::Duplicate(format!("plugin `{}`", package.name)));
            }
            self.plugin_roots.insert(root.clone()); // rules-allow: the resource roots and the hook set each own the root
            let data = data_root.join(&package.name);
            data_root_dir.create_dir_all(&package.name)?;
            let data = canonical_directory(&data, "plugin data directory")?;
            if !data.starts_with(&data_root) {
                return Err(Error::Invalid(format!(
                    "plugin `{}` data directory escapes its root",
                    package.name
                )));
            }
            for (name, skill) in skills {
                if self.skills.contains_key(&name) {
                    return Err(Error::Duplicate(format!("skill `{name}`")));
                }
                if self.skills.len() == MAX_SKILLS {
                    return Err(Error::Invalid(format!("skill count exceeds {MAX_SKILLS}")));
                }
                self.skills.insert(name, skill);
            }
            let hooks = hooks
                .map(|definitions| hooks::HookSet::new(package.name, root, &data, definitions))
                .transpose()?;
            if let (Some(authorization), Some(hooks)) = (authorization, hooks)
                && !hooks.is_empty()
            {
                self.hooks.push(AuthorizedHooks {
                    set: hooks,
                    authorization,
                });
            }
        }
        if !self.hooks.is_empty() {
            self.hook_workspace = Some(workspace);
        }
        Ok(self)
    }

    /// Starts authorized plugin hooks in the chat's sandbox, which must already allow
    /// reading [`Self::resource_roots`].
    /// # Errors
    ///
    /// Returns an error if the hook runtime cannot start.
    pub fn start_hooks(mut self, backend: Arc<dyn SandboxBackend>) -> Result<Self> {
        if let Some(workspace) = self.hook_workspace.take() {
            self.hook_runtime = Some(hooks::HookRuntime::new(backend, &workspace)?);
        }
        Ok(self)
    }

    /// Returns the canonical skill directories and plugin snapshots that generic read tools
    /// may access.
    #[must_use]
    pub fn resource_roots(&self) -> Vec<PathBuf> {
        self.skills
            .values()
            .filter_map(|skill| skill.location.parent().map(Path::to_path_buf))
            .chain(self.plugin_roots.iter().cloned()) // rules-allow: callers receive owned roots
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn contribution(&self) -> FrontendContribution {
        let count = self.plugins.len()
            + self.connectors
            + self
                .skills
                .keys()
                .filter(|name| {
                    name.split_once(':')
                        .is_none_or(|(plugin, _)| !self.plugins.contains(plugin))
                })
                .count();
        FrontendContribution {
            capability: MANIFEST.id.into(),
            count: Some(count),
            count_label: None,
            commands: Vec::new(),
            widgets: vec![Arc::new(FrontendWidget::new(
                "count",
                FrontendSlot::Header,
                text::DEFINITION
                    .widget_count
                    .replace("{count}", &count.to_string()),
            ))],
            references: self
                .skills
                .iter()
                .map(|(name, skill)| FrontendReference {
                    trigger: '$',
                    value: name.clone().into(), // rules-allow: owned frontend record built from the discovered skill
                    description: skill.description.clone().into(), // rules-allow: owned frontend record built from the discovered skill
                })
                .collect(),
        }
    }

    fn section(&self) -> Result<Option<PromptSection>> {
        if self.skills.is_empty() {
            return Ok(None);
        }
        let mut body = format!("{}\n", text::DEFINITION.prompt_default.trim());
        for (name, skill) in &self.skills {
            let location = skill.location.to_string_lossy();
            body.push('\n');
            body.push_str(&serde_json::to_string(&[
                name.as_str(),
                skill.description.as_str(),
                location.as_ref(),
            ])?);
        }
        Ok(Some(PromptSection::new(body).with_context_kind(
            crate::protocol::ContextPartKind::Skills,
        )))
    }

    async fn run_hooks(
        &self,
        event: hooks::HookEvent,
        input: Value,
        matcher_subjects: &[&str],
    ) -> Vec<hooks::HookOutcome> {
        match &self.hook_runtime {
            Some(runtime) => match runtime
                .run_all(&self.hooks, event, input, matcher_subjects)
                .await
            {
                Ok(outcomes) => outcomes,
                Err(error) => vec![hooks::HookOutcome::failed(error.to_string())],
            },
            None => Vec::new(),
        }
    }

    /// Runs a hook inside an active turn, with the turn's shared input fields plus
    /// `fields`, and reports its notices to `events`.
    async fn run_turn_hook(
        &self,
        event: hooks::HookEvent,
        turn: TurnIdentity<'_>,
        fields: impl IntoIterator<Item = (String, Value)>,
        subjects: &[&str],
        events: &mut Vec<EventMsg>,
    ) -> Vec<hooks::HookOutcome> {
        let mut input = hook_input(
            turn.session_id,
            turn.model,
            Some(turn.approval_policy),
            Some(turn.turn_id),
        );
        input.extend(fields);
        let outcomes = self.run_hooks(event, Value::Object(input), subjects).await;
        push_hook_notices(events, &outcomes);
        outcomes
    }

    /// Runs a tool hook: `tool` supplies the tool name, input and matcher subjects.
    async fn run_tool_hook(
        &self,
        event: hooks::HookEvent,
        turn: TurnIdentity<'_>,
        tool: HookTool,
        fields: impl IntoIterator<Item = (String, Value)>,
        events: &mut Vec<EventMsg>,
    ) -> Vec<hooks::HookOutcome> {
        let subjects: Vec<&str> = tool.subjects.iter().map(AsRef::as_ref).collect();
        let tool_fields = [
            ("tool_name".into(), Value::String(tool.name)),
            ("tool_input".into(), tool.input),
        ];
        self.run_turn_hook(
            event,
            turn,
            tool_fields.into_iter().chain(fields),
            &subjects,
            events,
        )
        .await
    }

    async fn run_compact_hook(
        &self,
        event: hooks::HookEvent,
        context: &mut CompactContext<'_>,
    ) -> Result<()> {
        if self.hook_runtime.is_none() {
            return Ok(());
        }
        let mut input = hook_input(
            context.session_id,
            context.model,
            None,
            Some(context.turn_id),
        );
        input.insert("trigger".into(), Value::String("auto".into()));
        let outcomes = self.run_hooks(event, Value::Object(input), &["auto"]).await;
        push_hook_notices(context.events, &outcomes);
        if let Some(outcome) = outcomes
            .iter()
            .find(|outcome| outcome.continue_session == Some(false))
        {
            context.stop(hook_stop_reason(outcome))?;
        }
        Ok(())
    }
}

/// Returns whether a package name is canonical for the supported extension formats.
#[must_use]
pub fn valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PLUGIN_ID_BYTES
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.')
        })
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && !name.contains("--")
        && !name.contains("..")
}

fn canonical_directory(path: &Path, name: &str) -> Result<PathBuf> {
    let path = std::fs::canonicalize(path)
        .map_err(|error| Error::Invalid(format!("invalid {name}: {error}")))?;
    if !path.is_dir() {
        return Err(Error::Invalid(format!(
            "{name} is not a directory: {}",
            path.display()
        )));
    }
    if path.as_os_str().len() > hooks::MAX_PATH_BYTES {
        return Err(Error::Invalid(format!("{name} path is too long")));
    }
    Ok(path)
}

fn confined_path(root: &Path, value: &str, require_dot_prefix: bool) -> Result<PathBuf> {
    if value.is_empty() || (require_dot_prefix && !value.starts_with("./")) {
        return Err(Error::Invalid(format!(
            "plugin path `{value}` must start with `./`"
        )));
    }
    let relative = Path::new(value);
    if !crate::is_confined_relative(relative) {
        return Err(Error::Invalid(format!(
            "plugin path `{value}` is not confined to its package"
        )));
    }
    let mut current = root.to_path_buf();
    for part in relative.components() {
        let Component::Normal(part) = part else {
            continue;
        };
        current.push(part);
        if std::fs::symlink_metadata(&current)?
            .file_type()
            .is_symlink()
        {
            return Err(Error::Invalid(format!(
                "plugin path `{value}` contains a symlink"
            )));
        }
    }
    let path = std::fs::canonicalize(current)?;
    if !path.starts_with(root) {
        return Err(Error::Invalid(format!(
            "plugin path `{value}` escapes its package"
        )));
    }
    Ok(path)
}

fn read_bounded_file(path: &Path, max_bytes: u64, name: &str) -> Result<Vec<u8>> {
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(Error::Invalid(format!(
            "{name} is not a regular file: {}",
            path.display()
        )));
    }
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::Invalid(format!(
            "{name} is not a regular file: {}",
            path.display()
        )));
    }
    crate::read_within(file, max_bytes)?
        .ok_or_else(|| Error::Invalid(format!("{name} exceeds {max_bytes} bytes")))
}

fn discover_roots(
    roots: impl IntoIterator<Item = PathBuf>,
    skills: &mut BTreeMap<String, Skill>,
    namespace: Option<&str>,
    installed: bool,
) -> Result<()> {
    for root in roots {
        let root_path = match std::fs::canonicalize(&root) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let root = match Dir::open_ambient_dir(&root_path, ambient_authority()) {
            Ok(root) => root,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let mut directories = root
            .entries()?
            .map(|entry| entry.map(|entry| PathBuf::from(entry.file_name())))
            .collect::<std::io::Result<Vec<_>>>()?;
        directories.sort();
        for directory_path in directories {
            // User-installed aliases select a skill root, not permission to escape it.
            let opened = if installed {
                std::fs::canonicalize(root_path.join(&directory_path)).and_then(|path| {
                    Dir::open_ambient_dir(&path, ambient_authority())
                        .map(|directory| (path, directory))
                })
            } else {
                root.open_dir(&directory_path)
                    .map(|directory| (root_path.join(&directory_path), directory))
            };
            let (skill_root, directory) = match opened {
                Ok(opened) => opened,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let metadata = match directory.metadata(SKILL_FILE) {
                Ok(metadata) => metadata,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if !metadata.is_file() {
                continue;
            }
            let content = read_skill_resource(&directory, Path::new(SKILL_FILE))?;
            let skill_path = skill_root.join(SKILL_FILE);
            let (name, description) = skill_metadata(&skill_path, &content);
            let name = match namespace {
                Some(namespace) => format!("{namespace}:{name}"),
                None => name,
            };
            if skills.contains_key(&name) {
                if installed {
                    continue;
                }
                return Err(Error::Duplicate(format!("skill `{name}`")));
            }
            if skills.len() == MAX_SKILLS {
                return Err(Error::Invalid(format!("skill count exceeds {MAX_SKILLS}")));
            }
            skills.insert(
                name,
                Skill {
                    description,
                    location: skill_path,
                },
            );
        }
    }
    Ok(())
}

fn installed_skill_roots() -> Vec<PathBuf> {
    let home = env::home_dir();
    let codex_home = env::var_os("CODEX_HOME").map(PathBuf::from);
    installed_skill_roots_from(home, codex_home)
}

fn installed_skill_roots_from(home: Option<PathBuf>, codex_home: Option<PathBuf>) -> Vec<PathBuf> {
    let codex_home = codex_home.or_else(|| home.as_ref().map(|path| path.join(".codex")));
    let mut roots = Vec::new();
    if let Some(home) = home {
        roots.push(home.join(".agents/skills"));
    }
    if let Some(codex_home) = codex_home {
        roots.push(codex_home.join("skills"));
        roots.push(codex_home.join("skills/.system"));
    }
    roots.push(PathBuf::from("/etc/codex/skills"));
    roots
}

fn hook_input(
    session_id: &SessionId,
    model: &str,
    approval_policy: Option<ApprovalPolicy>,
    turn_id: Option<&str>,
) -> serde_json::Map<String, Value> {
    let mut input = serde_json::Map::from_iter([
        ("session_id".into(), Value::String(session_id.to_string())),
        ("transcript_path".into(), Value::Null),
        ("model".into(), Value::String(model.into())),
    ]);
    if let Some(approval_policy) = approval_policy {
        input.insert(
            "permission_mode".into(),
            Value::String(hooks::permission_mode(approval_policy).into()),
        );
    }
    if let Some(turn_id) = turn_id {
        input.insert("turn_id".into(), Value::String(turn_id.into()));
    }
    input
}

fn hook_notices(outcomes: &[hooks::HookOutcome]) -> Vec<String> {
    let mut messages = Vec::new();
    for outcome in outcomes {
        for message in [&outcome.failure, &outcome.system_message]
            .into_iter()
            .flatten()
        {
            if messages.len() == MAX_HOOK_NOTICES {
                messages.push(text::DEFINITION.notice_omitted.as_str().into());
                return messages;
            }
            messages.push(message.clone()); // rules-allow: warning events own copies of the borrowed hook outcomes
        }
    }
    messages
}

fn push_hook_notices(events: &mut Vec<EventMsg>, outcomes: &[hooks::HookOutcome]) {
    events.extend(hook_notices(outcomes).into_iter().map(|message| {
        EventMsg::Warning(WarningEvent {
            message: message.into(),
        })
    }));
}

/// Transient notices are shown live but left out of history, so a hook that runs whenever a
/// chat is reopened does not add a row each time.
fn publish_hook_notices(
    runtime: &RuntimeContext,
    outcomes: &[hooks::HookOutcome],
    transient: bool,
) -> Result<()> {
    for (index, message) in hook_notices(outcomes).into_iter().enumerate() {
        for mut event in
            super::MiddlewareCommandOutput::render(MANIFEST.id, message, FrontendTone::Warning)
                .events
        {
            if transient && let FrontendEvent::Render { block, .. } = &mut event {
                block.id = Some(format!("{TRANSIENT_BLOCK_ID_PREFIX}hook-notice-{index}"));
            }
            (runtime.frontend)(event)?;
        }
    }
    Ok(())
}

fn deliver_hook_context(
    outcomes: &[hooks::HookOutcome],
    mut deliver: impl FnMut(&hooks::HookOutcome, &str) -> Result<bool>,
) -> Result<()> {
    let mut remaining = MAX_HOOK_CONTEXT_BYTES;
    for outcome in outcomes {
        let Some(additional) = outcome.additional_context.as_deref() else {
            continue;
        };
        if outcome.deliver_once.is_some() && additional.len() > remaining {
            continue;
        }
        let additional = truncate_utf8(additional, remaining);
        if !additional.is_empty() && deliver(outcome, additional)? {
            remaining = remaining.saturating_sub(additional.len()).saturating_sub(2);
        }
    }
    Ok(())
}

fn hook_stop_reason(outcome: &hooks::HookOutcome) -> String {
    [
        outcome.failure.as_deref(),
        outcome.reason.as_deref(),
        outcome.stop_reason.as_deref(),
        outcome.additional_context.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|value| !value.trim().is_empty())
    .unwrap_or(&text::DEFINITION.hook_stopped)
    .into()
}

impl Middleware for Extensions {
    fn name(&self) -> &'static str {
        MANIFEST.id
    }

    fn register(&self, catalog: &mut Catalog, _runtime: &RuntimeContext) -> Result<()> {
        for tool in &self.tools {
            catalog.register(Arc::clone(tool))?;
        }
        Ok(())
    }

    fn prompt_section(&self, _runtime: &super::RuntimeContext) -> Result<Option<PromptSection>> {
        self.section()
    }

    fn session_start<'a>(
        &'a self,
        context: &'a mut SessionStartContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.hook_runtime.is_none() {
                return Ok(());
            }
            let source = match context.source() {
                SessionStartSource::Startup => "startup",
                SessionStartSource::Resume => "resume",
                SessionStartSource::Compact => "compact",
            };
            let (event, input, subjects) = match &context.runtime.role {
                AgentRole::Main => {
                    let mut input = hook_input(
                        &context.runtime.session_id,
                        &context.runtime.model,
                        Some(context.runtime.approval_policy),
                        None,
                    );
                    input.insert("source".into(), Value::String(source.into()));
                    (hooks::HookEvent::SessionStart, input, vec![source])
                }
                AgentRole::Subagent { .. } if context.source() == SessionStartSource::Compact => {
                    return Ok(());
                }
                AgentRole::Subagent {
                    parent_session_id,
                    parent_turn_id,
                } => {
                    let mut input = hook_input(
                        parent_session_id,
                        &context.runtime.model,
                        Some(context.runtime.approval_policy),
                        Some(parent_turn_id),
                    );
                    input.extend([
                        (
                            "agent_id".into(),
                            Value::String(context.runtime.session_id.to_string()),
                        ),
                        ("agent_type".into(), Value::String("subagent".into())),
                    ]);
                    (hooks::HookEvent::SubagentStart, input, vec!["subagent"])
                }
            };
            let outcomes = self.run_hooks(event, Value::Object(input), &subjects).await;
            publish_hook_notices(
                context.runtime,
                &outcomes,
                context.source() == SessionStartSource::Resume,
            )?;
            deliver_hook_context(&outcomes, |outcome, additional| {
                let kind = outcome
                    .session_context_kind
                    .as_deref()
                    .unwrap_or(SESSION_HOOK_CONTEXT_KIND);
                if outcome.deliver_once.is_none()
                    && context
                        .input
                        .iter()
                        .rev()
                        .find(|item| internal_message_kind(item) == Some(kind))
                        .is_some_and(|item| {
                            item.pointer("/content/0/text").and_then(Value::as_str)
                                == Some(additional)
                        })
                {
                    return Ok(false);
                }
                let appended = context.delivery_once.deliver(
                    context.input,
                    outcome.deliver_once.as_deref(),
                    || internal_user_message(kind, additional),
                )?;
                context.input_changed |= appended;
                Ok(appended)
            })?;
            if let Some(outcome) = outcomes
                .iter()
                .find(|outcome| outcome.continue_session == Some(false))
            {
                context.stop(hook_stop_reason(outcome))?;
            }
            Ok(())
        })
    }

    fn message_submit<'a>(
        &'a self,
        context: &'a mut MessageSubmitContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.hook_runtime.is_none() {
                return Ok(());
            }
            if !matches!(context.author, crate::protocol::MessageAuthor::User) {
                return Ok(());
            }
            let outcomes = self
                .run_turn_hook(
                    hooks::HookEvent::UserPromptSubmit,
                    context.turn,
                    [("prompt".into(), Value::String(context.message.into()))],
                    &[],
                    context.events,
                )
                .await;
            if let Some(outcome) = outcomes.iter().find(|outcome| {
                outcome.decision == Some(hooks::HookDecision::Block)
                    || outcome.continue_session == Some(false)
            }) {
                context.reject(hook_stop_reason(outcome))?;
            } else {
                deliver_hook_context(&outcomes, |outcome, additional| {
                    context.delivery_once.deliver(
                        &mut context.input,
                        outcome.deliver_once.as_deref(),
                        || internal_user_message("extension_prompt_hook", additional),
                    )
                })?;
            }
            Ok(())
        })
    }

    fn pre_tool_use<'a>(
        &'a self,
        context: &'a mut PreToolUseContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.hook_runtime.is_none() {
                return Ok(());
            }
            let tool = context.tools.hook_tool(context.call(), None);
            let call_id = Value::String(context.call().call_id.to_string());
            let outcomes = self
                .run_tool_hook(
                    hooks::HookEvent::PreToolUse,
                    context.turn,
                    tool,
                    [("tool_use_id".into(), call_id)],
                    context.events,
                )
                .await;
            deliver_hook_context(&outcomes, |outcome, additional| {
                context.delivery_once.deliver(
                    &mut context.input,
                    outcome.deliver_once.as_deref(),
                    || internal_user_message("extension_tool_hook", additional),
                )
            })?;
            if let Some(outcome) = outcomes.iter().find(|outcome| {
                outcome.failure.is_some()
                    || outcome.permission_decision == Some(hooks::PermissionDecision::Deny)
                    || outcome.decision == Some(hooks::HookDecision::Block)
            }) {
                return context.deny(hook_stop_reason(outcome));
            }
            let mut rewrites = outcomes
                .into_iter()
                .filter_map(|outcome| outcome.updated_input);
            let Some(rewrite) = rewrites.next() else {
                return Ok(());
            };
            if rewrites.any(|candidate| candidate != rewrite) {
                return context.deny(text::DEFINITION.hook_conflicting_rewrites.as_str());
            }
            let original_name = Arc::clone(&context.call().name);
            match context
                .tools
                .rewrite_hook_input(&original_name, rewrite)
                .and_then(|arguments| context.replace(original_name, arguments))
            {
                Ok(()) => Ok(()),
                Err(error) => context.deny(error.to_string()),
            }
        })
    }

    fn permission_request<'a>(
        &'a self,
        context: &'a mut PermissionRequestContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.hook_runtime.is_none() {
                return Ok(());
            }
            let mut all_allowed = !context.requested_call_ids.is_empty();
            for call_id in context.requested_call_ids {
                let call = context
                    .calls
                    .iter()
                    .find(|call| call.call_id == *call_id)
                    .ok_or_else(|| Error::Internal("approval hook call is missing".into()))?;
                let tool = context.tools.hook_tool(call, Some(context.reason));
                let outcomes = self
                    .run_tool_hook(
                        hooks::HookEvent::PermissionRequest,
                        context.turn,
                        tool,
                        [],
                        context.events,
                    )
                    .await;
                if let Some(outcome) = outcomes.iter().find(|outcome| {
                    outcome.failure.is_some()
                        || outcome.permission_decision == Some(hooks::PermissionDecision::Deny)
                }) {
                    return context.deny(hook_stop_reason(outcome));
                }
                all_allowed &= outcomes.iter().any(|outcome| {
                    outcome.permission_decision == Some(hooks::PermissionDecision::Allow)
                });
            }
            if all_allowed {
                context.allow();
            }
            Ok(())
        })
    }

    fn post_tool_use<'a>(
        &'a self,
        context: &'a mut PostToolUseContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.hook_runtime.is_none() {
                return Ok(());
            }
            let tool = context.tools.hook_tool(context.call, None);
            let fields = [
                (
                    "tool_use_id".into(),
                    Value::String(context.call.call_id.to_string()),
                ),
                (
                    "tool_response".into(),
                    serde_json::to_value(&context.result().output)?,
                ),
            ];
            let outcomes = self
                .run_tool_hook(
                    hooks::HookEvent::PostToolUse,
                    context.turn,
                    tool,
                    fields,
                    context.events,
                )
                .await;
            if let Some(outcome) = outcomes.iter().find(|outcome| {
                outcome.decision == Some(hooks::HookDecision::Block)
                    || outcome.continue_session == Some(false)
            }) {
                context.replace(hook_stop_reason(outcome));
            }
            deliver_hook_context(&outcomes, |outcome, additional| {
                context.delivery_once.deliver(
                    &mut context.result.additional_input,
                    outcome.deliver_once.as_deref(),
                    || internal_user_message("extension_tool_hook", additional),
                )
            })?;
            Ok(())
        })
    }

    fn pre_compact<'a>(&'a self, context: &'a mut CompactContext<'_>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.run_compact_hook(hooks::HookEvent::PreCompact, context)
                .await
        })
    }

    fn post_compact<'a>(
        &'a self,
        context: &'a mut CompactContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.run_compact_hook(hooks::HookEvent::PostCompact, context)
                .await
        })
    }

    fn stop<'a>(&'a self, context: &'a mut StopContext<'_>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.hook_runtime.is_none() {
                return Ok(());
            }
            let (event, mut input, subjects) = match context.role() {
                AgentRole::Main => (
                    hooks::HookEvent::Stop,
                    hook_input(
                        context.turn.session_id,
                        context.turn.model,
                        Some(context.turn.approval_policy),
                        Some(context.turn.turn_id),
                    ),
                    Vec::new(),
                ),
                AgentRole::Subagent {
                    parent_session_id,
                    parent_turn_id,
                } => {
                    let mut input = hook_input(
                        parent_session_id,
                        context.turn.model,
                        Some(context.turn.approval_policy),
                        Some(parent_turn_id),
                    );
                    input.extend([
                        (
                            "agent_id".into(),
                            Value::String(context.turn.session_id.to_string()),
                        ),
                        ("agent_type".into(), Value::String("subagent".into())),
                        ("agent_transcript_path".into(), Value::Null),
                    ]);
                    (hooks::HookEvent::SubagentStop, input, vec!["subagent"])
                }
            };
            input.extend([
                (
                    "stop_hook_active".into(),
                    Value::Bool(context.stop_hook_active()),
                ),
                (
                    "last_assistant_message".into(),
                    context
                        .last_assistant_message()
                        .map_or(Value::Null, |message| Value::String(message.into())),
                ),
            ]);
            let outcomes = self.run_hooks(event, Value::Object(input), &subjects).await;
            push_hook_notices(context.events, &outcomes);
            if outcomes
                .iter()
                .any(|outcome| outcome.continue_session == Some(false))
            {
                return Ok(());
            }
            if let Some(outcome) = outcomes
                .iter()
                .find(|outcome| outcome.decision == Some(hooks::HookDecision::Block))
            {
                if context.stop_hook_active() {
                    context.events.push(EventMsg::Warning(WarningEvent {
                        message: text::DEFINITION.stop_hook_repeated.as_str().into(),
                    }));
                } else {
                    context.continue_with(hook_stop_reason(outcome))?;
                }
            }
            Ok(())
        })
    }

    fn session_end<'a>(&'a self, runtime: &'a RuntimeContext) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.hook_runtime.is_none() {
                return Ok(());
            }
            if runtime.role == AgentRole::Main {
                let mut input = hook_input(&runtime.session_id, &runtime.model, None, None);
                input.insert("reason".into(), Value::String("other".into()));
                let outcomes = self
                    .run_hooks(
                        hooks::HookEvent::SessionEnd,
                        Value::Object(input),
                        &["other"],
                    )
                    .await;
                publish_hook_notices(runtime, &outcomes, false)?;
            }
            Ok(())
        })
    }

    fn frontend(&self, _session_id: &str) -> FrontendContribution {
        self.contribution()
    }
}

fn read_skill_resource(directory: &Dir, path: &Path) -> Result<String> {
    if path.as_os_str().is_empty() || !crate::is_confined_relative(path) {
        return Err(unavailable_skill_resource());
    }
    // Avoid blocking on static special files, then verify the opened handle again.
    if !directory
        .metadata(path)
        .map_err(|error| skill_resource_error(&error))?
        .is_file()
    {
        return Err(unavailable_skill_resource());
    }
    let file = directory
        .open(path)
        .map_err(|error| skill_resource_error(&error))?;
    if !file
        .metadata()
        .map_err(|error| skill_resource_error(&error))?
        .is_file()
    {
        return Err(unavailable_skill_resource());
    }
    let bytes = crate::read_within(file, MAX_SKILL_BYTES)
        .map_err(|error| skill_resource_error(&error))?
        .ok_or_else(|| Error::Tool(format!("skill resource exceeds {MAX_SKILL_BYTES} bytes")))?;
    String::from_utf8(bytes)
        .map_err(|error| Error::Tool(format!("skill resource is not valid UTF-8: {error}")))
}

fn unavailable_skill_resource() -> Error {
    Error::Tool("skill resource is unavailable".into())
}

fn skill_resource_error(error: &std::io::Error) -> Error {
    Error::Tool(format!("skill resource is unavailable: {error}"))
}

fn skill_metadata(path: &std::path::Path, content: &str) -> (String, String) {
    let fallback = || {
        path.parent()
            .and_then(std::path::Path::file_name)
            .map_or_else(
                || "skill".into(),
                |name| name.to_string_lossy().into_owned(),
            )
    };
    let frontmatter = content
        .strip_prefix("---\n")
        .and_then(|content| content.split("\n---").next());
    let name = frontmatter.and_then(|value| frontmatter_value(value, "name"));
    let description = frontmatter.and_then(|value| frontmatter_value(value, "description"));
    (
        name.filter(|value| !value.is_empty())
            .unwrap_or_else(fallback),
        description
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(text::DEFINITION.fallback_skill_description.as_str())
            .chars()
            .take(500)
            .collect(),
    )
}

fn frontmatter_value(frontmatter: &str, key: &str) -> Option<String> {
    let lines = frontmatter.lines().collect::<Vec<_>>();
    let (index, value) = lines.iter().enumerate().find_map(|(index, line)| {
        line.strip_prefix(key)
            .and_then(|line| line.strip_prefix(':'))
            .map(|value| (index, value.trim()))
    })?;
    if !matches!(value, ">" | ">-" | ">+" | "|" | "|-" | "|+") {
        return Some(unquote(value));
    }
    let literal = value.starts_with('|');
    let values = lines
        .iter()
        .skip(index + 1)
        .take_while(|line| line.is_empty() || line.starts_with(' ') || line.starts_with('\t'))
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    Some(if literal {
        values.join("\n")
    } else {
        values.join(" ")
    })
}

fn unquote(value: &str) -> String {
    value
        .trim()
        .trim_matches(|character| character == '"' || character == '\'')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::TurnIdentity;

    fn trusted_hooks() -> CommandAuthorization {
        Arc::new(|launch| launch())
    }

    #[test]
    fn once_context_is_not_consumed_by_a_partial_delivery() {
        let outcomes = [
            hooks::HookOutcome {
                additional_context: Some("x".repeat(MAX_HOOK_CONTEXT_BYTES - 4)),
                ..Default::default()
            },
            hooks::HookOutcome {
                additional_context: Some("complete guidance".into()),
                deliver_once: Some("plugin:guidance".into()),
                ..Default::default()
            },
        ];
        let mut delivered = 0;

        deliver_hook_context(&outcomes, |outcome, _text| {
            assert_eq!(outcome.deliver_once, None);
            delivered += 1;
            Ok(true)
        })
        .expect("hook context");

        assert_eq!(delivered, 1);
    }

    #[test]
    fn untrusted_plugin_keeps_bundled_skills_without_loading_hooks() {
        let temporary = tempfile::tempdir().expect("temporary extensions");
        let workspace = temporary.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace");
        let plugin = temporary.path().join("ponytail \"quoted\"");
        std::fs::create_dir_all(plugin.join(".codex-plugin")).expect("manifest directory");
        std::fs::create_dir_all(plugin.join("skills/review")).expect("plugin skill");
        std::fs::create_dir_all(plugin.join("hooks")).expect("hooks directory");
        std::fs::write(
            plugin.join(".codex-plugin/plugin.json"),
            r#"{"name":"ponytail","skills":"./skills","hooks":"./hooks/hooks.json"}"#,
        )
        .expect("plugin manifest");
        std::fs::write(
            plugin.join("skills/review/SKILL.md"),
            "---\nname: review\ndescription: Review \"code\" and C:\\paths.\n---\nSkill body stays out of the catalog.",
        )
        .expect("skill manifest");
        std::fs::write(
            plugin.join("hooks/hooks.json"),
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"true"}]}]}}"#,
        )
        .expect("hook manifest");
        let plugin = std::fs::canonicalize(plugin).expect("canonical plugin root");
        let extensions =
            activate_plugin(&workspace, plugin.clone(), None).expect("activate plugin skills");

        assert!(extensions.skills.contains_key("ponytail:review"));
        assert!(extensions.hooks.is_empty());
        let section = extensions
            .section()
            .expect("skill section")
            .expect("skills");
        let (_, rows) = section.body.split_once("\n\n").expect("catalog rows");
        let rows = rows
            .lines()
            .map(|row| serde_json::from_str::<[String; 3]>(row).expect("JSON skill row"))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [[
                "ponytail:review".into(),
                "Review \"code\" and C:\\paths.".into(),
                plugin.join("skills/review/SKILL.md").display().to_string(),
            ]]
        );
    }

    #[tokio::test]
    async fn permission_allow_does_not_override_a_failed_hook() {
        let temporary = tempfile::tempdir().expect("temporary extensions");
        let extensions = extension_with_hooks(
            &temporary,
            r#"{"PermissionRequest":[{"hooks":[{"type":"command","command":"printf '%s' '{\"hookSpecificOutput\":{\"hookEventName\":\"PermissionRequest\",\"decision\":{\"behavior\":\"allow\"}}}'","timeout":1},{"type":"command","command":"printf '{'","timeout":1}]}]}"#,
        );
        let tools = crate::middleware::tools::Catalog::default();
        let calls = [crate::protocol::ToolCall {
            call_id: "call".into(),
            name: "tool".into(),
            arguments: serde_json::json!({}),
        }];
        let requested_call_ids = ["call".into()];
        let mut events = Vec::new();
        let mut context = PermissionRequestContext {
            turn: TurnIdentity {
                author: &crate::protocol::MessageAuthor::User,
                session_id: &"session".parse().expect("session ID"),
                turn_id: "turn",
                model: "model",
                approval_policy: ApprovalPolicy::Allow,
            },
            calls: &calls,
            requested_call_ids: &requested_call_ids,
            reason: "test",
            events: &mut events,
            tools: &tools,
            decision: None,
        };

        extensions
            .permission_request(&mut context)
            .await
            .expect("failed hook should become a denial");

        assert!(matches!(
            context.decision(),
            Some(crate::protocol::ReviewDecision::Denied { .. })
        ));
    }

    fn activate_plugin(
        workspace: &Path,
        plugin: PathBuf,
        trusted: Option<CommandAuthorization>,
    ) -> Result<Extensions> {
        let backend = Arc::new(crate::backend::sandbox::local::LocalSandbox::new(
            workspace,
        )?);
        Extensions::discover(Vec::<PathBuf>::new())?
            .load_plugins([(plugin, trusted)], workspace)?
            .start_hooks(backend)
    }

    fn extension_with_hooks(temporary: &tempfile::TempDir, hooks: &str) -> Extensions {
        let workspace = temporary.path().join("workspace");
        let plugin = temporary.path().join("plugin");
        std::fs::create_dir(&workspace).expect("workspace");
        std::fs::create_dir_all(plugin.join(".codex-plugin")).expect("manifest directory");
        std::fs::create_dir_all(plugin.join("hooks")).expect("hooks directory");
        std::fs::write(
            plugin.join(".codex-plugin/plugin.json"),
            r#"{"name":"plugin","hooks":"./hooks/hooks.json"}"#,
        )
        .expect("plugin manifest");
        std::fs::write(
            plugin.join("hooks/hooks.json"),
            format!(r#"{{"hooks":{hooks}}}"#),
        )
        .expect("hook manifest");
        activate_plugin(&workspace, plugin, Some(trusted_hooks())).expect("activate plugin")
    }

    #[test]
    fn plugin_snapshot_cannot_share_the_writable_workspace() {
        let workspace = tempfile::tempdir().expect("workspace");
        let plugin = workspace.path().join("plugin");
        std::fs::create_dir(&plugin).expect("plugin");
        let error = activate_plugin(workspace.path(), plugin, Some(trusted_hooks()))
            .expect_err("overlapping plugin must fail");

        assert!(error.to_string().contains("must not overlap"));
    }

    #[test]
    fn plugin_data_root_rejects_symlink_without_writing_outside() {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir().expect("temporary extensions");
        let workspace = temporary.path().join("workspace");
        let outside = temporary.path().join("outside");
        let plugin = temporary.path().join("plugin");
        std::fs::create_dir(&workspace).expect("workspace");
        std::fs::create_dir(&outside).expect("outside directory");
        std::fs::create_dir(&plugin).expect("plugin");
        symlink(&outside, workspace.join(".mobius")).expect("symlink data root");
        let result = activate_plugin(&workspace, plugin, Some(trusted_hooks()));

        assert!(result.is_err());
        assert!(!outside.join("extensions").exists());
    }

    #[test]
    fn skill_resource_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir().expect("temporary skills");
        let skill = temporary.path().join("skill");
        std::fs::create_dir(&skill).expect("create skill");
        let outside = temporary.path().join("outside.md");
        std::fs::write(&outside, "outside").expect("write outside");
        symlink(outside, skill.join("escape.md")).expect("create escape");
        let directory = Dir::open_ambient_dir(&skill, ambient_authority()).expect("open skill");

        assert!(read_skill_resource(&directory, Path::new("escape.md")).is_err());
    }
}
