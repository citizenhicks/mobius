//! On-demand, owner-installed dependencies for the computer middleware.

mod app_bridge;
pub(crate) mod browser;
pub mod config;
pub(crate) mod desktop;
mod mirror;
pub(crate) mod remote_desktop;

use crate::wire::ServerMessage;

use std::borrow::Cow;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use mobius::backend::model::provider::HttpResponse;
use mobius::backend::sandbox::ProcessGroupGuard;
use mobius::middleware::computer_control::{self, ComputerRuntime};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

use crate::wire::MiddlewareConfig;
use crate::{Error, Result};
pub use config::{BrowserConfig, ComputerConfig, DesktopConfig, RuntimeMode};

const WORKER: &str = include_str!("computer_runtime/worker.cjs");
const DOCUMENTATION_FILE: &str = "computer-control.md";
const DOCUMENTATION: &str = include_str!("computer_runtime/computer-control.md");
const PACKAGE: &str = include_str!("computer_runtime/package.json");
const INSTALLER_NETWORK: &str = include_str!("computer_runtime/installer-network.cjs");
const LOCKFILE: &str = include_str!("computer_runtime/package-lock.json");
const MAX_DOWNLOAD_BYTES: usize = 128 * 1024 * 1024;
const ROOT_SANDBOX_ERROR: &str = "Chromium cannot run as root with its sandbox enabled; run the gateway as a non-root user or explicitly set computer.browser.sandbox = false.";

pub(crate) enum AppUpdate {
    Desktop(Option<ServerMessage>),
    Browser(Option<ServerMessage>),
}

pub(crate) async fn next_app_update(
    desktop: &mut Option<desktop::DesktopConnection>,
    desktop_host_requests: &mut Option<tokio::sync::broadcast::Receiver<mobius::SessionId>>,
    browser: &mut Option<browser::BrowserConnection>,
) -> AppUpdate {
    tokio::select! {
        message = desktop::next_update(desktop, desktop_host_requests) => AppUpdate::Desktop(message),
        message = app_bridge::next_update(browser) => AppUpdate::Browser(message),
    }
}

