//! Local filesystem adapter with policy-selected command isolation.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::num::NonZeroUsize;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;

use super::FileChange;
use super::FileChangeFailure;
use super::NetworkAccess;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::ProcessGroupGuard;
#[cfg(target_os = "linux")]
use super::ProcfsMode;
use super::ReadFileContent;
use super::SandboxBackend;
use super::SandboxMode;
use super::TextLineRange;
use super::{
    CommandAuthorization, CommandMode, CommandOutput, CommandOutputSink, CommandStream,
    MAX_BINARY_FILE_BYTES, MAX_FILE_BYTES,
};
use crate::BoxFuture;
use crate::Error;
use crate::Result;

mod files;
mod platform;

use self::files::Location;
use self::files::Rejected;
use self::files::atomic_write;
use self::files::read_file;
use self::files::read_file_content;
use self::files::read_file_range;
use self::files::read_limited;
use self::files::read_text_lines;
pub(super) use self::files::slice_text_lines;

static TEMP_PARENT: LazyLock<std::io::Result<tempfile::TempDir>> = LazyLock::new(|| {
    tempfile::Builder::new()
        .prefix("mobius-execution-")
        .tempdir()
});

// Policy stays on each sandbox; identical pinned directories need only one handle.
// Weak entries cannot extend a session's filesystem capability lifetime.
static PINNED_DIRECTORIES: LazyLock<Mutex<BTreeMap<PathBuf, Weak<Dir>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn pin_directory(path: &Path) -> Result<Arc<Dir>> {
    let mut directories = PINNED_DIRECTORIES
        .lock()
        .map_err(|error| Error::Sandbox(format!("pinned directory lock is poisoned: {error}")))?;
    directories.retain(|_, directory| directory.strong_count() > 0);
    if let Some(directory) = directories.get(path).and_then(Weak::upgrade)
        && validate_root(path, &directory).is_ok()
    {
        return Ok(directory);
    }
    let directory = Arc::new(Dir::open_ambient_dir(path, ambient_authority())?);
    validate_root(path, &directory)?;
    directories.insert(path.into(), Arc::downgrade(&directory));
    drop(directories);
    Ok(directory)
}

/// Read-only inspection feeds a UI rather than a model context, so it keeps a larger budget.
const MAX_READ_ONLY_OUTPUT_BYTES: usize = MAX_BINARY_FILE_BYTES;
/// Provides capability-safe file tools and policy-selected command execution.
pub struct LocalSandbox {
    root: PathBuf,
    root_dir: Arc<Dir>,
    // Copy-on-write: isolated children and in-flight file tasks keep the policy they started with.
    policy: Arc<Policy>,
    temp: Arc<Temporary>,
    command_timeout: Duration,
    command_output_limit: usize,
    isolated_home: bool,
    #[cfg(target_os = "linux")]
    procfs_mode: ProcfsMode,
}

/// Read-only argv calls that share macOS Git tool selection for one logical operation.
/// A new operation observes developer-tool selection changes.
pub struct ReadOnlyCommand<'a> {
    sandbox: &'a LocalSandbox,
    executable: &'a str,
    environment: (&'a [(&'a str, &'a str)], &'a [&'a str]),
    #[cfg(target_os = "macos")]
    resolved: tokio::sync::OnceCell<PathBuf>,
}

impl std::fmt::Debug for ReadOnlyCommand<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReadOnlyCommand")
            .field("executable", &self.executable)
            .finish_non_exhaustive()
    }
}

impl ReadOnlyCommand<'_> {
    /// Runs argv with this operation's environment, sandbox and per-command timeout.
    /// # Errors
    /// Returns an error if executable validation or sandbox execution fails.
    pub async fn execute(&self, arguments: &[&str]) -> Result<CommandOutput> {
        self.sandbox
            .execute_argv(
                self.executable,
                arguments,
                WorkspaceAccess::ReadOnly,
                self.environment,
                #[cfg(target_os = "macos")]
                Some(&self.resolved),
            )
            .await
    }
}

struct Temporary {
    directory: tempfile::TempDir,
    root: Dir,
}

impl Temporary {
    fn path(&self) -> &Path {
        self.directory.path()
    }
}

#[derive(Clone)]
struct Policy {
    workspace_roots: Vec<PinnedRoot>,
    read_roots: Vec<PinnedRoot>,
    shell_executable: PathBuf,
    bubblewrap_executable: Option<PathBuf>,
    allowed_environment: BTreeSet<String>,
    denied_reads: Vec<DeniedRead>,
    denied_environment: BTreeSet<String>,
}

