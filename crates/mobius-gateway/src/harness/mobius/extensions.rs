//! Owner-managed Connectors and immutable extension snapshots.

pub(crate) mod credentials;
mod git_https;
pub(crate) mod http;
pub(crate) mod mcp;
pub(crate) mod oauth;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mobius::backend::sandbox::CommandAuthorization;
use mobius::middleware::extensions::{
    ConnectorWritePolicy, ExtensionHook, ExtensionPackageKind, MANIFEST, inspect_package,
    valid_package_name,
};
use mobius::middleware::tools::Tool;
use mobius::protocol::FrontendSymbol;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::process::Command;
use url::Url;
use uuid::Uuid;

use self::credentials::ConnectorCredentialStore;
use self::mcp::{DiscoveredMcpTool, RemoteMcpTool};
use crate::config::{ConfigStore, GatewayConfig};
use crate::wire::{
    AutomationRecipe, ConnectorAuthSpec, ConnectorAuthState, ConnectorSpec,
    ConnectorWebhookProvision, ExtensionHookRecord, ExtensionKind, ExtensionRecord, ReceiverPreset,
};
use crate::{Error, Result};

const MAX_EXTENSIONS: usize = 64;
/// Maximum UTF-8 byte length of an extension source URL.
pub const MAX_EXTENSION_SOURCE_BYTES: usize = 4_096;
const MAX_REFERENCE_BYTES: usize = 256;
const MAX_SUBDIRECTORY_BYTES: usize = 1_024;
const MAX_PACKAGE_FILES: usize = 4_096;
const MAX_PACKAGE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 4_096;
const GIT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExtensionSource {
    pub(crate) url: Arc<str>,
    pub(crate) reference: Option<Arc<str>>,
    pub(crate) subdirectory: Option<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstalledExtension {
    pub(crate) kind: ExtensionKind,
    pub(crate) name: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) label: Option<Arc<str>>,
    pub(crate) description: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) symbol: Option<Arc<FrontendSymbol>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) icon_url: Option<Arc<str>>,
    pub(crate) version: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<ExtensionSource>,
    #[serde(default)]
    pub(crate) resolved_revision: Arc<str>,
    #[serde(default)]
    pub(crate) digest: Arc<str>,
    #[serde(default)]
    pub(crate) skills: Arc<[String]>,
    #[serde(default)]
    pub(crate) hooks: Arc<[ExtensionHookRecord]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) trusted_hook_digest: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mcp_url: Option<Arc<str>>,
    #[serde(default)]
    pub(crate) auth: Arc<ConnectorAuthSpec>,
    #[serde(default, skip_serializing_if = "slice_is_empty")]
    pub(crate) discovered_tools: Arc<[DiscoveredMcpTool]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) trigger: Option<Arc<ReceiverPreset>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) webhook_provision: Option<ConnectorWebhookProvision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recipe: Option<Arc<AutomationRecipe>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) webhook_id: Option<Arc<str>>,
}

impl InstalledExtension {
    pub(crate) fn replace_snapshot(&mut self, mut staged: Self) {
        staged.trusted_hook_digest = self
            .trusted_hook_digest
            .take()
            .filter(|_| staged.digest == self.digest);
        if staged.discovered_tools.is_empty() && staged.mcp_url == self.mcp_url {
            staged.discovered_tools = Arc::clone(&self.discovered_tools);
        }
        if staged.webhook_id.is_none() {
            staged.webhook_id = self.webhook_id.as_ref().map(Arc::clone);
        }
        *self = staged;
    }

    /// Whether the owner trusted this exact snapshot's hooks, or it declares none.
    fn hooks_trusted(&self) -> bool {
        self.hooks.is_empty() || self.trusted_hook_digest.as_ref() == Some(&self.digest)
    }

    /// Credential storage key for this Connector (shared OAuth group or connector ID).
    pub(crate) fn auth_key<'a>(&'a self, id: &'a str) -> &'a str {
        oauth::auth_key(id, &self.auth)
    }

    /// Current authentication state resolved against the private credential store.
    pub(crate) fn auth_state(
        &self,
        id: &str,
        credentials: &ConnectorCredentialStore,
    ) -> ConnectorAuthState {
        match &*self.auth {
            ConnectorAuthSpec::None => ConnectorAuthState::NotRequired,
            ConnectorAuthSpec::Bearer { .. } => {
                if credentials
                    .has_api_auth(self.auth_key(id), &[])
                    .unwrap_or(false)
                {
                    ConnectorAuthState::Connected
                } else {
                    ConnectorAuthState::Disconnected
                }
            }
            ConnectorAuthSpec::Oauth2 { scopes, .. } => {
                if credentials
                    .has_api_auth(self.auth_key(id), scopes)
                    .unwrap_or(false)
                {
                    ConnectorAuthState::Connected
                } else {
                    ConnectorAuthState::Disconnected
                }
            }
        }
    }

    /// Whether this Connector's shared webhook receiver currently holds a signing secret.
    pub(crate) fn webhook_connected(
        &self,
        id: &str,
        credentials: &ConnectorCredentialStore,
    ) -> bool {
        self.webhook_id.is_some() && credentials.has_webhook_secret(id).unwrap_or(false)
    }
}