pub(crate) async fn write_app_update(
    update: AppUpdate,
    desktop: &mut Option<desktop::DesktopConnection>,
    browser: &mut Option<browser::BrowserConnection>,
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> Result<()> {
    match update {
        AppUpdate::Desktop(message) => app_bridge::write_update(desktop, message, writer).await,
        AppUpdate::Browser(message) => app_bridge::write_update(browser, message, writer).await,
    }
}

/// An installed runtime: its directory and the bundle the computer middleware runs.
pub(crate) struct PreparedComputer {
    pub(crate) directory: PathBuf,
    pub(crate) runtime: Arc<ComputerRuntime>,
}

pub(crate) async fn prepare(
    state_dir: &Path,
    settings: &MiddlewareConfig,
    config: &ComputerConfig,
) -> Result<Option<PreparedComputer>> {
    remote_desktop::prepare_private_directories(config)?;
    if !settings.enabled(computer_control::MANIFEST.id) {
        return Ok(None);
    }
    let directory = prepare_desktop(state_dir, config).await?;
    let runtime = Arc::new(ComputerRuntime::new(
        worker_command(&directory, config)?,
        directory.join(DOCUMENTATION_FILE),
    )?);
    Ok(Some(PreparedComputer { directory, runtime }))
}

pub(crate) async fn prepare_desktop(state_dir: &Path, config: &ComputerConfig) -> Result<PathBuf> {
    let override_path = config.directory.as_deref().map(Cow::Borrowed).or_else(|| {
        std::env::var_os("MOBIUS_COMPUTER_RUNTIME").map(|path| Cow::Owned(PathBuf::from(path)))
    });
    let path = override_path.as_deref().map_or_else(
        || Cow::Owned(managed_directory_for(state_dir, config)),
        Cow::Borrowed,
    );
    if config.mode != RuntimeMode::Managed
        || (config.directory.is_none() && override_path.is_some())
    {
        validate(&path, config)?;
        return Ok(fs::canonicalize(path)?);
    }
    install(&path, config).await.map_err(|error| {
        Error::Internal(format!(
            "computer control setup failed: {error}; check the operator computer configuration"
        ))
    })?;
    Ok(fs::canonicalize(path)?)
}

#[cfg(test)]
pub(crate) fn managed_directory(state_dir: &Path) -> PathBuf {
    managed_directory_for(state_dir, &ComputerConfig::default())
}

fn managed_directory_for(state_dir: &Path, config: &ComputerConfig) -> PathBuf {
    let mut hash = Sha256::new();
    for value in [
        config::DEFAULTS_TEXT,
        PACKAGE,
        LOCKFILE,
        WORKER,
        DOCUMENTATION,
    ] {
        hash.update(value.as_bytes());
    }
    // Different dependency layouts must never reuse an install missing bundled Node/Chromium.
    for path in [
        &config.node_executable,
        &config.npm_executable,
        &config.playwright_module,
        &config.browsers_directory,
        &config.browser.executable,
    ] {
        hash.update([u8::from(path.is_some())]);
        if let Some(path) = path {
            hash.update(path.as_os_str().as_encoded_bytes());
        }
        hash.update([0]);
    }
    let revision = crate::hex_lower(&hash.finalize());
    crate::config::resource_directory(state_dir, "-runtimes")
        .join("computer-control")
        .join(revision)
}

async fn install(destination: &Path, config: &ComputerConfig) -> Result<()> {
    tokio::time::timeout(
        Duration::from_secs(config.install_timeout_seconds),
        install_locked(destination, config),
    )
    .await
    .map_err(|elapsed| Error::Internal(format!("runtime installation timed out: {elapsed}")))?
}

async fn install_locked(destination: &Path, config: &ComputerConfig) -> Result<()> {
    if destination.exists() {
        return validate(destination, config);
    }
    let parent = destination
        .parent()
        .ok_or_else(|| Error::Internal("runtime directory has no parent".into()))?;
    fs::create_dir_all(parent)?;
    let lock_path = parent.join("install.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?;
    // A blocking file lock cannot be cancelled and would delay gateway shutdown.
    let _lock = loop {
        match file.try_lock() {
            Ok(()) => break file,
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    };
    if destination.exists() {
        return validate(destination, config);
    }
    let stage = tempfile::Builder::new()
        .prefix(".install-")
        .tempdir_in(parent)?;
    populate(stage.path(), config).await?;
    validate(stage.path(), config)?;
    // Publish only a complete runtime. Interrupted attempts leave no usable partial install.
    fs::rename(stage.path(), destination)?;
    Ok(())
}

fn validate(path: &Path, config: &ComputerConfig) -> Result<()> {
    if !path.is_absolute() {
        return Err(Error::Invalid(
            "computer runtime directory must be absolute".into(),
        ));
    }
    if config.node_executable.is_none() && !path.join("node").is_file() {
        return Err(Error::Internal(format!(
            "computer runtime is missing node in {}",
            path.display()
        )));
    }
    node_executable(path, config)?;
    for file in ["worker.cjs", DOCUMENTATION_FILE] {
        if !path.join(file).is_file() {
            return Err(Error::Internal(format!(
                "computer runtime is missing {file} in {}",
                path.display()
            )));
        }
    }
    let mut worker = Vec::new();
    File::open(path.join("worker.cjs"))?
        .take(128 * 1024)
        .read_to_end(&mut worker)?;
    if worker != WORKER.as_bytes() {
        return Err(Error::Invalid(
            "computer worker does not match this gateway; export its current computer resources"
                .into(),
        ));
    }
    if !playwright_module(path, config)
        .join("package.json")
        .is_file()
    {
        return Err(Error::Internal(
            "computer runtime is missing Playwright".into(),
        ));
    }
    if let Some(executable) = &config.browser.executable {
        config::resolve_executable(executable)?;
    } else if !browsers_directory(path, config).is_dir() {
        return Err(Error::Internal(
            "computer runtime is missing its browser installation".into(),
        ));
    }
    Ok(())
}

async fn install_node(path: &Path, config: &ComputerConfig) -> Result<()> {
    if let Some(node) = &config.node_executable {
        config::resolve_executable(node)?;
        return Ok(());
    }
    let (platform, checksum) =
        config::node_distribution(std::env::consts::OS, std::env::consts::ARCH)?;
    let node_version = config::node_version();
    let archive = path.join("node.tar.gz");
    download(
        &format!(
            "{}/v{node_version}/node-v{node_version}-{platform}.tar.gz",
            config.node_download_base_url.trim_end_matches('/')
        ),
        &archive,
        checksum,
        config,
    )
    .await?;
    let node_directory = path.join("distribution");
    fs::create_dir(&node_directory)?;
    let mut extract = Command::new(config::resolve_executable(Path::new(
        config.tar_executable.as_ref(),
    ))?);
    extract
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(&node_directory)
        .args(["--strip-components", "1"]);
    run(extract, path, config, None).await?;
    fs::remove_file(archive)?;
    fs::hard_link(node_directory.join("bin/node"), path.join("node"))?;
    Ok(())
}

/// Export the gateway-owned worker, documentation, and pinned package manifests.
/// Operators can install Playwright themselves and select system Node/Chromium.
///
/// # Errors
/// Returns an error if the destination is not absolute or a resource cannot be written.
pub fn export_resources(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        return Err(Error::Invalid(
            "computer resource destination must be absolute".into(),
        ));
    }
    fs::create_dir_all(path)?;
    for (name, content) in [
        ("worker.cjs", WORKER),
        (DOCUMENTATION_FILE, DOCUMENTATION),
        ("package.json", PACKAGE),
        ("package-lock.json", LOCKFILE),
        ("LICENSE", include_str!("../LICENSE")),
        ("NOTICE", include_str!("../NOTICE")),
    ] {
        fs::write(path.join(name), content)?;
    }
    let config = ComputerConfig::default();
    let mut options = worker_options(path, &config)?;
    options.playwright_module = Cow::Borrowed(Path::new("playwright"));
    options.browsers_directory = Cow::Borrowed(Path::new("browsers"));
    fs::write(
        path.join("browser.json"),
        serde_json::to_vec_pretty(&options)?,
    )?;
    Ok(())
}

async fn populate(path: &Path, config: &ComputerConfig) -> Result<()> {
    config
        .browser
        .validate_root_sandbox(nix::unistd::geteuid().is_root())?;
    install_node(path, config).await?;
    export_resources(path)?;
    let guard = path.join(".installer-network.cjs");
    fs::write(&guard, INSTALLER_NETWORK)?;
    if config.playwright_module.is_none() {
        let mut npm = npm_command(path, config)?;
        npm.args(["ci", "--ignore-scripts", "--no-fund", "--no-audit"]);
        run(
            npm,
            path,
            config,
            Some(&mirror::Mirror::open(config, mirror::InstallerKind::Npm).await?),
        )
        .await?;
        fs::write(path.join("package-lock.json"), LOCKFILE)?;
    }
    if config.browser.executable.is_none() {
        let mut browser = Command::new(node_executable(path, config)?);
        browser
            .arg(playwright_module(path, config).join("cli.js"))
            .args(["install", "chromium"]);
        run(
            browser,
            path,
            config,
            Some(&mirror::Mirror::open(config, mirror::InstallerKind::Browser).await?),
        )
        .await?;
    }
    fs::remove_file(guard)?;
    let mut verify = Command::new(node_executable(path, config)?);
    verify.args(["-e", "(async()=>{const o=JSON.parse(process.argv[1]); const {chromium}=require(o.playwright_module); const b=await chromium.launch({headless:true,chromiumSandbox:o.sandbox,args:o.arguments,...(o.executable?{executablePath:o.executable}:{})}); await b.close()})().catch(e=>{console.error(e.message);process.exitCode=1})"])
        .arg(serde_json::to_string(&worker_options(path, config)?)?);
    run(verify, path, config, None).await?;
    fs::remove_dir_all(path.join(".home"))?;
    fs::remove_dir_all(path.join(".tmp"))?;
    fs::remove_file(path.join("install.log"))?;
    Ok(())
}

fn npm_command(path: &Path, config: &ComputerConfig) -> Result<Command> {
    if config.node_executable.is_some() || config.npm_executable.is_some() {
        let npm = config
            .npm_executable
            .as_deref()
            .unwrap_or_else(|| Path::new("npm"));
        return Ok(Command::new(config::resolve_executable(npm)?));
    }
    let mut command = Command::new(node_executable(path, config)?);
    command.arg(path.join("distribution/lib/node_modules/npm/bin/npm-cli.js"));
    Ok(command)
}

pub(crate) fn node_executable(path: &Path, config: &ComputerConfig) -> Result<PathBuf> {
    match config.node_executable.as_deref() {
        Some(executable) => config::resolve_executable(executable),
        None => config::resolve_executable(&path.join("node")),
    }
}

fn playwright_module<'a>(path: &Path, config: &'a ComputerConfig) -> Cow<'a, Path> {
    config.playwright_module.as_deref().map_or_else(
        || Cow::Owned(path.join("node_modules/playwright")),
        Cow::Borrowed,
    )
}