impl std::fmt::Debug for LocalSandbox {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalSandbox")
            .field("root", &self.root)
            .field("command_timeout", &self.command_timeout)
            .field("isolated_home", &self.isolated_home)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct DeniedRead {
    path: PathBuf,
    directory: bool,
}

#[derive(Clone)]
struct PinnedRoot {
    path: PathBuf,
    directory: Arc<Dir>,
}

enum Invocation<'a> {
    Shell {
        script: &'a str,
        executable: &'a Path,
    },
    Argv {
        executable: &'a Path,
        arguments: &'a [&'a str],
        #[cfg(target_os = "macos")]
        piped_input: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkspaceAccess {
    ReadOnly,
    Writable,
}

#[derive(Clone, Copy)]
struct CommandIsolation {
    sandbox_mode: SandboxMode,
    network_access: NetworkAccess,
    workspace_access: WorkspaceAccess,
}

impl LocalSandbox {
    /// Creates a local sandbox rooted at an existing directory.
    /// # Errors
    ///
    /// Returns an error if configuration is invalid or a required resource cannot be initialized.
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        {
            let root = std::fs::canonicalize(root)?;
            if !root.is_dir() {
                return Err(Error::Invalid(format!(
                    "sandbox root is not a directory: {}",
                    root.display()
                )));
            }
            validate_public_root(&root)?;
            let root_dir = pin_directory(&root)?;
            let parent = TEMP_PARENT.as_ref().map_err(|error| {
                Error::Sandbox(format!("temporary storage unavailable: {error}"))
            })?;
            let temp = tempfile::Builder::new()
                .prefix("session-")
                .tempdir_in(parent.path())?;
            let root_handle = Dir::open_ambient_dir(temp.path(), ambient_authority())?;
            Ok(Self {
                root,
                root_dir,
                policy: Arc::new(Policy {
                    workspace_roots: Vec::new(),
                    read_roots: Vec::new(),
                    shell_executable: super::text::DEFINITION.defaults_shell.as_str().into(),
                    bubblewrap_executable: None,
                    allowed_environment: BTreeSet::new(),
                    denied_reads: Vec::new(),
                    denied_environment: BTreeSet::new(),
                }),
                temp: Arc::new(Temporary {
                    directory: temp,
                    root: root_handle,
                }),
                command_timeout: Duration::from_secs(super::default_command_timeout_seconds()),
                command_output_limit: super::default_tool_output_limit(),
                isolated_home: false,
                #[cfg(target_os = "linux")]
                procfs_mode: ProcfsMode::default(),
            })
        }
    }