pub(crate) struct StagedExtension {
    pub(crate) authenticated: bool,
    pub(crate) id: Arc<str>,
    pub(crate) installed: InstalledExtension,
    pub(crate) snapshot_created: bool,
}

#[derive(Default)]
pub(crate) struct ResolvedExtensions {
    pub(crate) skill_roots: Vec<PathBuf>,
    pub(crate) plugins: Vec<ResolvedPlugin>,
    pub(crate) connectors: Vec<ResolvedConnector>,
}

pub(crate) struct ResolvedConnector {
    pub(crate) auth_key: Arc<str>,
    pub(crate) mcp_url: Arc<str>,
    pub(crate) auth: Arc<ConnectorAuthSpec>,
    pub(crate) tools: Arc<[DiscoveredMcpTool]>,
}

impl ResolvedExtensions {
    /// Builds host-executed `Tool` adapters for every connected remote MCP tool permitted by `policy`.
    pub(crate) fn remote_tools(
        &self,
        credentials: &Arc<ConnectorCredentialStore>,
        policy: ConnectorWritePolicy,
    ) -> (usize, Vec<Arc<dyn Tool>>) {
        let mut active_connectors = 0usize;
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        for connector in &self.connectors {
            let mut added = 0usize;
            for discovered in connector.tools.iter() {
                if policy == ConnectorWritePolicy::ReadOnly && !discovered.read_only {
                    continue;
                }
                let tool = RemoteMcpTool::build(
                    discovered,
                    Arc::clone(&connector.mcp_url),
                    Arc::clone(&connector.auth),
                    Arc::clone(&connector.auth_key),
                    Arc::clone(credentials),
                    policy,
                );
                tools.push(Arc::new(tool));
                added += 1;
            }
            if added > 0 {
                active_connectors += 1;
            }
        }
        (active_connectors, tools)
    }
}

pub(crate) struct ResolvedPlugin {
    pub(crate) id: Arc<str>,
    pub(crate) digest: Arc<str>,
    pub(crate) root: PathBuf,
    pub(crate) hooks_trusted: bool,
}

impl ResolvedPlugin {
    pub(crate) fn activation(
        &self,
        gateway: &Arc<Mutex<GatewayConfig>>,
    ) -> (PathBuf, Option<CommandAuthorization>) {
        let authorization = self.hooks_trusted.then(|| {
            // Each chat's hook authorization owns the plugin identity it checks.
            let gateway = Arc::clone(gateway);
            let id = Arc::clone(&self.id);
            let digest = Arc::clone(&self.digest);
            Arc::new(move |launch: &mut dyn FnMut() -> mobius::Result<()>| {
                let Ok(config) = gateway.lock() else {
                    return Ok(());
                };
                if config
                    .installed_extensions
                    .get(&id)
                    .is_some_and(|installed| {
                        installed.digest == digest
                            && installed.trusted_hook_digest.as_ref() == Some(&digest)
                    })
                {
                    launch()?;
                }
                Ok(())
            }) as CommandAuthorization
        });
        (self.root.clone(), authorization) // rules-allow: the prepared Bot keeps its plugin root for later chats
    }
}

#[derive(Clone)]
pub(crate) struct ExtensionStore {
    root: PathBuf,
}

impl ExtensionStore {
    pub(crate) fn new(store: &ConfigStore) -> Self {
        Self {
            root: store.extensions_path(),
        }
    }

    pub(crate) async fn stage(
        &self,
        url: &str,
        reference: Option<&str>,
        subdirectory: Option<&str>,
    ) -> Result<StagedExtension> {
        let (source, authorization) = ExtensionSource::parse(url, reference, subdirectory)?;
        prepare_private_directory(&self.root)?;
        let staging = tempfile::Builder::new()
            .prefix("stage-")
            .tempdir_in(&self.root)?;
        let checkout = staging.path().join("checkout");
        clone_source(&source, authorization.as_ref(), &checkout).await?;
        let revision = git_revision(&checkout).await?;
        let selected = confined_checkout_path(&checkout, source.subdirectory.as_deref())?;
        let package = staging.path().join("package");
        tokio::task::spawn_blocking(move || export_package(&selected, &package))
            .await
            .map_err(|error| Error::Internal(format!("extension export failed: {error}")))??;
        let package = staging.path().join("package");
        let inspected = inspect_package(&package)?;
        let kind = inspected.kind.into();
        let id = extension_id(kind, &inspected.name);
        let (digest, created) = self.commit_snapshot(&package)?;
        let mcp_url = inspected
            .mcp_servers
            .first()
            .map(|server| Arc::<str>::from(server.url.as_str()));
        let auth = Arc::new(if mcp_url.is_some() {
            ConnectorAuthSpec::Oauth2 {
                group: None,
                client_mode: crate::wire::ConnectorOauthClientMode::Dcr,
                client_id: None,
                authorization_url: None,
                token_url: None,
                scopes: Vec::new(),
                extra_params: BTreeMap::new(),
                setup_url: None,
                setup_instructions: None,
            }
        } else {
            ConnectorAuthSpec::None
        });
        Ok(StagedExtension {
            authenticated: authorization.is_some(),
            id: id.into(),
            installed: InstalledExtension {
                kind,
                name: inspected.name.into(),
                label: None,
                description: inspected.description.into(),
                symbol: None,
                icon_url: None,
                version: inspected.version.map(Into::into),
                source: Some(source),
                resolved_revision: revision.into(),
                digest: digest.into(),
                skills: inspected.skills.into(),
                hooks: inspected.hooks.into_iter().map(Into::into).collect(),
                trusted_hook_digest: None,
                mcp_url,
                auth,
                discovered_tools: Arc::from([]),
                trigger: None,
                webhook_provision: None,
                recipe: None,
                webhook_id: None,
            },
            snapshot_created: created,
        })
    }

