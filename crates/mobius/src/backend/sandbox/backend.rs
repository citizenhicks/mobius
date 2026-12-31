//! The execution backend a sandbox wraps.

use crate::SessionId;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde::Serialize;

use super::CommandAuthorization;
use super::CommandMode;
use super::CommandOutput;
use super::CommandOutputSink;
use super::NetworkAccess;
use super::SandboxMode;
use super::WorkerCommand;
use super::WorkerProcess;
use crate::BoxFuture;
use crate::Error;
use crate::Result;

/// Implements one sandbox execution environment.
///
/// Returned futures are [`Send`] and may be dropped during execution. Backends
/// own cancellation cleanup for the processes and resources they launch;
/// dropping a future must not leave unmanaged commands running. [`Sandbox`](super::Sandbox)
/// owns approval and background-command tracking, not arbitrary backend cleanup.
pub trait SandboxBackend: Send + Sync {
    /// Checks whether this execution environment is accepting work.
    /// # Errors
    ///
    /// Returns an error while the backend has suspended execution.
    fn check_execution(&self) -> Result<()> {
        Ok(())
    }

    /// Creates an independent temporary area and execution lifetime for a child agent.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    fn isolated_execution(&self) -> Result<Arc<dyn SandboxBackend>> {
        Err(Error::Sandbox(
            "backend does not support isolated child execution".into(),
        ))
    }

    /// Creates an independent child execution boundary rooted at `root` with optional
    /// additional writable directories.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    fn isolated_execution_in(
        &self,
        _root: &Path,
        _extra_writable: &[PathBuf],
    ) -> Result<Arc<dyn SandboxBackend>> {
        Err(Error::Sandbox(
            "backend does not support isolated child workspaces".into(),
        ))
    }

    /// Reports the primary workspace root directory, when backed by a local filesystem.
    fn workspace_root(&self) -> Option<&Path> {
        None
    }

    /// Reports the private temporary path visible to command and file tools.
    fn temporary_directory(&self) -> Option<PathBuf> {
        None
    }

    /// Launches a persistent framed runtime inside this backend's execution boundary.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    fn start_worker(
        &self,
        _command: &WorkerCommand,
        _sandbox_mode: SandboxMode,
        _network_access: NetworkAccess,
    ) -> Result<WorkerProcess> {
        Err(Error::Sandbox(
            "persistent execution is unavailable on this backend".into(),
        ))
    }

    /// Opens an authorized host-service channel for one worker evaluation.
    /// Dropping the channel ends its authority; requests are never replayed.
    fn worker_connection<'a>(
        &'a self,
        _session_id: &'a SessionId,
        _sandbox_mode: SandboxMode,
        _network_access: NetworkAccess,
    ) -> BoxFuture<'a, Result<tokio::io::DuplexStream>> {
        Box::pin(async {
            Err(Error::Sandbox(
                "native desktop control is unavailable".into(),
            ))
        })
    }

    /// Finds the gateway-owned browser page assigned to this execution, if available.
    /// # Errors
    ///
    /// Returns an error if the backend cannot assign a page or has suspended execution.
    fn desktop_browser_page<'a>(
        &'a self,
        _session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<Option<DesktopBrowserPage>>> {
        Box::pin(async { Ok(None) })
    }

    /// Reads a UTF-8 file under the requested isolation.
    fn read<'a>(
        &'a self,
        path: &'a str,
        sandbox_mode: SandboxMode,
    ) -> BoxFuture<'a, Result<String>>;

    /// Reads one binary file through a single bounded open handle under the requested isolation.
    fn read_bytes<'a>(
        &'a self,
        path: &'a str,
        max_bytes: usize,
        sandbox_mode: SandboxMode,
    ) -> BoxFuture<'a, Result<Vec<u8>>>;

    /// Sniffs the opening bytes of a file and reads either UTF-8 text bounded by
    /// `max_text_bytes` or image bytes bounded by `max_image_bytes` from one open handle.
    fn read_file_content<'a>(
        &'a self,
        path: &'a str,
        max_text_bytes: usize,
        max_image_bytes: usize,
        sandbox_mode: SandboxMode,
    ) -> BoxFuture<'a, Result<ReadFileContent>> {
        Box::pin(async move {
            let bytes = self.read_bytes(path, max_image_bytes, sandbox_mode).await?;
            if image::guess_format(&bytes).is_ok() {
                return Ok(ReadFileContent::Image(bytes));
            }
            if bytes.len() > max_text_bytes {
                return Err(Error::Sandbox(
                    "file exceeds read limit; pass offset and limit to read a line range".into(),
                ));
            }
            String::from_utf8(bytes)
                .map(ReadFileContent::Text)
                .map_err(|error| Error::Sandbox(format!("{path} is not valid UTF-8: {error}")))
        })
    }

    /// Streams a bounded 1-based line slice from a UTF-8 text file without loading the whole file.
    fn read_text_lines<'a>(
        &'a self,
        path: &'a str,
        offset: NonZeroUsize,
        limit: Option<NonZeroUsize>,
        max_bytes: usize,
        sandbox_mode: SandboxMode,
    ) -> BoxFuture<'a, Result<TextLineRange>> {
        Box::pin(async move {
            let bytes = self.read_bytes(path, max_bytes, sandbox_mode).await?;
            super::local::slice_text_lines(
                std::io::Cursor::new(bytes),
                path,
                offset,
                limit,
                max_bytes,
            )
        })
    }

    /// Writes a UTF-8 file under the requested isolation.
    fn write<'a>(
        &'a self,
        path: &'a str,
        content: &'a str,
        sandbox_mode: SandboxMode,
    ) -> BoxFuture<'a, Result<()>>;

    /// Resolves and authorizes one file change without writing, so a multi-file edit can be
    /// rejected before its first write. A later [`apply_file_change`](Self::apply_file_change)
    /// checks the file state again.
    ///
    /// Backends without checked file changes fail closed.
    fn check_file_change<'a>(
        &'a self,
        _change: &'a FileChange,
        _sandbox_mode: SandboxMode,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Err(file_changes_unsupported()) })
    }

    /// Applies one file change only while each file still holds the contents it expects.
    ///
    /// Dropping the future must not leave a half-written file. A failure says what the change
    /// left behind. Backends without checked file changes fail closed.
    fn apply_file_change(
        &self,
        _change: FileChange,
        _sandbox_mode: SandboxMode,
    ) -> BoxFuture<'_, std::result::Result<(), FileChangeFailure>> {
        Box::pin(async { Err(file_changes_unsupported().into()) })
    }

    /// Runs a shell command and forwards drained output under the requested isolation.
    fn execute<'a>(
        &'a self,
        command: &'a str,
        sandbox_mode: SandboxMode,
        network_access: NetworkAccess,
        mode: CommandMode,
        output: CommandOutputSink,
    ) -> BoxFuture<'a, Result<CommandOutput>>;

    /// Runs a shell command only when authorization launches it atomically.
    ///
    /// Backends without an atomic launch boundary fail closed.
    fn execute_authorized<'a>(
        &'a self,
        _command: &'a str,
        _sandbox_mode: SandboxMode,
        _network_access: NetworkAccess,
        _mode: CommandMode,
        _output: CommandOutputSink,
        _authorization: &'a CommandAuthorization,
    ) -> BoxFuture<'a, Result<Option<CommandOutput>>> {
        Box::pin(async { Ok(None) })
    }
}

