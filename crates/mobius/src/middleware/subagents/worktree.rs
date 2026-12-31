//! Default per-subagent Git worktree lifecycle.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backend::checkpoint::CheckpointStore;
use crate::{Error, Result, SessionId};

pub(super) const WORKTREE_KEY: &str = "subagents.worktree";

const WORKTREES_RELATIVE_DIR: &str = ".mobius/worktrees";

const GIT_SAFE_ARGS: [&str; 7] = [
    "--no-pager",
    "-c",
    "safe.bareRepository=explicit",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
];

const GIT_ENVIRONMENT: [(&str, &str); 4] = [
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("LC_ALL", "C"),
];

const REPOSITORY_LOCAL_GIT_ENVIRONMENT: [&str; 17] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// Durable metadata describing one subagent's isolated Git worktree.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorktreeRecord {
    /// Working directory bound as the subagent's sandbox root (matches parent's repo subdir).
    pub(super) path: PathBuf,
    /// Top-level Git worktree directory registered with `git worktree`.
    pub(super) worktree_root: PathBuf,
    /// Shared `.git` common directory mounted writable so commits/branches work.
    pub(super) git_common_dir: PathBuf,
    /// Branch checked out for this subagent.
    pub(super) branch: Arc<str>,
}

impl WorktreeRecord {
    pub(super) fn read(metadata: &BTreeMap<String, Value>) -> Result<Option<Self>> {
        let Some(value) = metadata.get(WORKTREE_KEY) else {
            return Ok(None);
        };
        Ok(Some(Deserialize::deserialize(value)?))
    }

    pub(super) fn write_into(&self, metadata: &mut BTreeMap<String, Value>) -> Result<()> {
        metadata.insert(WORKTREE_KEY.into(), serde_json::to_value(self)?);
        Ok(())
    }
}

fn git_command(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(cwd);
    command.envs(GIT_ENVIRONMENT);
    for name in REPOSITORY_LOCAL_GIT_ENVIRONMENT {
        command.env_remove(name);
    }
    command.args(GIT_SAFE_ARGS);
    command
}

fn run_git_stdout(cwd: &Path, args: &[&str]) -> Result<Option<String>> {
    let output = match git_command(cwd).args(args).output() {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !output.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|error| Error::Sandbox(format!("git output was not UTF-8: {error}")))?;
    Ok(Some(text.trim().to_owned()))
}

fn resolve_path(base: &Path, raw: &str) -> Result<PathBuf> {
    let candidate = Path::new(raw);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    };
    Ok(fs::canonicalize(resolved)?)
}

fn ensure_worktrees_dir(repo_root: &Path) -> Result<PathBuf> {
    let dir = repo_root.join(WORKTREES_RELATIVE_DIR);
    fs::create_dir_all(&dir)?;
    let ignore_path = dir.join(".gitignore");
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    match options.open(&ignore_path) {
        Ok(mut file) => file.write_all(b"*\n")?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    Ok(fs::canonicalize(&dir)?)
}

fn short_id(session_id: &SessionId) -> &str {
    crate::truncate_utf8(session_id.as_str(), 8)
}

fn create_worktree_sync(
    parent_workspace: &Path,
    session_id: &SessionId,
    task_name: &str,
) -> Result<Option<WorktreeRecord>> {
    let canonical_parent = fs::canonicalize(parent_workspace)?;
    // Silently fall back to the shared workspace when not inside a Git repo or HEAD is unborn.
    if run_git_stdout(
        &canonical_parent,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
    )?
    .is_none()
    {
        return Ok(None);
    }
    let Some(common_raw) = run_git_stdout(&canonical_parent, &["rev-parse", "--git-common-dir"])?
    else {
        return Ok(None);
    };
    let Some(toplevel_raw) = run_git_stdout(&canonical_parent, &["rev-parse", "--show-toplevel"])?
    else {
        return Ok(None);
    };
    let git_common_dir = resolve_path(&canonical_parent, &common_raw)?;
    let toplevel = resolve_path(&canonical_parent, &toplevel_raw)?;
    let relative_prefix = canonical_parent
        .strip_prefix(&toplevel)
        .unwrap_or_else(|_| Path::new(""));

    // Keep all nested worktrees flat under the main repository's `.mobius/worktrees/`.
    let main_repo_root = if git_common_dir.file_name() == Some(OsStr::new(".git")) {
        git_common_dir.parent().unwrap_or(&toplevel)
    } else {
        &toplevel
    };
    let worktrees_dir = ensure_worktrees_dir(main_repo_root)?;
    let worktree_root = worktrees_dir.join(session_id.as_str());
    let branch: Arc<str> = format!("mobius/{task_name}-{}", short_id(session_id)).into();

    let output = git_command(&canonical_parent)
        .args(["worktree", "add", "-b", &branch])
        .arg(&worktree_root)
        .arg("HEAD")
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Sandbox(format!(
            "failed to create subagent git worktree: {}",
            stderr.trim()
        )));
    }
    let canonical_worktree_root = fs::canonicalize(&worktree_root)?;
    let child_path = if relative_prefix.as_os_str().is_empty() {
        fs::canonicalize(&canonical_worktree_root)?
    } else {
        let nested = canonical_worktree_root.join(relative_prefix);
        if nested.is_dir() {
            fs::canonicalize(nested)?
        } else {
            fs::canonicalize(&canonical_worktree_root)?
        }
    };
    Ok(Some(WorktreeRecord {
        path: child_path,
        worktree_root: canonical_worktree_root,
        git_common_dir,
        branch,
    }))
}