    /// Validates and stages a declarative remote Connector (MCP, OAuth/Bearer, inline skills, automations).
    pub(crate) fn stage_connector(&self, spec: ConnectorSpec) -> Result<StagedExtension> {
        validate_connector_spec(&spec)?;
        let id: Arc<str> = extension_id(ExtensionKind::Connector, &spec.name).into();
        let mut skill_names = Vec::new();
        let (digest, snapshot_created) = if spec.skills.is_empty() {
            (Arc::<str>::from(""), false)
        } else {
            prepare_private_directory(&self.root)?;
            let staging = tempfile::Builder::new()
                .prefix("stage-conn-")
                .tempdir_in(&self.root)?;
            let package = staging.path().join("package");
            fs::create_dir(&package)?;
            let skills_root = package.join("skills");
            fs::create_dir(&skills_root)?;
            for skill in &spec.skills {
                let dir = skills_root.join(&skill.name);
                fs::create_dir(&dir)?;
                let content = format!(
                    "---\nname: {}\ndescription: {}\n---\n{}\n",
                    skill.name, skill.description, skill.body
                );
                fs::write(dir.join("SKILL.md"), content)?;
                skill_names.push(format!("{}:{}", spec.name, skill.name));
            }
            let (digest, created) = self.commit_snapshot(&package)?;
            (Arc::<str>::from(digest), created)
        };
        let webhook_id = spec
            .trigger
            .as_ref()
            .filter(|preset| preset.config.is_some())
            .map(|_| Arc::<str>::from(Uuid::new_v4().to_string()));
        Ok(StagedExtension {
            authenticated: false,
            id,
            installed: InstalledExtension {
                kind: ExtensionKind::Connector,
                name: spec.name.into(),
                label: spec.label,
                description: spec.description.into(),
                symbol: spec.symbol.map(Arc::new),
                icon_url: spec.icon_url,
                version: None,
                source: None,
                resolved_revision: "".into(),
                digest,
                skills: skill_names.into(),
                hooks: Arc::from([]),
                trusted_hook_digest: None,
                mcp_url: spec.mcp_url,
                auth: Arc::new(spec.auth),
                discovered_tools: Arc::from([]),
                trigger: spec.trigger.map(Arc::new),
                webhook_provision: spec.webhook_provision,
                recipe: spec.recipe.map(Arc::new),
                webhook_id,
            },
            snapshot_created,
        })
    }

    pub(crate) fn resolve(
        &self,
        config: &GatewayConfig,
        ids: &BTreeSet<String>,
        credentials: &ConnectorCredentialStore,
    ) -> Result<ResolvedExtensions> {
        let mut resolved = ResolvedExtensions::default();
        for id in ids {
            let (id, installed) = config
                .installed_extensions
                .get_key_value(id.as_str())
                .ok_or_else(|| {
                    Error::Invalid(format!("selected extension `{id}` is not installed"))
                })?;
            match installed.kind {
                ExtensionKind::Skill => {
                    let package = self.snapshot_root(&installed.digest);
                    resolved.skill_roots.push(
                        package
                            .parent()
                            .ok_or_else(|| Error::Internal("skill snapshot has no parent".into()))?
                            .to_path_buf(),
                    );
                }
                ExtensionKind::Plugin => {
                    let package = self.snapshot_root(&installed.digest);
                    resolved.plugins.push(ResolvedPlugin {
                        id: Arc::clone(id),
                        digest: Arc::clone(&installed.digest),
                        root: package,
                        hooks_trusted: installed.hooks_trusted(),
                    });
                }
                ExtensionKind::Connector => {
                    if !installed.digest.is_empty() {
                        let skills_dir = self.snapshot_root(&installed.digest).join("skills");
                        if skills_dir.is_dir() {
                            resolved.skill_roots.push(skills_dir);
                        }
                    }
                }
            }
            if let Some(mcp_url) = installed.mcp_url.as_ref()
                && !installed.discovered_tools.is_empty()
                && installed.auth_state(id, credentials) != ConnectorAuthState::Disconnected
            {
                resolved.connectors.push(ResolvedConnector {
                    auth_key: Arc::from(installed.auth_key(id)),
                    mcp_url: Arc::clone(mcp_url),
                    auth: Arc::clone(&installed.auth),
                    tools: Arc::clone(&installed.discovered_tools),
                });
            }
        }
        Ok(resolved)
    }