fn file_changes_unsupported() -> Error {
    Error::Sandbox("backend does not support checked file changes".into())
}

/// Result of reading a file whose type is sniffed from its opening bytes.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReadFileContent {
    /// Valid UTF-8 text bounded by the text read limit.
    Text(String),
    /// Image bytes detected by header format, bounded by the binary read limit.
    Image(Vec<u8>),
}

/// One bounded UTF-8 line slice read from a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextLineRange {
    /// Extracted UTF-8 lines with their original line endings.
    pub text: String,
    /// 1-based line number of the first returned line (`0` when the file is empty).
    pub start_line: usize,
    /// 1-based line number of the last returned line (`0` when the file is empty).
    pub end_line: usize,
    /// Whether additional lines exist after `end_line`.
    pub has_more: bool,
    /// Whether reading stopped because the byte budget filled before `limit`.
    pub truncated_by_bytes: bool,
}

/// One checked file mutation. Each variant names the state it expects, so a change prepared
/// before an await never overwrites a concurrent edit.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileChange {
    /// Creates a file that must not exist, with any missing parent directories.
    Create {
        /// The new file's path.
        path: String,
        /// The new file's contents.
        content: String,
    },
    /// Replaces a regular file that still holds `expected`, optionally moving it to a
    /// `destination` that must not exist. The file keeps its permissions.
    Update {
        /// The existing file's path.
        path: String,
        /// The contents the file must still hold.
        expected: String,
        /// The replacement contents.
        content: String,
        /// The new path, when the file moves.
        destination: Option<String>,
    },
    /// Removes a regular file that still holds `expected`.
    Delete {
        /// The existing file's path.
        path: String,
        /// The contents the file must still hold.
        expected: String,
    },
}