pub(crate) fn browsers_directory<'a>(path: &Path, config: &'a ComputerConfig) -> Cow<'a, Path> {
    config
        .browsers_directory
        .as_deref()
        .map_or_else(|| Cow::Owned(path.join("browsers")), Cow::Borrowed)
}

#[derive(serde::Serialize)]
struct WorkerOptions<'a> {
    executable: Option<PathBuf>,
    sandbox: bool,
    arguments: Vec<&'a str>,
    viewport: [u32; 2],
    image_presentation: mobius::backend::session_files::ImagePresentation,
    start_page: &'a str,
    playwright_module: Cow<'a, Path>,
    browsers_directory: Cow<'a, Path>,
    root_sandbox_error: &'static str,
}

fn worker_options<'a>(path: &Path, config: &'a ComputerConfig) -> Result<WorkerOptions<'a>> {
    Ok(WorkerOptions {
        executable: config
            .browser
            .executable
            .as_deref()
            .map(config::resolve_executable)
            .transpose()?,
        sandbox: config.browser.sandbox,
        arguments: config.browser.launch_arguments().collect(),
        viewport: config.browser.viewport,
        image_presentation: mobius::backend::session_files::ImagePresentation::default(),
        start_page: &config.browser.start_page,
        playwright_module: playwright_module(path, config),
        browsers_directory: browsers_directory(path, config),
        root_sandbox_error: ROOT_SANDBOX_ERROR,
    })
}