    pub(crate) fn verify_installed_snapshots(&self, config: &GatewayConfig) -> Result<()> {
        for (id, installed) in &config.installed_extensions {
            if installed.digest.is_empty() {
                continue;
            }
            let package = self.snapshot_root(&installed.digest);
            verify_snapshot(&package, &installed.digest)?;
            if installed.kind != ExtensionKind::Connector {
                verify_installed_metadata(id, installed, &package)?;
            }
        }
        Ok(())
    }

    pub(crate) fn remove_snapshot(&self, digest: &str) -> Result<()> {
        if !valid_digest(digest) {
            return Err(Error::Internal(
                "extension snapshot digest is invalid".into(),
            ));
        }
        let snapshots = self.root.join("snapshots");
        let directory = self.snapshot_directory(digest);
        for path in [&self.root, &snapshots, &directory] {
            match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    return Err(Error::Internal(format!(
                        "extension store path is not a regular directory: {}",
                        path.display()
                    )));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
        set_tree_read_only(&directory, false)?;
        fs::remove_dir_all(directory)?;
        Ok(())
    }

    pub(crate) fn prune(&self, config: &GatewayConfig) -> Result<()> {
        let snapshots = self.root.join("snapshots");
        let metadata = match fs::symlink_metadata(&snapshots) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(Error::Internal(
                "extension snapshot store is not a regular directory".into(),
            ));
        }
        let retained = config
            .installed_extensions
            .values()
            .map(|extension| &*extension.digest)
            .collect::<BTreeSet<_>>();
        for entry in fs::read_dir(snapshots)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(digest) = name.to_str() else {
                continue;
            };
            if valid_digest(digest) && !retained.contains(digest) {
                self.remove_snapshot(digest)?;
            }
        }
        Ok(())
    }

    fn snapshot_root(&self, digest: &str) -> PathBuf {
        self.snapshot_directory(digest).join("package")
    }

    fn snapshot_directory(&self, digest: &str) -> PathBuf {
        self.root.join("snapshots").join(digest)
    }

    /// Moves `package` into the frozen snapshot named by its digest, or verifies the one
    /// already there; reports the digest and whether this call created the snapshot.
    fn commit_snapshot(&self, package: &Path) -> Result<(String, bool)> {
        let digest = tree_digest(package)?;
        let snapshot = self.snapshot_root(&digest);
        let parent = snapshot
            .parent()
            .ok_or_else(|| Error::Internal("extension snapshot has no parent directory".into()))?;
        let created = !snapshot.exists();
        if created {
            fs::create_dir_all(parent)?;
            fs::rename(package, &snapshot)?;
        } else {
            verify_snapshot(&snapshot, &digest)?;
        }
        if let Err(error) = set_tree_read_only(parent, true) {
            if created {
                if let Err(cleanup) = set_tree_read_only(parent, false) {
                    tracing::warn!(path = %parent.display(), %cleanup, "failed to unfreeze the unfinished extension snapshot");
                }
                if let Err(cleanup) = fs::remove_dir_all(parent) {
                    tracing::warn!(path = %parent.display(), %cleanup, "failed to remove the unfinished extension snapshot");
                }
            }
            return Err(error);
        }
        Ok((digest, created))
    }

    #[cfg(test)]
    pub(crate) fn commit_test_snapshot(&self, package: &Path) -> Result<String> {
        prepare_private_directory(&self.root)?;
        Ok(self.commit_snapshot(package)?.0)
    }
}

impl ExtensionSource {
    fn parse(
        url: &str,
        reference: Option<&str>,
        subdirectory: Option<&str>,
    ) -> Result<(Self, Option<hyper::header::HeaderValue>)> {
        if url.len() > MAX_EXTENSION_SOURCE_BYTES {
            return Err(Error::Invalid("extension URL is too long".into()));
        }
        let mut url = Url::parse(url.trim())
            .map_err(|error| Error::Invalid(format!("invalid extension URL: {error}")))?;
        let mut reference = reference
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let mut subdirectory = subdirectory
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if url.host_str() == Some("github.com") {
            let segments = url
                .path_segments()
                .map_or_default(std::iter::Iterator::collect::<Vec<_>>);
            if let [owner, repository, "tree", branch, rest @ ..] = segments.as_slice() {
                if reference.is_some() || subdirectory.is_some() {
                    return Err(Error::Invalid(
                        "a GitHub tree URL cannot be combined with ref or subdirectory fields"
                            .into(),
                    ));
                }
                reference = Some((*branch).into());
                let path = format!("/{owner}/{repository}");
                if !rest.is_empty() {
                    subdirectory = Some(rest.join("/"));
                }
                url.set_path(&path);
            }
        }
        if url.scheme() != "https" {
            return Err(Error::Invalid(
                "extension checkouts require a PQ-capable HTTPS Git origin".into(),
            ));
        }
        let authorization = git_https::take_authorization(&mut url)?;
        let source = Self {
            url: url.as_str().trim_end_matches('/').into(),
            reference: reference.map(Into::into),
            subdirectory: subdirectory.map(Into::into),
        };
        source.validate_metadata(&url)?;
        Ok((source, authorization))
    }