/// Why a file change failed, and what it left behind.
#[derive(Debug)]
#[non_exhaustive]
pub enum FileChangeFailure {
    /// Nothing was changed.
    Unapplied(Error),
    /// A move created its destination, but its source remains.
    SourceRemains {
        /// The created destination.
        destination: String,
        /// Why the source was not removed.
        error: Error,
    },
    /// The change may have landed: it became visible but could not be made durable, or its
    /// worker stopped without reporting.
    Uncertain(Error),
}

impl From<Error> for FileChangeFailure {
    fn from(error: Error) -> Self {
        Self::Unapplied(error)
    }
}

impl From<FileChangeFailure> for Error {
    fn from(failure: FileChangeFailure) -> Self {
        match failure {
            FileChangeFailure::Unapplied(error)
            | FileChangeFailure::SourceRemains { error, .. }
            | FileChangeFailure::Uncertain(error) => error,
        }
    }
}

impl FileChange {
    /// Returns the bytes this change writes.
    #[must_use]
    pub const fn written_bytes(&self) -> usize {
        match self {
            Self::Create { content, .. } | Self::Update { content, .. } => content.len(),
            Self::Delete { .. } => 0,
        }
    }
}

/// Fills a test backend's required file methods, and `execute` when asked, with bodies a
/// test never reaches.
#[cfg(test)]
macro_rules! unreachable_backend_methods {
    () => {
        fn read<'a>(
            &'a self,
            _: &'a str,
            _: $crate::backend::sandbox::SandboxMode,
        ) -> $crate::BoxFuture<'a, $crate::Result<String>> {
            Box::pin(async { unreachable!() })
        }

        fn read_bytes<'a>(
            &'a self,
            _: &'a str,
            _: usize,
            _: $crate::backend::sandbox::SandboxMode,
        ) -> $crate::BoxFuture<'a, $crate::Result<Vec<u8>>> {
            Box::pin(async { unreachable!() })
        }

        fn write<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: $crate::backend::sandbox::SandboxMode,
        ) -> $crate::BoxFuture<'a, $crate::Result<()>> {
            Box::pin(async { unreachable!() })
        }
    };
    (execute) => {
        $crate::backend::sandbox::unreachable_backend_methods!();

        fn execute<'a>(
            &'a self,
            _: &'a str,
            _: $crate::backend::sandbox::SandboxMode,
            _: $crate::backend::sandbox::NetworkAccess,
            _: $crate::backend::sandbox::CommandMode,
            _: $crate::backend::sandbox::CommandOutputSink,
        ) -> $crate::BoxFuture<'a, $crate::Result<$crate::backend::sandbox::CommandOutput>> {
            Box::pin(async { unreachable!() })
        }
    };
}
#[cfg(test)]
pub(crate) use unreachable_backend_methods;

/// A browser owned outside the worker and its assigned page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopBrowserPage {
    /// A loopback browser endpoint or a scoped local Unix page endpoint.
    pub endpoint: String,
    /// The exact remote page target; local Unix endpoints expose one page only.
    pub target_id: Option<String>,
}