pub(crate) fn worker_command(
    path: &Path,
    config: &ComputerConfig,
) -> Result<mobius::backend::sandbox::WorkerCommand> {
    Ok(mobius::backend::sandbox::WorkerCommand {
        executable: node_executable(path, config)?,
        arguments: vec![
            path.join("worker.cjs").to_string_lossy().into_owned(),
            serde_json::to_string(&worker_options(path, config)?)?,
        ],
    })
}

pub(crate) fn resource_roots(
    path: &Path,
    config: &ComputerConfig,
    state_dir: &Path,
    workspace: &Path,
    attached_folders: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let forbidden = std::iter::once(state_dir)
        .chain(std::iter::once(workspace))
        .chain(attached_folders.iter().map(PathBuf::as_path))
        .map(fs::canonicalize)
        .collect::<std::io::Result<Vec<_>>>()?;
    let node = node_executable(path, config)?;
    let browser = config
        .browser
        .executable
        .as_deref()
        .map(config::resolve_executable)
        .transpose()?;
    let playwright = playwright_module(path, config);
    let browsers = browsers_directory(path, config);
    let mut roots = [
        Some(path),
        Some(playwright.as_ref()),
        Some(browsers.as_ref()),
        node.parent(),
        browser.as_deref().and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    .filter(|path| path.exists())
    .map(fs::canonicalize)
    .collect::<std::io::Result<Vec<_>>>()?;
    for root in &roots {
        if !root.is_dir() {
            return Err(Error::Invalid(
                "computer resource roots must be directories".into(),
            ));
        }
        if forbidden
            .iter()
            .any(|path| root.starts_with(path) || path.starts_with(root))
        {
            return Err(Error::Invalid(
                "computer resources must remain outside gateway state and all writable workspaces"
                    .into(),
            ));
        }
    }
    roots.sort_unstable();
    roots.dedup();
    Ok(roots)
}

fn download_client(
    config: &ComputerConfig,
    ca_file: Option<&Path>,
    npm_registry: Option<&url::Url>,
) -> Result<mobius::backend::model::provider::HttpClient> {
    let builder = if npm_registry.is_some_and(|url| url.as_str() == "https://registry.npmjs.org/") {
        mobius::protocol::tls::external::compatible_public_http_client_builder()
    } else {
        mobius::protocol::tls::external::http_client_builder(ca_file)
    };
    builder
        .map_err(|e| Error::Invalid(format!("computer download trust: {e}")))?
        .https_only(true)
        .referer(false)
        .connect_timeout(Duration::from_secs(config.download_connect_timeout_seconds))
        .timeout(Duration::from_secs(config.download_timeout_seconds))
        .build()
        .map_err(|error| Error::Internal(error.to_string()))
}

async fn download(
    url: &str,
    destination: &Path,
    checksum: &str,
    config: &ComputerConfig,
) -> Result<()> {
    let client = download_client(config, config.ca_file.as_deref(), None)?;
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(HttpResponse::error_for_status)
        .map_err(|error| Error::Internal(error.to_string()))?;
    let mut file = tokio::fs::File::create(destination).await?;
    let mut hash = Sha256::new();
    let mut size = 0_usize;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| Error::Internal(error.to_string()))?
    {
        size = size.saturating_add(chunk.len());
        if size > MAX_DOWNLOAD_BYTES {
            return Err(Error::Internal(
                "runtime download exceeds its size limit".into(),
            ));
        }
        hash.update(&chunk);
        file.write_all(&chunk).await?;
    }
    if crate::hex_lower(&hash.finalize()) != checksum {
        return Err(Error::Internal(
            "Node runtime checksum did not match".into(),
        ));
    }
    file.flush().await?;
    Ok(())
}