    /// Creates an independent execution lifetime with the same filesystem policy.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn isolated_execution(&self) -> Result<Self> {
        self.isolated_execution_in(&self.root, &[])
    }

    /// Creates an independent execution lifetime rooted at `root` with the same
    /// security policy and optional additional writable directories.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn isolated_execution_in(&self, root: &Path, extra_writable: &[PathBuf]) -> Result<Self> {
        self.validate_workspace_roots()?;
        let canonical = std::fs::canonicalize(root)?;
        if self
            .policy
            .denied_reads
            .iter()
            .any(|denied| paths_overlap(&canonical, &denied.path))
        {
            return Err(Error::Invalid(
                "workspace root and denied read path must not overlap".into(),
            ));
        }
        let mut scoped = Self::new(&canonical)?;
        scoped.policy = Arc::clone(&self.policy);
        scoped.command_timeout = self.command_timeout;
        scoped.command_output_limit = self.command_output_limit;
        scoped.isolated_home = self.isolated_home;
        #[cfg(target_os = "linux")]
        {
            scoped.procfs_mode = self.procfs_mode;
        }
        for extra in extra_writable {
            scoped = scoped.allow_workspace_root(extra)?;
        }
        Ok(scoped)
    }

    /// Returns the canonical primary workspace root directory.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.root
    }

    /// Shares temporary files between policy delegates belonging to one runtime.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn share_temporary_directory(mut self, owner: &Self) -> Result<Self> {
        self.temp = Arc::clone(&owner.temp);
        Ok(self)
    }

    /// The temporary directory as visible to commands and file tools.
    pub fn temporary_directory(&self) -> &Path {
        self.temp.path()
    }

    fn temporary_target(&self, requested: &Path) -> Result<Option<(Dir, PathBuf)>> {
        let Ok(relative) = requested.strip_prefix(self.temporary_directory()) else {
            return Ok(None);
        };
        if !crate::is_confined_relative(relative) {
            return Err(Error::Sandbox("temporary path escapes its owner".into()));
        }
        validate_root(self.temp.path(), &self.temp.root)?;
        Ok(Some((self.temp.root.try_clone()?, relative.into())))
    }

    /// Sets the hard timeout applied to each sandboxed command.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn command_timeout(mut self, timeout: Duration) -> Result<Self> {
        if timeout.is_zero() {
            return Err(Error::Invalid("command timeout must be positive".into()));
        }
        self.command_timeout = timeout;
        Ok(self)
    }

    /// Sets the retained byte budget for each command output stream.
    #[must_use]
    pub const fn command_output_limit(mut self, limit: super::OutputLimit) -> Self {
        self.command_output_limit = limit.get();
        self
    }

    /// Selects an absolute POSIX shell executable supporting `-c` command execution.
    /// # Errors
    /// Returns an error for a missing executable or one in writable or protected storage.
    pub fn shell_executable(mut self, executable: impl AsRef<Path>) -> Result<Self> {
        let executable = self.trusted_executable(executable.as_ref())?;
        Arc::make_mut(&mut self.policy).shell_executable = executable;
        Ok(self)
    }

    /// Selects the trusted Bubblewrap executable without changing isolation flags.
    /// # Errors
    /// Returns an error for a missing executable or one in writable or protected storage.
    pub fn bubblewrap_executable(mut self, executable: impl AsRef<Path>) -> Result<Self> {
        let executable = self.trusted_executable(executable.as_ref())?;
        Arc::make_mut(&mut self.policy).bubblewrap_executable = Some(executable);
        Ok(self)
    }

    /// Allows an inherited variable into commands with an isolated home.
    /// Explicit removals and [`Self::deny_environment`] always take precedence.
    /// # Errors
    /// Returns an error unless the name is a valid environment identifier.
    pub fn allow_environment(mut self, name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        if !crate::identifier::valid_ascii_identifier(
            &name,
            usize::MAX,
            crate::identifier::AsciiCase::Any,
            b"_",
        ) || name.as_bytes().first().is_some_and(u8::is_ascii_digit)
        {
            return Err(Error::Invalid(
                "environment name must be an identifier".into(),
            ));
        }
        Arc::make_mut(&mut self.policy)
            .allowed_environment
            .insert(name);
        Ok(self)
    }

    /// Hides one canonical file or directory from sandboxed commands.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn deny_read(mut self, path: impl AsRef<Path>) -> Result<Self> {
        let path = std::fs::canonicalize(path)?;
        if paths_overlap(&self.root, &path) {
            return Err(Error::Invalid(
                "sandbox root and denied read path must not overlap".into(),
            ));
        }
        if self
            .policy
            .workspace_roots
            .iter()
            .any(|root| paths_overlap(&root.path, &path))
        {
            return Err(Error::Invalid(
                "workspace root and denied read path must not overlap".into(),
            ));
        }
        if self
            .policy
            .read_roots
            .iter()
            .any(|root| paths_overlap(&root.path, &path))
        {
            return Err(Error::Invalid(
                "read root and denied read path must not overlap".into(),
            ));
        }
        let metadata = std::fs::metadata(&path)?;
        if !metadata.is_dir() && !metadata.is_file() {
            return Err(Error::Invalid(format!(
                "denied read path is not a file or directory: {}",
                path.display()
            )));
        }
        if self
            .policy
            .denied_reads
            .iter()
            .any(|denied| path == denied.path || path.starts_with(&denied.path))
        {
            return Ok(self);
        }
        // A policy change must not alter restrictions retained by isolated children or in-flight file access.
        let denied_reads = &mut Arc::make_mut(&mut self.policy).denied_reads;
        if metadata.is_dir() {
            denied_reads.retain(|denied| !denied.path.starts_with(&path));
        }
        denied_reads.push(DeniedRead {
            path,
            directory: metadata.is_dir(),
        });
        Ok(self)
    }

    /// Allows file tools and workspace-isolated commands to use one additional directory.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn allow_workspace_root(self, path: impl AsRef<Path>) -> Result<Self> {
        self.allow_root(path.as_ref(), WorkspaceAccess::Writable)
    }

    /// Allows file tools and workspace-isolated commands to read one additional directory.
    /// Removing or replacing it revokes the file-tool grant and supplemental command
    /// mount without blocking unrelated commands or changing their base read policy.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn allow_read_root(self, path: impl AsRef<Path>) -> Result<Self> {
        self.allow_root(path.as_ref(), WorkspaceAccess::ReadOnly)
    }

    fn allow_root(mut self, path: &Path, access: WorkspaceAccess) -> Result<Self> {
        let kind = match access {
            WorkspaceAccess::Writable => "workspace root",
            WorkspaceAccess::ReadOnly => "read root",
        };
        let path = std::fs::canonicalize(path)?;
        validate_public_root(&path)?;
        if !path.is_dir() {
            return Err(Error::Invalid(format!(
                "{kind} is not a directory: {}",
                path.display()
            )));
        }
        if self
            .policy
            .denied_reads
            .iter()
            .any(|denied| paths_overlap(&path, &denied.path))
        {
            return Err(Error::Invalid(format!(
                "{kind} and denied read path must not overlap"
            )));
        }
        let roots = match access {
            WorkspaceAccess::Writable => &self.policy.workspace_roots,
            WorkspaceAccess::ReadOnly => &self.policy.read_roots,
        };
        let workspace_root = access == WorkspaceAccess::Writable && path == self.root;
        if workspace_root || roots.iter().any(|root| root.path == path) {
            return Ok(self);
        }
        let directory = pin_directory(&path)?;
        let policy = Arc::make_mut(&mut self.policy);
        let roots = match access {
            WorkspaceAccess::Writable => &mut policy.workspace_roots,
            WorkspaceAccess::ReadOnly => &mut policy.read_roots,
        };
        roots.push(PinnedRoot { path, directory });
        Ok(self)
    }

    /// Removes one inherited environment variable from every command.
    #[must_use]
    pub fn deny_environment(mut self, name: impl Into<String>) -> Self {
        Arc::make_mut(&mut self.policy)
            .denied_environment
            .insert(name.into());
        self
    }

    /// Uses a private writable home and excludes host user configuration variables.
    #[must_use]
    pub fn isolated_home(mut self) -> Self {
        self.isolated_home = true;
        self
    }

    /// Selects the Linux `/proc` mount while retaining user and PID namespace isolation.
    ///
    /// Use [`ProcfsMode::Empty`] only when the host already provides PID isolation.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn procfs_mode(mut self, mode: ProcfsMode) -> Self {
        self.procfs_mode = mode;
        self
    }

    /// Shares validated macOS Git selection across one logical read operation.
    /// Each call still validates and runs its executable in the sandbox.
    #[must_use]
    pub fn read_only_command<'a>(
        &'a self,
        executable: &'a str,
        environment: &'a [(&'a str, &'a str)],
        removed_environment: &'a [&'a str],
    ) -> ReadOnlyCommand<'a> {
        ReadOnlyCommand {
            sandbox: self,
            executable,
            environment: (environment, removed_environment),
            #[cfg(target_os = "macos")]
            resolved: tokio::sync::OnceCell::new(),
        }
    }

    /// Reads one bounded host file range while preserving denied read paths.
    /// Resolves symbolic links before applying the policy and opening a regular file.
    /// # Errors
    /// Returns an error for denied paths, non-regular files, invalid ranges or I/O failures.
    pub async fn read_host_range(
        &self,
        path: PathBuf,
        offset: u64,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, Option<u64>)> {
        if max_bytes == 0 || max_bytes > MAX_FILE_BYTES {
            return Err(Error::Sandbox(format!(
                "file read size must be 1–{MAX_FILE_BYTES} bytes"
            )));
        }
        let policy = Arc::clone(&self.policy);
        blocking_file("file reader", move || {
            let requested = std::fs::canonicalize(path)?;
            let (root, relative) = full_access_target(&requested, &policy.denied_reads)?;
            read_file_range(
                root,
                &relative,
                &requested.to_string_lossy(),
                offset,
                max_bytes,
            )
        })
        .await
    }

    /// Removes one regular file through the pinned writable workspace root.
    /// # Errors
    /// Rejects unsafe paths, symlinks, directories and filesystem failures.
    pub async fn remove_file(&self, path: &str) -> Result<()> {
        let (root, relative) = self.target(path, WorkspaceAccess::Writable)?;
        let requested = path.to_owned();
        blocking_file("file deletion", move || {
            files::remove_file(root, &relative, &requested)
        })
        .await
    }

    /// Runs Git argv without selected inherited environment variables.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required to complete the request fails.
    pub async fn execute_git_mutation_with_environment_removals(
        &self,
        arguments: &[&str],
        environment: &[(&str, &str)],
        removed_environment: &[&str],
    ) -> Result<CommandOutput> {
        self.execute_argv(
            "git",
            arguments,
            WorkspaceAccess::Writable,
            (environment, removed_environment),
            #[cfg(target_os = "macos")]
            None,
        )
        .await
    }

    fn relative(path: &str) -> Result<PathBuf> {
        let path = Path::new(path);
        if !crate::is_confined_relative(path) {
            return Err(Rejected::OutsideRoots.path(path.display()));
        }
        Ok(path.to_path_buf())
    }

    /// Resolves `path` for the sandbox mode, then runs `operation` off the executor.
    async fn file_operation<T: Send + 'static>(
        &self,
        path: &str,
        sandbox_mode: SandboxMode,
        access: WorkspaceAccess,
        work: &'static str,
        operation: impl FnOnce(Dir, &Path, &str) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let target = self.file_target(path, sandbox_mode, access)?;
        let policy = Arc::clone(&self.policy);
        blocking_file(work, move || {
            let location = target.open(&policy.denied_reads)?;
            operation(location.root, &location.relative, &location.requested)
        })
        .await
    }

    /// Pins a file-tool path's root; a full-access absolute path is opened later, off the
    /// executor.
    fn file_target(
        &self,
        path: &str,
        sandbox_mode: SandboxMode,
        access: WorkspaceAccess,
    ) -> Result<FileTarget> {
        let pinned =
            if sandbox_mode == SandboxMode::DangerFullAccess && Path::new(path).is_absolute() {
                None
            } else {
                Some(self.target(path, access)?)
            };
        Ok(FileTarget {
            requested: path.to_owned(),
            pinned,
        })
    }

    /// Resolves a file-tool path to its pinned root; reads also reach the read-only roots.
    fn target(&self, path: &str, access: WorkspaceAccess) -> Result<(Dir, PathBuf)> {
        let requested = Path::new(path);
        if let Some(target) = self.temporary_target(requested)? {
            return Ok(target);
        }
        if !requested.is_absolute() {
            validate_root(&self.root, &self.root_dir)?;
            return Ok((self.root_dir.try_clone()?, Self::relative(path)?));
        }
        let read_roots: &[PinnedRoot] = match access {
            WorkspaceAccess::ReadOnly => &self.policy.read_roots,
            WorkspaceAccess::Writable => &[],
        };
        for (path, directory) in std::iter::once((&self.root, &self.root_dir)).chain(
            self.policy
                .workspace_roots
                .iter()
                .chain(read_roots)
                .map(|root| (&root.path, &root.directory)),
        ) {
            let Ok(relative) = requested.strip_prefix(path) else {
                continue;
            };
            if !crate::is_confined_relative(relative) {
                break;
            }
            validate_root(path, directory)?;
            return Ok((directory.try_clone()?, relative.to_path_buf()));
        }
        Err(Rejected::OutsideRoots.path(path))
    }

    fn validate_workspace_roots(&self) -> Result<()> {
        validate_root(&self.root, &self.root_dir)?;
        for root in &self.policy.workspace_roots {
            validate_root(&root.path, &root.directory)?;
        }
        Ok(())
    }

    fn find_executable(&self, name: &str) -> Result<PathBuf> {
        if name.is_empty() || Path::new(name).file_name() != Some(OsStr::new(name)) {
            return Err(Error::Sandbox(format!("invalid executable name: {name}")));
        }
        let path =
            std::env::var_os("PATH").ok_or_else(|| Error::Sandbox("PATH is unavailable".into()))?;
        find_executable_in(name, &self.root, &self.policy.denied_reads, &path)
            .ok_or_else(|| Error::Sandbox(format!("{name} is unavailable outside protected paths")))
    }

    async fn execute_argv(
        &self,
        executable: &str,
        arguments: &[&str],
        workspace_access: WorkspaceAccess,
        environment: (&[(&str, &str)], &[&str]),
        #[cfg(target_os = "macos")] resolved: Option<&tokio::sync::OnceCell<PathBuf>>,
    ) -> Result<CommandOutput> {
        let execute = async {
            let executable = self.find_executable(executable)?;
            #[cfg(target_os = "macos")]
            let executable = if let Some(resolved) = resolved
                && executable == Path::new("/usr/bin/git")
            {
                let selected = resolved
                    .get_or_try_init(|| self.resolve_argv_executable(executable, environment))
                    .await?;
                self.trusted_executable(selected)
                    .unwrap_or_else(|_| PathBuf::from("/usr/bin/git"))
            } else {
                self.resolve_argv_executable(executable, environment)
                    .await?
            };
            self.execute_invocation(
                Invocation::Argv {
                    executable: &executable,
                    arguments,
                    #[cfg(target_os = "macos")]
                    piped_input: false,
                },
                CommandIsolation {
                    sandbox_mode: SandboxMode::WorkspaceWrite,
                    network_access: NetworkAccess::Denied,
                    workspace_access,
                },
                CommandMode::Foreground,
                CommandOutputSink::default(),
                environment,
                None,
            )
            .await?
            .ok_or_else(|| Error::Sandbox("command launch was unexpectedly denied".into()))
        };
        #[cfg(target_os = "macos")]
        {
            tokio::time::timeout(self.command_timeout, execute)
                .await
                .map_err(|_elapsed| {
                    Error::Sandbox(format!(
                        "command timed out after {} seconds and was killed",
                        self.command_timeout.as_secs_f64()
                    ))
                })?
        }
        #[cfg(not(target_os = "macos"))]
        execute.await
    }

    #[cfg(target_os = "macos")]
    async fn resolve_argv_executable(
        &self,
        executable: PathBuf,
        environment: (&[(&str, &str)], &[&str]),
    ) -> Result<PathBuf> {
        if executable != Path::new("/usr/bin/git") {
            return Ok(executable);
        }
        // A fresh xcrun cache is costly; SDK/toolchain overrides still need its lookup rules.
        let script = r#"if [ -n "${SDKROOT-}${TOOLCHAINS-}" ]; then
    exec /usr/bin/xcrun --find git
fi
developer=$(/usr/bin/xcode-select --print-path) || exit
printf '%s/usr/bin/git\n' "$developer"
"#;
        let output = self
            .execute_invocation(
                Invocation::Argv {
                    executable: Path::new("/bin/sh"),
                    arguments: &["-c", script],
                    piped_input: false,
                },
                CommandIsolation {
                    sandbox_mode: SandboxMode::WorkspaceWrite,
                    network_access: NetworkAccess::Denied,
                    workspace_access: WorkspaceAccess::ReadOnly,
                },
                CommandMode::Foreground,
                CommandOutputSink::default(),
                environment,
                None,
            )
            .await?
            .ok_or_else(|| Error::Sandbox("Git executable lookup was denied".into()))?;
        if output.exit_code != 0 {
            return Ok(executable);
        }
        let resolved = self.trusted_executable(Path::new(output.stdout.trim_end()));
        // Keep the launcher's diagnostics and alternate tool selection when lookup is unavailable.
        Ok(resolved.unwrap_or(executable))
    }

    fn trusted_executable(&self, path: &Path) -> Result<PathBuf> {
        let executable = validated_executable(path)?;
        self.validate_trusted_executable(&executable)?;
        Ok(executable)
    }

    fn validate_trusted_executable(&self, executable: &Path) -> Result<()> {
        let temporary = std::fs::canonicalize(self.temp.path())?;
        if executable.starts_with(&self.root)
            || executable.starts_with(&temporary)
            || self
                .policy
                .workspace_roots
                .iter()
                .any(|root| executable.starts_with(&root.path))
            || self
                .policy
                .denied_reads
                .iter()
                .any(|denied| executable.starts_with(&denied.path))
        {
            return Err(Error::Invalid(
                "execution helper must be outside writable and protected sandbox paths".into(),
            ));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn trusted_bubblewrap(&self) -> Result<PathBuf> {
        let executable = self.policy.bubblewrap_executable.as_ref().map_or_else(
            || self.find_executable("bwrap"),
            |path| validated_executable(path),
        )?;
        self.validate_trusted_executable(&executable)?;
        Ok(executable)
    }

    fn command(
        &self,
        invocation: &Invocation<'_>,
        isolation: CommandIsolation,
        environment: (&[(&str, &str)], &[&str]),
    ) -> Result<tokio::process::Command> {
        self.validate_workspace_roots()?;
        if let Invocation::Shell { executable, .. } = invocation {
            self.trusted_executable(executable)?;
        }
        let mut command = match isolation.sandbox_mode {
            SandboxMode::WorkspaceWrite => platform::sandboxed_command(
                self,
                invocation,
                isolation.network_access,
                isolation.workspace_access,
            )?,
            SandboxMode::DangerFullAccess if self.policy.denied_reads.is_empty() => {
                platform::host_command(invocation, self.isolated_home)
            }
            SandboxMode::DangerFullAccess => {
                platform::protected_full_access_command(self, invocation)?
            }
        };
        command.current_dir(&self.root);
        if self.isolated_home {
            let inherited = super::text::DEFINITION
                .defaults_environment
                .iter()
                .map(String::as_str)
                .chain(self.policy.allowed_environment.iter().map(String::as_str))
                .filter_map(|name| std::env::var_os(name).map(|value| (name, value)));
            command.env_clear().envs(inherited);
        }
        command
            .envs(environment.0.iter().copied())
            .env("TMPDIR", self.temp.path());
        if self.isolated_home {
            command
                .env("HOME", self.temp.path())
                .env("SHELL", &self.policy.shell_executable);
        }
        for name in environment.1 {
            command.env_remove(name);
        }
        for name in &self.policy.denied_environment {
            command.env_remove(name);
        }
        Ok(command)
    }

    /// Runs one shell script with writable workspace access.
    async fn execute_shell(
        &self,
        script: &str,
        sandbox_mode: SandboxMode,
        network_access: NetworkAccess,
        mode: CommandMode,
        output_sink: CommandOutputSink,
        authorization: Option<&CommandAuthorization>,
    ) -> Result<Option<CommandOutput>> {
        self.execute_invocation(
            Invocation::Shell {
                script,
                executable: &self.policy.shell_executable,
            },
            CommandIsolation {
                sandbox_mode,
                network_access,
                workspace_access: WorkspaceAccess::Writable,
            },
            mode,
            output_sink,
            (&[], &[]),
            authorization,
        )
        .await
    }

    async fn execute_invocation(
        &self,
        invocation: Invocation<'_>,
        isolation: CommandIsolation,
        mode: CommandMode,
        output_sink: CommandOutputSink,
        environment: (&[(&str, &str)], &[&str]),
        authorization: Option<&CommandAuthorization>,
    ) -> Result<Option<CommandOutput>> {
        if matches!(&invocation, Invocation::Shell { script, .. } if script.trim().is_empty()) {
            return Err(Error::Sandbox("command is empty".into()));
        }
        let output_limit = if isolation.workspace_access == WorkspaceAccess::ReadOnly {
            MAX_READ_ONLY_OUTPUT_BYTES
        } else {
            self.command_output_limit
        };
        async {
            let mut command = self.command(&invocation, isolation, environment)?;
            command.kill_on_drop(true);
            #[cfg(target_os = "macos")]
            let uses_cleanup_lease = isolation.sandbox_mode == SandboxMode::WorkspaceWrite
                || (isolation.sandbox_mode == SandboxMode::DangerFullAccess
                    && !self.policy.denied_reads.is_empty());
            #[cfg(target_os = "linux")]
            let uses_process_group = true;
            #[cfg(target_os = "macos")]
            let uses_process_group = !uses_cleanup_lease;
            #[cfg(target_os = "macos")]
            command.stdin(if uses_cleanup_lease {
                Stdio::piped()
            } else {
                Stdio::null()
            });
            #[cfg(not(target_os = "macos"))]
            command.stdin(Stdio::null());
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if uses_process_group {
                command.process_group(0);
            }
            let mut child = None;
            {
                let mut launch = || {
                    if child.is_some() {
                        return Err(Error::Sandbox("command was launched more than once".into()));
                    }
                    child = Some(command.spawn()?);
                    Ok(())
                };
                if let Some(authorization) = authorization {
                    authorization(&mut launch)?;
                } else {
                    launch()?;
                }
            }
            let Some(mut child) = child else {
                return Ok(None);
            };
            #[cfg(target_os = "macos")]
            let cleanup_lease =
                if uses_cleanup_lease {
                    Some(child.stdin.take().ok_or_else(|| {
                        Error::Sandbox("command cleanup lease unavailable".into())
                    })?)
                } else {
                    None
                };
            #[cfg(not(target_os = "macos"))]
            let cleanup_lease = None::<tokio::process::ChildStdin>;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let mut process_group = uses_process_group
                .then(|| ProcessGroupGuard::new(&child))
                .transpose()?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| Error::Sandbox("command stdout unavailable".into()))?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| Error::Sandbox("command stderr unavailable".into()))?;
            let execution = async {
                let wait = async {
                    let status = child.wait().await;
                    drop(cleanup_lease);
                    status
                };
                let (stdout, stderr, status) = tokio::join!(
                    read_output(stdout, CommandStream::Stdout, &output_sink, output_limit),
                    read_output(stderr, CommandStream::Stderr, &output_sink, output_limit),
                    wait
                );
                let stdout = stdout?;
                let stderr = stderr?;
                Ok(CommandOutput {
                    exit_code: status?.code().unwrap_or(-1),
                    stdout: stdout.text,
                    stdout_truncated: stdout.truncated,
                    stderr: stderr.text,
                    stderr_truncated: stderr.truncated,
                })
            };
            let output: Result<CommandOutput> = match mode {
                CommandMode::Background => execution.await,
                CommandMode::Foreground => {
                    if let Ok(output) = tokio::time::timeout(self.command_timeout, execution).await
                    {
                        output
                    } else {
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        if let Some(process_group) = &mut process_group {
                            process_group.kill_async().await;
                        }
                        if tokio::time::timeout(Duration::from_secs(1), child.wait())
                            .await
                            .is_err()
                            && let Err(error) = child.kill().await
                        {
                            tracing::warn!(%error, "timed-out command could not be killed");
                        }
                        return Err(Error::Sandbox(format!(
                            "command timed out after {} seconds and was killed",
                            self.command_timeout.as_secs_f64()
                        )));
                    }
                }
            };
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(process_group) = &mut process_group {
                process_group.kill_async().await;
            }
            let output = output?;
            #[cfg(target_os = "linux")]
            if isolation.sandbox_mode == SandboxMode::WorkspaceWrite
                || !self.policy.denied_reads.is_empty()
            {
                platform::check_procfs_output(self.procfs_mode, &output)?;
            }
            Ok(Some(output))
        }
        .await
    }
}