    fn validate_metadata(&self, parsed: &Url) -> Result<()> {
        if self.url.len() > MAX_EXTENSION_SOURCE_BYTES || self.url.trim() != &*self.url {
            return Err(Error::Invalid("extension URL is invalid".into()));
        }
        // Historic SSH origins identify installed snapshots. Every checkout still goes through
        // parse(), which requires HTTPS before staging or updating an extension.
        let valid_origin = match parsed.scheme() {
            "https" => parsed.username().is_empty(),
            "ssh" => {
                !parsed.username().starts_with('-')
                    && parsed.username().bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
                    })
            }
            _ => false,
        };
        if !valid_origin
            || parsed.host_str().is_none_or(|host| host.starts_with('-'))
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(Error::Invalid(
                "invalid stored extension origin or credentials, query, or fragment".into(),
            ));
        }
        if self.reference.as_ref().is_some_and(|reference| {
            reference.is_empty()
                || reference.len() > MAX_REFERENCE_BYTES
                || reference.starts_with('-')
                || reference.chars().any(char::is_whitespace)
        }) {
            return Err(Error::Invalid("extension Git ref is invalid".into()));
        }
        if let Some(path) = self.subdirectory.as_deref() {
            validate_relative_path(path)?;
        }
        Ok(())
    }
}

pub(crate) fn records(
    config: &GatewayConfig,
    credentials: &ConnectorCredentialStore,
) -> Vec<ExtensionRecord> {
    config
        .installed_extensions
        .iter()
        .map(|(id, installed)| {
            let source = installed
                .source
                .as_ref()
                .map(|src| Arc::clone(&src.url))
                .or_else(|| installed.mcp_url.as_ref().map(Arc::clone))
                .unwrap_or_else(|| Arc::from("connector"));
            let tools: Arc<[crate::wire::ExtensionToolRecord]> = installed
                .discovered_tools
                .iter()
                .map(DiscoveredMcpTool::to_record)
                .collect();
            let webhook_path = installed
                .webhook_id
                .as_ref()
                .map(|wid| Arc::<str>::from(format!("/hooks/{wid}")));
            ExtensionRecord {
                id: Arc::clone(id),
                capability: Cow::Borrowed(MANIFEST.id),
                kind: installed.kind,
                name: Arc::clone(&installed.name),
                label: installed.label.as_ref().map(Arc::clone),
                description: Arc::clone(&installed.description),
                symbol: installed.symbol.as_ref().map(Arc::clone),
                icon_url: installed.icon_url.as_ref().map(Arc::clone),
                version: installed.version.as_ref().map(Arc::clone),
                source,
                reference: installed
                    .source
                    .as_ref()
                    .and_then(|src| src.reference.as_ref().map(Arc::clone)),
                subdirectory: installed
                    .source
                    .as_ref()
                    .and_then(|src| src.subdirectory.as_ref().map(Arc::clone)),
                resolved_revision: Arc::clone(&installed.resolved_revision),
                digest: Arc::clone(&installed.digest),
                skills: Arc::clone(&installed.skills),
                hooks: Arc::clone(&installed.hooks),
                hooks_trusted: installed.hooks_trusted(),
                mcp_url: installed.mcp_url.as_ref().map(Arc::clone),
                auth: Arc::clone(&installed.auth),
                auth_state: installed.auth_state(id, credentials),
                tools,
                webhook_path,
                webhook_connected: installed.webhook_connected(id, credentials),
                trigger: installed.trigger.as_ref().map(Arc::clone),
                recipe: installed.recipe.as_ref().map(Arc::clone),
            }
        })
        .collect()
}

pub(crate) fn validate_ids(ids: &BTreeSet<String>) -> Result<()> {
    if ids.len() > MAX_EXTENSIONS {
        return Err(Error::Invalid(format!(
            "an agent may activate at most {MAX_EXTENSIONS} extensions"
        )));
    }
    for id in ids {
        let Some((kind, name)) = id.split_once(':') else {
            return Err(Error::Invalid(format!("invalid extension ID `{id}`")));
        };
        if ![
            ExtensionKind::Skill,
            ExtensionKind::Plugin,
            ExtensionKind::Connector,
        ]
        .iter()
        .any(|known| known.as_str() == kind)
            || !valid_package_name(name)
        {
            return Err(Error::Invalid(format!("invalid extension ID `{id}`")));
        }
    }
    Ok(())
}