async fn run(
    mut command: Command,
    path: &Path,
    config: &ComputerConfig,
    mirror: Option<&mirror::Mirror>,
) -> Result<()> {
    fs::create_dir_all(path.join(".home"))?;
    fs::create_dir_all(path.join(".tmp"))?;
    command
        .current_dir(path)
        .env_clear()
        .env("HOME", path.join(".home"))
        .env("TMPDIR", path.join(".tmp"))
        .env("PATH", installer_path(path, config)?)
        .env(
            "PLAYWRIGHT_BROWSERS_PATH",
            browsers_directory(path, config).as_ref(),
        )
        .env("PLAYWRIGHT_SKIP_BROWSER_GC", "1")
        .env("npm_config_userconfig", "/dev/null")
        .env("npm_config_globalconfig", path.join(".home/global-npmrc"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(path.join("install.log"))?);
    if let Some(mirror) = mirror {
        mirror.configure(&mut command, path).await?;
    }
    let (mut child, _group) = ProcessGroupGuard::spawn(&mut command)?;
    let status = if let Some(mirror) = mirror {
        tokio::select! {
            status = child.wait() => status?,
            result = mirror.serve() => return result,
        }
    } else {
        child.wait().await?
    };
    if !status.success() {
        // npm/download errors can contain authenticated proxy URLs. Keep them
        // inside the private installation directory rather than returning them to a client.
        return Err(Error::Internal("runtime installer failed".into()));
    }
    Ok(())
}

fn installer_path(path: &Path, config: &ComputerConfig) -> Result<OsString> {
    let directory = match &config.node_executable {
        Some(node) => config::resolve_executable(node)?
            .parent()
            .ok_or_else(|| Error::Internal("Node executable has no parent".into()))?
            .to_path_buf(),
        None => path.join("distribution/bin"),
    };
    // npm/Playwright subprocesses inherit the selected Node directory and
    // standard system tools, never the gateway's ambient executable search path.
    std::env::join_paths([directory, PathBuf::from("/usr/bin"), PathBuf::from("/bin")])
        .map_err(|error| Error::Internal(error.to_string()))
}

#[cfg(test)]
mod tests;