impl SandboxBackend for LocalSandbox {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn start_worker(
        &self,
        spec: &super::WorkerCommand,
        sandbox_mode: SandboxMode,
        network_access: NetworkAccess,
    ) -> Result<super::WorkerProcess> {
        self.validate_workspace_roots()?;
        let executable = self.trusted_executable(&spec.executable).map_err(|error| {
            Error::Sandbox(format!(
                "worker executable must be a trusted absolute runtime path: {error}"
            ))
        })?;
        let arguments = spec
            .arguments
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let invocation = Invocation::Argv {
            executable: &executable,
            arguments: &arguments,
            #[cfg(target_os = "macos")]
            piped_input: true,
        };
        let mut command = self.command(
            &invocation,
            CommandIsolation {
                sandbox_mode,
                network_access,
                workspace_access: WorkspaceAccess::Writable,
            },
            (&[], &[]),
        )?;
        super::WorkerProcess::spawn(&mut command)
    }

    fn isolated_execution(&self) -> Result<std::sync::Arc<dyn SandboxBackend>> {
        Ok(std::sync::Arc::new(Self::isolated_execution(self)?))
    }

    fn isolated_execution_in(
        &self,
        root: &Path,
        extra_writable: &[PathBuf],
    ) -> Result<std::sync::Arc<dyn SandboxBackend>> {
        Ok(std::sync::Arc::new(Self::isolated_execution_in(
            self,
            root,
            extra_writable,
        )?))
    }