pub(crate) fn validate_installed(installed: &BTreeMap<Arc<str>, InstalledExtension>) -> Result<()> {
    if installed.len() > MAX_EXTENSIONS {
        return Err(Error::Internal(format!(
            "installed extension count exceeds {MAX_EXTENSIONS}"
        )));
    }
    let mut digests = BTreeSet::new();
    for (id, extension) in installed {
        if **id != *extension_id(extension.kind, &extension.name)
            || !valid_package_name(&extension.name)
        {
            return Err(Error::Internal(format!(
                "invalid installed extension ID `{id}`"
            )));
        }
        if let Some(source) = extension.source.as_ref() {
            let url = Url::parse(&source.url).map_err(|error| {
                Error::Invalid(format!("invalid stored extension URL: {error}"))
            })?;
            source.validate_metadata(&url)?;
            if !valid_digest(&extension.digest)
                || !valid_revision(&extension.resolved_revision)
                || extension
                    .trusted_hook_digest
                    .as_ref()
                    .is_some_and(|digest| digest != &extension.digest)
            {
                return Err(Error::Internal(format!(
                    "extension `{id}` has invalid snapshot metadata"
                )));
            }
            if !digests.insert(&extension.digest) {
                return Err(Error::Internal(format!(
                    "extension `{id}` reuses another extension snapshot"
                )));
            }
        } else if extension.kind == ExtensionKind::Connector {
            if let Some(mcp_url) = extension.mcp_url.as_deref() {
                http::validate_remote_url(mcp_url, false)?;
            }
            if !extension.digest.is_empty() && !valid_digest(&extension.digest) {
                return Err(Error::Internal(format!(
                    "connector `{id}` has an invalid skill snapshot digest"
                )));
            }
        } else {
            return Err(Error::Internal(format!(
                "extension `{id}` is missing its Git source"
            )));
        }
    }
    Ok(())
}

fn validate_connector_spec(spec: &ConnectorSpec) -> Result<()> {
    if !valid_package_name(&spec.name) {
        return Err(Error::Invalid(format!(
            "connector name `{}` must be lowercase kebab-case",
            spec.name
        )));
    }
    if spec.description.len() > 2_048 {
        return Err(Error::Invalid("connector description is too long".into()));
    }
    if let Some(url) = spec.mcp_url.as_deref() {
        http::validate_remote_url(url, false)?;
    }
    if let Some(icon) = spec.icon_url.as_deref() {
        http::validate_remote_url(icon, true)?;
    }
    match &spec.auth {
        ConnectorAuthSpec::None => {}
        ConnectorAuthSpec::Oauth2 {
            group,
            authorization_url,
            token_url,
            setup_url,
            scopes,
            extra_params,
            ..
        } => {
            if let Some(group) = group.as_deref()
                && !valid_package_name(group)
            {
                return Err(Error::Invalid(format!(
                    "invalid OAuth auth group `{group}`"
                )));
            }
            if let Some(url) = authorization_url.as_deref() {
                http::validate_remote_url(url, false)?;
            }
            if let Some(url) = token_url.as_deref() {
                http::validate_remote_url(url, false)?;
            }
            if let Some(url) = setup_url.as_deref() {
                http::validate_remote_url(url, true)?;
            }
            if scopes.len() > 32 || extra_params.len() > 16 {
                return Err(Error::Invalid("too many OAuth scopes or parameters".into()));
            }
        }
        ConnectorAuthSpec::Bearer { setup_url, .. } => {
            if let Some(url) = setup_url.as_deref() {
                http::validate_remote_url(url, true)?;
            }
        }
    }
    if let Some(provision) = spec.webhook_provision.as_ref() {
        http::validate_remote_url(&provision.create_url, false)?;
        if let Some(delete) = provision.delete_url.as_deref() {
            let sample = delete.replace("{id}", "sample");
            http::validate_remote_url(&sample, false)?;
        }
    }
    if let Some(trigger) = spec.trigger.as_ref()
        && let Some(config) = trigger.config.as_ref()
        && !crate::server::valid_receiver(config)
    {
        return Err(Error::Invalid(
            "connector webhook receiver configuration is invalid".into(),
        ));
    }
    if spec.skills.len() > 16 {
        return Err(Error::Invalid(
            "connector declares too many inline skills".into(),
        ));
    }
    for skill in &spec.skills {
        if !valid_package_name(&skill.name)
            || skill.description.len() > 512
            || skill.body.len() > 36_000
        {
            return Err(Error::Invalid(format!(
                "connector skill `{}` is invalid or exceeds size limits",
                skill.name
            )));
        }
    }
    if spec.mcp_url.is_none() && spec.skills.is_empty() && spec.trigger.is_none() {
        return Err(Error::Invalid(
            "connector must declare an MCP endpoint, skills, or a trigger".into(),
        ));
    }
    Ok(())
}

fn slice_is_empty<T>(items: &[T]) -> bool {
    items.is_empty()
}

fn extension_id(kind: ExtensionKind, name: &str) -> String {
    format!("{}:{name}", kind.as_str())
}

impl From<ExtensionPackageKind> for ExtensionKind {
    fn from(kind: ExtensionPackageKind) -> Self {
        match kind {
            ExtensionPackageKind::Skill => Self::Skill,
            ExtensionPackageKind::Plugin => Self::Plugin,
        }
    }
}

impl From<ExtensionHook> for ExtensionHookRecord {
    fn from(hook: ExtensionHook) -> Self {
        Self {
            event: hook.event,
            matcher: hook.matcher,
            command: hook.command,
            timeout_seconds: hook.timeout_seconds,
        }
    }
}

fn valid_digest(value: &str) -> bool {
    lowercase_hex(value, &[64])
}