fn remove_worktree_sync(record: &WorktreeRecord) -> Result<()> {
    let repo_cwd = record
        .git_common_dir
        .parent()
        .filter(|parent| parent.is_dir())
        .unwrap_or(&record.git_common_dir);
    if repo_cwd.is_dir() {
        let output = git_command(repo_cwd)
            .args(["worktree", "remove", "--force"])
            .arg(&record.worktree_root)
            .output();
        if let Ok(output) = output
            && !output.status.success()
            && record.worktree_root.exists()
        {
            fs::remove_dir_all(&record.worktree_root)?;
        }
        if let Err(error) = git_command(repo_cwd).args(["worktree", "prune"]).output() {
            tracing::warn!(%error, "failed to prune subagent git worktrees");
        }
    } else if record.worktree_root.exists() {
        fs::remove_dir_all(&record.worktree_root)?;
    }
    Ok(())
}

/// Creates a Git worktree branched from `parent_workspace`'s `HEAD`, or returns `Ok(None)`
/// when `parent_workspace` is not a Git repository with a valid `HEAD`.
pub(super) async fn create_worktree(
    parent_workspace: PathBuf,
    session_id: SessionId,
    task_name: String,
) -> Result<Option<WorktreeRecord>> {
    tokio::task::spawn_blocking(move || {
        create_worktree_sync(&parent_workspace, &session_id, &task_name)
    })
    .await
    .map_err(|error| Error::Sandbox(format!("worktree setup task failed: {error}")))?
}

/// Removes one subagent Git worktree best-effort.
pub(super) async fn remove_worktree(record: WorktreeRecord) -> Result<()> {
    tokio::task::spawn_blocking(move || remove_worktree_sync(&record))
        .await
        .map_err(|error| Error::Sandbox(format!("worktree cleanup task failed: {error}")))?
}

/// Removes any Git worktrees recorded in the checkpoints of `session_ids`.
/// # Errors
///
/// Returns an error if checkpoint loading or worktree removal fails.
pub async fn cleanup_worktrees(
    checkpoints: &dyn CheckpointStore,
    session_ids: &[SessionId],
) -> Result<()> {
    let mut records = Vec::new();
    for session_id in session_ids {
        let Some(checkpoint) = checkpoints.load(session_id).await? else {
            continue;
        };
        if let Some(record) = WorktreeRecord::read(&checkpoint.metadata)? {
            records.push(record);
        }
    }
    if records.is_empty() {
        return Ok(());
    }
    tokio::task::spawn_blocking(move || {
        let mut errors = Vec::new();
        for record in &records {
            if let Err(error) = remove_worktree_sync(record) {
                errors.push(format!("{}: {error}", record.worktree_root.display()));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(Error::Sandbox(format!(
                "failed to remove subagent worktrees: {}",
                errors.join("; ")
            )))
        }
    })
    .await
    .map_err(|error| Error::Sandbox(format!("worktree cleanup task failed: {error}")))?
}