    fn workspace_root(&self) -> Option<&Path> {
        Some(Self::workspace_root(self))
    }

    fn temporary_directory(&self) -> Option<PathBuf> {
        Some(Self::temporary_directory(self).into())
    }

    fn read<'a>(
        &'a self,
        path: &'a str,
        sandbox_mode: SandboxMode,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            self.file_operation(
                path,
                sandbox_mode,
                WorkspaceAccess::ReadOnly,
                "file reader",
                read_file,
            )
            .await
        })
    }

    fn read_bytes<'a>(
        &'a self,
        path: &'a str,
        max_bytes: usize,
        sandbox_mode: SandboxMode,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move {
            self.file_operation(
                path,
                sandbox_mode,
                WorkspaceAccess::ReadOnly,
                "file reader",
                move |root, relative, requested| {
                    read_limited(
                        root,
                        relative,
                        requested,
                        max_bytes,
                        "file exceeds binary read limit",
                    )
                },
            )
            .await
        })
    }

    fn read_file_content<'a>(
        &'a self,
        path: &'a str,
        max_text_bytes: usize,
        max_image_bytes: usize,
        sandbox_mode: SandboxMode,
    ) -> BoxFuture<'a, Result<ReadFileContent>> {
        Box::pin(async move {
            self.file_operation(
                path,
                sandbox_mode,
                WorkspaceAccess::ReadOnly,
                "file reader",
                move |root, relative, requested| {
                    read_file_content(root, relative, requested, max_text_bytes, max_image_bytes)
                },
            )
            .await
        })
    }

    fn read_text_lines<'a>(
        &'a self,
        path: &'a str,
        offset: NonZeroUsize,
        limit: Option<NonZeroUsize>,
        max_bytes: usize,
        sandbox_mode: SandboxMode,
    ) -> BoxFuture<'a, Result<TextLineRange>> {
        Box::pin(async move {
            self.file_operation(
                path,
                sandbox_mode,
                WorkspaceAccess::ReadOnly,
                "file reader",
                move |root, relative, requested| {
                    read_text_lines(root, relative, requested, offset, limit, max_bytes)
                },
            )
            .await
        })
    }

    fn write<'a>(
        &'a self,
        path: &'a str,
        content: &'a str,
        sandbox_mode: SandboxMode,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let content = content.as_bytes().to_vec();
            self.file_operation(
                path,
                sandbox_mode,
                WorkspaceAccess::Writable,
                "file writer",
                move |root, relative, requested| atomic_write(root, relative, &content, requested),
            )
            .await
        })
    }

    fn check_file_change<'a>(
        &'a self,
        change: &'a FileChange,
        sandbox_mode: SandboxMode,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (path, destination) = match change {
                FileChange::Create { path, .. } => (None, Some(path)),
                FileChange::Update {
                    path, destination, ..
                } => (Some(path), destination.as_ref()),
                FileChange::Delete { path, .. } => (Some(path), None),
            };
            let source = path
                .map(|path| self.file_target(path, sandbox_mode, WorkspaceAccess::Writable))
                .transpose()?;
            let created = destination
                .map(|path| self.file_target(path, sandbox_mode, WorkspaceAccess::Writable))
                .transpose()?;
            let policy = Arc::clone(&self.policy);
            blocking_file("file change check", move || {
                if let Some(source) = source {
                    files::check_regular(source.open(&policy.denied_reads)?)?;
                }
                if let Some(created) = created {
                    files::check_create(created.open(&policy.denied_reads)?)?;
                }
                Ok(())
            })
            .await
        })
    }

    fn apply_file_change(
        &self,
        change: FileChange,
        sandbox_mode: SandboxMode,
    ) -> BoxFuture<'_, std::result::Result<(), FileChangeFailure>> {
        Box::pin(async move {
            let (path, destination) = match &change {
                FileChange::Create { path, .. } | FileChange::Delete { path, .. } => (path, None),
                FileChange::Update {
                    path, destination, ..
                } => (path, destination.as_deref()),
            };
            let source = self.file_target(path, sandbox_mode, WorkspaceAccess::Writable)?;
            let destination = destination
                .map(|path| self.file_target(path, sandbox_mode, WorkspaceAccess::Writable))
                .transpose()?;
            let policy = Arc::clone(&self.policy);
            let applied = tokio::task::spawn_blocking(move || {
                let source = source.open(&policy.denied_reads)?;
                match (change, destination) {
                    (FileChange::Create { content, .. }, _) => {
                        files::create_file(source, content.as_bytes())
                    }
                    (FileChange::Delete { expected, .. }, _) => {
                        files::delete_file(source, expected.as_bytes())
                    }
                    (
                        FileChange::Update {
                            expected, content, ..
                        },
                        None,
                    ) => files::replace_file(source, expected.as_bytes(), content.as_bytes()),
                    (
                        FileChange::Update {
                            expected, content, ..
                        },
                        Some(destination),
                    ) => files::move_file(
                        source,
                        destination.open(&policy.denied_reads)?,
                        expected.as_bytes(),
                        content.as_bytes(),
                    ),
                }
            })
            .await;
            applied.map_err(|error| {
                FileChangeFailure::Uncertain(Error::Sandbox(format!("file change failed: {error}")))
            })?
        })
    }

    fn execute<'a>(
        &'a self,
        script: &'a str,
        sandbox_mode: SandboxMode,
        network_access: NetworkAccess,
        mode: CommandMode,
        output_sink: CommandOutputSink,
    ) -> BoxFuture<'a, Result<CommandOutput>> {
        Box::pin(async move {
            self.execute_shell(
                script,
                sandbox_mode,
                network_access,
                mode,
                output_sink,
                None,
            )
            .await?
            .ok_or_else(|| Error::Sandbox("command launch was unexpectedly denied".into()))
        })
    }

    fn execute_authorized<'a>(
        &'a self,
        script: &'a str,
        sandbox_mode: SandboxMode,
        network_access: NetworkAccess,
        mode: CommandMode,
        output_sink: CommandOutputSink,
        authorization: &'a CommandAuthorization,
    ) -> BoxFuture<'a, Result<Option<CommandOutput>>> {
        Box::pin(self.execute_shell(
            script,
            sandbox_mode,
            network_access,
            mode,
            output_sink,
            Some(authorization),
        ))
    }
}