fn valid_revision(value: &str) -> bool {
    lowercase_hex(value, &[40, 64])
}

fn lowercase_hex(value: &str, lengths: &[usize]) -> bool {
    lengths.contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

async fn clone_source(
    source: &ExtensionSource,
    authorization: Option<&hyper::header::HeaderValue>,
    checkout: &Path,
) -> Result<()> {
    let origin = Url::parse(&source.url).map_err(|error| Error::Invalid(error.to_string()))?;
    // Git retains ownership of pack negotiation and checkout. Its sole network route
    // is a short-lived local HTTP proxy scoped to this origin and repository.
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let authority = format!("{}.invalid", uuid::Uuid::new_v4());
    let mut command = git_command();
    command
        .arg("-c")
        .arg(format!("http.proxy=http://{}", listener.local_addr()?));
    command.args([
        "-c",
        "http.followRedirects=initial",
        "-c",
        "http.version=HTTP/1.1",
        "clone",
        "--quiet",
        "--depth",
        "1",
        "--no-tags",
    ]);
    if let Some(reference) = &source.reference {
        command.arg("--branch").arg(&**reference);
    }
    command
        .arg("--")
        .arg(format!("http://{authority}/0"))
        .arg(checkout);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let status = tokio::time::timeout(GIT_TIMEOUT, async {
        tokio::select! {
            status = command.status() => Ok(status?),
            failure = git_https::serve(listener, &authority, &origin, authorization) => Err(failure),
        }
    })
    .await
    .map_err(|error| Error::Internal(format!("extension Git clone timed out: {error}")))??;
    if !status.success() {
        return Err(Error::Invalid("extension Git clone failed".into()));
    }
    Ok(())
}

async fn git_revision(checkout: &Path) -> Result<String> {
    let mut command = git_command();
    command
        .current_dir(checkout)
        .args(["rev-parse", "--verify", "HEAD"])
        .stderr(Stdio::null());
    let output = tokio::time::timeout(GIT_TIMEOUT, command.output())
        .await
        .map_err(|error| {
            Error::Internal(format!("extension Git revision lookup timed out: {error}"))
        })??;
    let revision = String::from_utf8(output.stdout).map_err(|error| {
        Error::Internal(format!("extension Git revision is not UTF-8: {error}"))
    })?;
    let revision = revision.trim().to_owned();
    if !output.status.success() || !valid_revision(&revision) {
        return Err(Error::Internal("extension Git revision is invalid".into()));
    }
    Ok(revision)
}

fn git_command() -> Command {
    let mut command = Command::from(crate::git::command(crate::git::Environment::Isolated));
    command
        .kill_on_drop(true)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .arg("-c")
        .arg("core.hooksPath=/dev/null")
        .arg("-c")
        .arg("credential.helper=")
        .env("GIT_ALLOW_PROTOCOL", "http");
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
}

fn confined_checkout_path(checkout: &Path, subdirectory: Option<&str>) -> Result<PathBuf> {
    let checkout = fs::canonicalize(checkout)?;
    let Some(subdirectory) = subdirectory else {
        return Ok(checkout);
    };
    validate_relative_path(subdirectory)?;
    // Keep the canonical confinement root while walking and validating the candidate path.
    let mut path = checkout.clone(); // rules-allow: the canonical root stays for the final confinement check
    for component in Path::new(subdirectory).components() {
        let Component::Normal(component) = component else {
            return Err(Error::Invalid("extension subdirectory is invalid".into()));
        };
        path.push(component);
        if fs::symlink_metadata(&path)?.file_type().is_symlink() {
            return Err(Error::Invalid(
                "extension subdirectory contains a symlink".into(),
            ));
        }
    }
    let path = fs::canonicalize(path)?;
    if !path.is_dir() || !path.starts_with(&checkout) {
        return Err(Error::Invalid(
            "extension subdirectory escapes its checkout".into(),
        ));
    }
    Ok(path)
}

fn validate_relative_path(value: &str) -> Result<()> {
    let path = Path::new(value);
    if value.is_empty()
        || value.trim() != value
        || value.len() > MAX_SUBDIRECTORY_BYTES
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(Error::Invalid(
            "extension subdirectory must be a bounded relative path".into(),
        ));
    }
    Ok(())
}

fn export_package(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir(destination)?;
    let mut files = 0;
    let mut bytes = 0;
    PackageTree::Export(destination).walk(source, Path::new(""), &mut files, &mut bytes)
}

fn tree_digest(root: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    let mut files = 0;
    let mut bytes = 0;
    PackageTree::Digest(&mut hash).walk(root, Path::new(""), &mut files, &mut bytes)?;
    Ok(crate::hex_lower(&hash.finalize()))
}

