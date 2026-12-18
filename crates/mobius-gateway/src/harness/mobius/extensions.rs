//! Owner-managed extension sources and immutable package snapshots.

mod git_https;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mobius::backend::sandbox::CommandAuthorization;
use mobius::middleware::extensions::{
    ExtensionHook, ExtensionPackageKind, MANIFEST, inspect_package, valid_package_name,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::process::Command;
use url::Url;

use crate::config::{ConfigStore, GatewayConfig};
use crate::wire::{ExtensionHookRecord, ExtensionKind, ExtensionRecord};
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
#[serde(deny_unknown_fields)]
pub(crate) struct ExtensionSource {
    pub(crate) url: Arc<str>,
    pub(crate) reference: Option<Arc<str>>,
    pub(crate) subdirectory: Option<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstalledExtension {
    pub(crate) kind: ExtensionKind,
    pub(crate) name: Arc<str>,
    pub(crate) description: Arc<str>,
    pub(crate) version: Option<Arc<str>>,
    pub(crate) source: ExtensionSource,
    pub(crate) resolved_revision: Arc<str>,
    pub(crate) digest: Arc<str>,
    pub(crate) skills: Arc<[String]>,
    pub(crate) hooks: Arc<[ExtensionHookRecord]>,
    pub(crate) trusted_hook_digest: Option<Arc<str>>,
}

impl InstalledExtension {
    pub(crate) fn replace_snapshot(&mut self, mut staged: Self) {
        staged.trusted_hook_digest = self
            .trusted_hook_digest
            .take()
            .filter(|_| staged.digest == self.digest);
        *self = staged;
    }

    /// Whether the owner trusted this exact snapshot's hooks, or it declares none.
    fn hooks_trusted(&self) -> bool {
        self.hooks.is_empty() || self.trusted_hook_digest.as_ref() == Some(&self.digest)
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
        Ok(StagedExtension {
            authenticated: authorization.is_some(),
            id: id.into(),
            installed: InstalledExtension {
                kind,
                name: inspected.name.into(),
                description: inspected.description.into(),
                version: inspected.version.map(Into::into),
                source,
                resolved_revision: revision.into(),
                digest: digest.into(),
                skills: inspected.skills.into(),
                hooks: inspected.hooks.into_iter().map(Into::into).collect(),
                trusted_hook_digest: None,
            },
            snapshot_created: created,
        })
    }

    pub(crate) fn resolve(
        &self,
        config: &GatewayConfig,
        ids: &BTreeSet<String>,
    ) -> Result<ResolvedExtensions> {
        let mut resolved = ResolvedExtensions::default();
        for id in ids {
            let (id, installed) = config
                .installed_extensions
                .get_key_value(id.as_str())
                .ok_or_else(|| {
                    Error::Invalid(format!("selected extension `{id}` is not installed"))
                })?;
            let package = self.snapshot_root(&installed.digest);
            match installed.kind {
                ExtensionKind::Skill => resolved.skill_roots.push(
                    package
                        .parent()
                        .ok_or_else(|| Error::Internal("skill snapshot has no parent".into()))?
                        .to_path_buf(),
                ),
                ExtensionKind::Plugin => resolved.plugins.push(ResolvedPlugin {
                    id: Arc::clone(id),
                    digest: Arc::clone(&installed.digest),
                    root: package,
                    hooks_trusted: installed.hooks_trusted(),
                }),
            }
        }
        Ok(resolved)
    }

    pub(crate) fn verify_installed_snapshots(&self, config: &GatewayConfig) -> Result<()> {
        for (id, installed) in &config.installed_extensions {
            let package = self.snapshot_root(&installed.digest);
            verify_snapshot(&package, &installed.digest)?;
            verify_installed_metadata(id, installed, &package)?;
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

pub(crate) fn records(config: &GatewayConfig) -> Vec<ExtensionRecord> {
    config
        .installed_extensions
        .iter()
        .map(|(id, installed)| ExtensionRecord {
            id: Arc::clone(id),
            capability: Cow::Borrowed(MANIFEST.id),
            kind: installed.kind,
            name: Arc::clone(&installed.name),
            description: Arc::clone(&installed.description),
            version: installed.version.as_ref().map(Arc::clone),
            source: Arc::clone(&installed.source.url),
            reference: installed.source.reference.as_ref().map(Arc::clone),
            subdirectory: installed.source.subdirectory.as_ref().map(Arc::clone),
            resolved_revision: Arc::clone(&installed.resolved_revision),
            digest: Arc::clone(&installed.digest),
            skills: Arc::clone(&installed.skills),
            hooks: Arc::clone(&installed.hooks),
            hooks_trusted: installed.hooks_trusted(),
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
        if ![ExtensionKind::Skill, ExtensionKind::Plugin]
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
        let url = Url::parse(&extension.source.url)
            .map_err(|error| Error::Invalid(format!("invalid stored extension URL: {error}")))?;
        extension.source.validate_metadata(&url)?;
        if **id != *extension_id(extension.kind, &extension.name)
            || !valid_package_name(&extension.name)
        {
            return Err(Error::Internal(format!(
                "invalid installed extension ID `{id}`"
            )));
        }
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
    }
    Ok(())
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