/// Runs blocking file work off the executor; `work` names it if the task fails.
async fn blocking_file<T: Send + 'static>(
    work: &'static str,
    task: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| Error::Sandbox(format!("{work} failed: {error}")))?
}

/// A file-tool path, pinned on the executor or, under full access, resolved off it.
struct FileTarget {
    requested: String,
    pinned: Option<(Dir, PathBuf)>,
}

impl FileTarget {
    fn open(self, denied_reads: &[DeniedRead]) -> Result<Location> {
        let (root, relative) = match self.pinned {
            Some(pinned) => pinned,
            None => full_access_target(Path::new(&self.requested), denied_reads)?,
        };
        Ok(Location {
            root,
            relative,
            requested: self.requested,
        })
    }
}

/// Roots a full-access path at its deepest existing ancestor, so a new file may also create
/// its missing parent directories.
fn full_access_target(requested: &Path, denied_reads: &[DeniedRead]) -> Result<(Dir, PathBuf)> {
    if requested.file_name().is_none() {
        return Err(Rejected::NoFileName.path(requested.display()));
    }
    let mut ancestor = requested
        .parent()
        .ok_or_else(|| Rejected::NoFileName.path(requested.display()))?;
    let parent = loop {
        match std::fs::canonicalize(ancestor) {
            Ok(parent) => break parent,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ancestor = ancestor.parent().ok_or(error)?;
            }
            Err(error) => return Err(error.into()),
        }
    };
    let relative = requested
        .strip_prefix(ancestor)
        .map_err(|error| Error::Sandbox(format!("{}: {error}", requested.display())))?;
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(Rejected::OutsideRoots.path(requested.display()));
    }
    let target = parent.join(relative);
    if denied_reads.iter().any(|denied| {
        target == denied.path || (denied.directory && target.starts_with(&denied.path))
    }) {
        return Err(Rejected::Protected.path(requested.display()));
    }
    let directory = Dir::open_ambient_dir(&parent, ambient_authority())?;
    validate_root(&parent, &directory)?;
    Ok((directory, relative.into()))
}