enum PackageTree<'a> {
    Export(&'a Path),
    Digest(&'a mut Sha256),
}

impl PackageTree<'_> {
    fn walk(
        &mut self,
        directory: &Path,
        relative: &Path,
        files: &mut usize,
        bytes: &mut u64,
    ) -> Result<()> {
        let mut entries = fs::read_dir(directory)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let name = entry.file_name();
            if matches!(self, Self::Export(_)) && relative.as_os_str().is_empty() && name == ".git"
            {
                continue;
            }
            let child = relative.join(name);
            let text = child
                .to_str()
                .ok_or_else(|| Error::Invalid("extension paths must be UTF-8".into()))?;
            if text.len() > MAX_PATH_BYTES {
                return Err(Error::Invalid("extension path is too long".into()));
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.is_file() {
                *files += 1;
                *bytes = bytes.saturating_add(metadata.len());
                if *files > MAX_PACKAGE_FILES || *bytes > MAX_PACKAGE_BYTES {
                    return Err(Error::Invalid("extension package is too large".into()));
                }
            } else if !metadata.is_dir() {
                return Err(match self {
                    Self::Export(_) => Error::Invalid(format!(
                        "extension package contains unsupported entry `{text}`"
                    )),
                    Self::Digest(_) => Error::Internal(format!(
                        "extension snapshot contains unsupported entry `{text}`"
                    )),
                });
            }
            match self {
                Self::Export(root) => {
                    let destination = root.join(&child);
                    if metadata.is_dir() {
                        fs::create_dir(destination)?;
                    } else {
                        fs::copy(&path, &destination)?;
                        preserve_executable(&metadata, &destination)?;
                    }
                }
                Self::Digest(hash) => {
                    hash.update(if metadata.is_dir() { b"d" } else { b"f" });
                    hash.update((text.len() as u64).to_le_bytes());
                    hash.update(text.as_bytes());
                    if metadata.is_file() {
                        hash.update([u8::from(is_executable(&metadata))]);
                        hash.update(metadata.len().to_le_bytes());
                        std::io::copy(&mut fs::File::open(&path)?, &mut crate::HashWriter(hash))?;
                    }
                }
            }
            if metadata.is_dir() {
                self.walk(&path, &child, files, bytes)?;
            }
        }
        Ok(())
    }
}

fn verify_installed_metadata(
    id: &str,
    installed: &InstalledExtension,
    package: &Path,
) -> Result<()> {
    let inspected = inspect_package(package)?;
    let kind = inspected.kind.into();
    let hooks = inspected
        .hooks
        .into_iter()
        .map(Into::into)
        .collect::<Vec<_>>();
    if installed.kind != kind
        || *installed.name != *inspected.name
        || *installed.description != *inspected.description
        || installed.version.as_deref() != inspected.version.as_deref()
        || *installed.skills != *inspected.skills
        || *installed.hooks != *hooks
    {
        return Err(Error::Internal(format!(
            "extension `{id}` metadata does not match its snapshot"
        )));
    }
    Ok(())
}

fn verify_snapshot(root: &Path, expected: &str) -> Result<()> {
    let metadata = fs::symlink_metadata(root)
        .map_err(|error| Error::Internal(format!("extension snapshot is unavailable: {error}")))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::Internal(
            "extension snapshot root is not a regular directory".into(),
        ));
    }
    let actual = tree_digest(root)
        .map_err(|error| Error::Internal(format!("extension snapshot is unavailable: {error}")))?;
    if actual != expected {
        return Err(Error::Internal("extension snapshot digest changed".into()));
    }
    Ok(())
}

fn prepare_private_directory(path: &Path) -> Result<()> {
    if path
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err(Error::Internal(
            "extension store root cannot be a symlink".into(),
        ));
    }
    fs::create_dir_all(path)?;
    {
        fs::set_permissions(path, mobius::owner_only::dir())?;
    }
    Ok(())
}

fn preserve_executable(source: &fs::Metadata, destination: &Path) -> Result<()> {
    {
        use std::os::unix::fs::PermissionsExt as _;
        let permissions = if source.permissions().mode() & 0o111 == 0 {
            mobius::owner_only::file()
        } else {
            mobius::owner_only::dir()
        };
        fs::set_permissions(destination, permissions)?;
    }
    Ok(())
}

fn set_tree_read_only(path: &Path, read_only: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() && !metadata.is_file() {
        return Err(Error::Internal(
            "extension snapshot contains an unsupported entry".into(),
        ));
    }
    let executable = metadata.is_dir() || is_executable(&metadata);
    let permissions = match (read_only, executable) {
        (true, true) => fs::Permissions::from_mode(0o500),
        (true, false) => fs::Permissions::from_mode(0o400),
        (false, true) => mobius::owner_only::dir(),
        (false, false) => mobius::owner_only::file(),
    };
    let visit_children = || -> Result<()> {
        if metadata.is_dir() {
            for entry in fs::read_dir(path)? {
                set_tree_read_only(&entry?.path(), read_only)?;
            }
        }
        Ok(())
    };
    // Unlock directories before changing children, and freeze directories last.
    if read_only {
        visit_children()?;
    }
    fs::set_permissions(path, permissions)?;
    if !read_only {
        visit_children()?;
    }
    Ok(())
}

fn is_executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o111 != 0
}

pub(crate) fn extensions_path(state_dir: &Path) -> PathBuf {
    crate::config::resource_directory(state_dir, "-extensions")
}

#[cfg(test)]
mod tests;