fn find_executable_in(
    name: &str,
    root: &Path,
    denied_reads: &[DeniedRead],
    path: &OsStr,
) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|directory| directory.is_absolute())
        .filter_map(|directory| std::fs::canonicalize(directory.join(name)).ok())
        .find(|candidate| {
            candidate.is_file()
                && !candidate.starts_with(root)
                && denied_reads
                    .iter()
                    .all(|denied| !candidate.starts_with(&denied.path))
        })
}

fn validate_public_root(path: &Path) -> Result<()> {
    let parent = TEMP_PARENT
        .as_ref()
        .map_err(|error| Error::Sandbox(format!("temporary storage unavailable: {error}")))?;
    if paths_overlap(path, &std::fs::canonicalize(parent.path())?) {
        return Err(Error::Invalid(
            "sandbox roots must not overlap private temporary storage".into(),
        ));
    }
    Ok(())
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

async fn read_output(
    mut reader: impl AsyncRead + Unpin,
    stream: CommandStream,
    sink: &CommandOutputSink,
    limit: usize,
) -> Result<BoundedOutput> {
    let mut output = Vec::new();
    // Both stdout and stderr readers live inside the joined command future.
    let mut buffer = vec![0; 8192];
    let mut total = 0_usize;
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let chunk = buffer
            .get(..read)
            .ok_or_else(|| Error::Sandbox("command output reader overran its buffer".into()))?;
        sink.write(stream, chunk);
        total = total.saturating_add(read);
        let remaining = limit.saturating_sub(output.len());
        output.extend(chunk.iter().take(remaining));
    }
    let kept = output.len();
    let truncated = total > kept;
    let mut output = String::from_utf8_lossy_owned(output);
    if truncated {
        write!(
            output,
            "\n[output truncated: kept the first {kept} of {total} bytes]"
        )
        .map_err(|error| Error::Sandbox(error.to_string()))?;
    }
    Ok(BoundedOutput {
        text: output,
        truncated,
    })
}

struct BoundedOutput {
    text: String,
    truncated: bool,
}

fn validate_root(path: &Path, directory: &Dir) -> Result<()> {
    let path = std::fs::metadata(path).map_err(|error| {
        Error::Sandbox(format!(
            "sandbox root unavailable at {}: {error}",
            path.display()
        ))
    })?;
    let directory = directory.dir_metadata()?;
    if std::os::unix::fs::MetadataExt::dev(&path) != cap_std::fs::MetadataExt::dev(&directory)
        || std::os::unix::fs::MetadataExt::ino(&path) != cap_std::fs::MetadataExt::ino(&directory)
    {
        return Err(Error::Sandbox(
            "sandbox root changed after initialization".into(),
        ));
    }
    Ok(())
}

fn validated_executable(executable: &Path) -> Result<PathBuf> {
    if !executable.is_absolute() {
        return Err(Error::Invalid("executable path must be absolute".into()));
    }
    let path = std::fs::canonicalize(executable)?;
    let metadata = std::fs::metadata(&path)?;
    if !metadata.is_file() {
        return Err(Error::Invalid("executable path must be a file".into()));
    }
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(Error::Invalid("executable path is not executable".into()));
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests;
