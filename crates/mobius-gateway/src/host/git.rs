use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path};
use std::pin::pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use mobius::backend::sandbox::CommandOutput;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;
use url::Url;

use crate::sandbox::{GatewaySandbox, GitOperation};
use crate::wire::{DiffTotals, GitDiffScope, GitStatus, MAX_FRAME_BYTES};

use super::Rejection;

// JSON can expand control bytes sixfold; one eighth leaves room for frame metadata.
const MAX_GIT_DIFF_BYTES: usize = MAX_FRAME_BYTES / 8;
const UNTRACKED_TOTALS_CONCURRENCY: usize = 8;
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CREDENTIAL_TARGET_BYTES: usize = 2 * 1024;
const MAX_CREDENTIAL_USERNAME_BYTES: usize = 512;
const MAX_CREDENTIAL_TOKEN_BYTES: usize = 16 * 1024;
const MAX_CREDENTIAL_OUTPUT_BYTES: usize = 32 * 1024;

pub(crate) async fn probe_credential(
    target: &str,
) -> std::result::Result<Option<String>, Rejection> {
    let target = credential_target(target)?;
    credential_fill(&target, None).await
}

pub(crate) async fn approve_credential(
    target: &str,
    username: &str,
    token: &str,
) -> std::result::Result<String, Rejection> {
    let target = credential_target(target)?;
    let username = credential_field(username, MAX_CREDENTIAL_USERNAME_BYTES, "username")?;
    let token = credential_field(token, MAX_CREDENTIAL_TOKEN_BYTES, "token")?;
    let input = credential_input(&target, Some(username), Some(token));
    if run_credential("approve", &input, Stdio::null())
        .await?
        .is_none()
    {
        return Err(credential_error(
            "the host Git credential helper rejected the credential",
        ));
    }
    credential_fill(&target, Some(username))
        .await?
        .ok_or_else(|| {
            credential_error("the host has no usable Git credential helper for this HTTPS target")
        })
}

async fn credential_fill(
    target: &str,
    username: Option<&str>,
) -> std::result::Result<Option<String>, Rejection> {
    let Some(mut output) = run_credential(
        "fill",
        &credential_input(target, username, None),
        Stdio::piped(),
    )
    .await?
    else {
        return Ok(None);
    };
    let username = parse_credential_username(target, &output);
    output.fill(0);
    username.map(Some)
}

async fn run_credential(
    operation: &str,
    input: &[u8],
    stdout: Stdio,
) -> std::result::Result<Option<Vec<u8>>, Rejection> {
    let mut child = credential_command(operation)
        .stdout(stdout)
        .spawn()
        .map_err(|error| {
            credential_error(format!("the host Git command is unavailable: {error}"))
        })?;
    let result = tokio::time::timeout(GIT_TIMEOUT, async {
        write_credential_input(&mut child, input).await?;
        let mut output = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            output.reserve_exact(MAX_CREDENTIAL_OUTPUT_BYTES + 1);
            stdout
                .take((MAX_CREDENTIAL_OUTPUT_BYTES + 1) as u64)
                .read_to_end(&mut output)
                .await
                .map_err(|error| {
                    credential_error(format!(
                        "failed to read the host Git credential response: {error}"
                    ))
                })?;
            if output.len() > MAX_CREDENTIAL_OUTPUT_BYTES {
                output.fill(0);
                kill_child(&mut child).await;
                return Err(credential_error(
                    "the host Git credential helper returned invalid data",
                ));
            }
        }
        let status = child.wait().await.map_err(|error| {
            credential_error(format!("the host Git credential command failed: {error}"))
        })?;
        if status.success() {
            Ok(Some(output))
        } else {
            output.fill(0);
            Ok(None)
        }
    })
    .await;
    match result {
        Ok(result) => result,
        Err(elapsed) => {
            kill_child(&mut child).await;
            Err(timeout(elapsed))
        }
    }
}

fn credential_command(operation: &str) -> Command {
    let mut command = Command::from(crate::git::command(crate::git::Environment::Inherited));
    command
        .args([
            "--no-pager",
            "-c",
            "safe.bareRepository=explicit",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "credential.interactive=never",
            "credential",
            operation,
        ])
        .current_dir("/")
        .env("GIT_ASKPASS", "/usr/bin/false")
        .env("SSH_ASKPASS", "/usr/bin/false")
        .env("GCM_INTERACTIVE", "Never")
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn write_credential_input(
    child: &mut tokio::process::Child,
    input: &[u8],
) -> std::result::Result<(), Rejection> {
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| credential_error("failed to open the host Git credential input"))?;
    stdin.write_all(input).await.map_err(|error| {
        credential_error(format!(
            "failed to send the credential to host Git: {error}"
        ))
    })?;
    drop(stdin);
    Ok(())
}

fn credential_target(value: &str) -> std::result::Result<String, Rejection> {
    let value = value.trim();
    if !crate::single_line_field(value, MAX_CREDENTIAL_TARGET_BYTES) {
        return Err(invalid_credential("enter a valid HTTPS Git host or URL"));
    }
    let prefixed;
    let candidate = if value.contains("://") {
        value
    } else {
        prefixed = format!("https://{value}");
        &prefixed
    };
    let url = Url::parse(candidate).map_err(|error| {
        invalid_credential(format!("enter a valid HTTPS Git host or URL: {error}"))
    })?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid_credential(
            "Git credentials require an HTTPS host or URL without embedded credentials, query, or fragment",
        ));
    }
    Ok(url.into())
}

fn credential_field<'a>(
    value: &'a str,
    max_bytes: usize,
    label: &str,
) -> std::result::Result<&'a str, Rejection> {
    if !crate::single_line_field(value, max_bytes) {
        return Err(invalid_credential(format!("enter a valid Git {label}")));
    }
    Ok(value)
}

fn credential_input(target: &str, username: Option<&str>, token: Option<&str>) -> Vec<u8> {
    let mut input = format!("url={target}\n").into_bytes();
    if let Some(username) = username {
        input.extend_from_slice(b"username=");
        input.extend_from_slice(username.as_bytes());
        input.push(b'\n');
    }
    if let Some(token) = token {
        input.extend_from_slice(b"password=");
        input.extend_from_slice(token.as_bytes());
        input.push(b'\n');
    }
    input.push(b'\n');
    input
}

fn parse_credential_username(
    target: &str,
    output: &[u8],
) -> std::result::Result<String, Rejection> {
    if output.is_empty() || output.contains(&b'\0') || output.contains(&b'\r') {
        return Err(invalid_credential_output());
    }
    let record = if let Some(end) = output.windows(2).position(|bytes| bytes == b"\n\n") {
        if end + 2 != output.len() {
            return Err(invalid_credential_output());
        }
        output.get(..end).ok_or_else(invalid_credential_output)?
    } else {
        output.trim_suffix(b"\n")
    };
    let target = Url::parse(target).map_err(invalid_credential_detail)?;
    let authority;
    let hostname = target.host_str().ok_or_else(invalid_credential_output)?;
    let expected_host = match target.port() {
        Some(port) => {
            authority = format!("{hostname}:{port}");
            authority.as_str()
        }
        None => hostname,
    };
    let expected_path = target.path().trim_start_matches('/').as_bytes();
    let mut protocol = None;
    let mut host = None;
    let mut path = None;
    let mut username = None;
    let mut password = None;
    for line in record.split(|byte| *byte == b'\n') {
        let mut parts = line.splitn(2, |byte| *byte == b'=');
        let (Some(key), Some(value)) = (parts.next(), parts.next()) else {
            return Err(invalid_credential_output());
        };
        if key.is_empty() {
            return Err(invalid_credential_output());
        }
        match key {
            b"protocol" => set_credential_field(&mut protocol, value)?,
            b"host" => set_credential_field(&mut host, value)?,
            b"path" => set_credential_field(&mut path, value)?,
            b"username" => set_credential_field(&mut username, value)?,
            b"password" => set_credential_field(&mut password, value)?,
            b"url" | b"credential" => return Err(invalid_credential_output()),
            _ => {}
        }
    }
    if protocol != Some(b"https".as_slice())
        || host != Some(expected_host.as_bytes())
        || path.is_some_and(|path| path.trim_prefix(b"/") != expected_path)
        || password.is_none_or(|password| {
            password.is_empty() || password.len() > MAX_CREDENTIAL_TOKEN_BYTES
        })
    {
        return Err(invalid_credential_output());
    }
    let username = username.ok_or_else(invalid_credential_output)?;
    if username.is_empty() || username.len() > MAX_CREDENTIAL_USERNAME_BYTES {
        return Err(invalid_credential_output());
    }
    let username = std::str::from_utf8(username).map_err(invalid_credential_detail)?;
    if username.chars().any(char::is_control) {
        return Err(invalid_credential_output());
    }
    Ok(username.to_owned())
}

fn set_credential_field<'a>(
    field: &mut Option<&'a [u8]>,
    value: &'a [u8],
) -> std::result::Result<(), Rejection> {
    if field.replace(value).is_some() {
        return Err(invalid_credential_output());
    }
    Ok(())
}

pub(super) async fn status(sandbox: &GatewaySandbox) -> Option<GitStatus> {
    tokio::time::timeout(GIT_TIMEOUT, status_inner(sandbox.git_operation()))
        .await
        .ok()?
        .ok()
}

pub(super) async fn switch_branch(
    sandbox: &GatewaySandbox,
    branch: &str,
) -> std::result::Result<(), Rejection> {
    tokio::time::timeout(GIT_TIMEOUT, switch_branch_inner(sandbox, branch))
        .await
        .map_err(timeout)?
}

async fn status_inner(git: GitOperation<'_>) -> std::result::Result<GitStatus, Rejection> {
    let (current, branches) = tokio::join!(
        output(&git, &["branch", "--show-current"]),
        output(
            &git,
            &["for-each-ref", "--format=%(refname)", "refs/heads/"]
        )
    );
    let current = successful_output(current?, "reading the current Git branch failed")?;
    let branches = successful_output(branches?, "listing local Git branches failed")?;
    let mut branches = String::from_utf8_lossy(&branches)
        .lines()
        .map(|branch| branch.strip_prefix("refs/heads/").map(str::to_owned))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid_branch_output)?;
    branches.sort_unstable();
    branches.dedup();
    Ok(GitStatus {
        current_branch: String::from_utf8_lossy(&current).trim().into(),
        branches,
    })
}

async fn switch_branch_inner(
    sandbox: &GatewaySandbox,
    branch: &str,
) -> std::result::Result<(), Rejection> {
    if !status_inner(sandbox.git_operation())
        .await?
        .branches
        .iter()
        .any(|candidate| candidate == branch)
    {
        return Err(unknown_branch());
    }
    let output = sandbox
        .switch_git_branch(branch)
        .await
        .map_err(error_rejection)?;
    if output.exit_code == 0 {
        Ok(())
    } else {
        Err(failure("switching Git branches failed", &output.stderr))
    }
}

pub(crate) struct DisplayDiff {
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

pub(super) async fn diff(
    sandbox: &GatewaySandbox,
    workspace: &Path,
    scope: GitDiffScope,
) -> std::result::Result<DisplayDiff, Rejection> {
    let mut diff = tokio::time::timeout(
        GIT_TIMEOUT,
        diff_inner(sandbox.git_operation(), workspace, scope, false),
    )
    .await
    .map_err(timeout)??;
    let truncated = truncate_diff(&mut diff, MAX_GIT_DIFF_BYTES);
    Ok(DisplayDiff {
        text: String::from_utf8_lossy_owned(diff),
        truncated,
    })
}

/// Exact line totals, independent of the display patch budget.
pub(super) async fn diff_totals(
    sandbox: &GatewaySandbox,
    workspace: &Path,
    scope: GitDiffScope,
) -> std::result::Result<DiffTotals, Rejection> {
    let numstat = tokio::time::timeout(
        GIT_TIMEOUT,
        diff_inner(sandbox.git_operation(), workspace, scope, true),
    )
    .await
    .map_err(timeout)??;
    Ok(numstat_totals(&numstat))
}

/// Runs the scope's diff as a patch or, with `numstat`, as per-file line counts.
async fn diff_inner(
    git: GitOperation<'_>,
    workspace: &Path,
    scope: GitDiffScope,
    numstat: bool,
) -> std::result::Result<Vec<u8>, Rejection> {
    const PATCH: [&str; 3] = ["--no-ext-diff", "--no-color", "--no-textconv"];
    const NUMSTAT: [&str; 4] = ["--numstat", "--no-ext-diff", "--no-color", "--no-textconv"];
    let flags: &[&str] = if numstat { &NUMSTAT } else { &PATCH };
    let repository = output(
        &git,
        &["rev-parse", "--is-inside-work-tree", "--show-object-format"],
    )
    .await?;
    if repository.exit_code != 0 {
        if repository.stderr.contains("not a git repository") {
            return Ok(Vec::new());
        }
        return Err(failure(
            "checking the Git workspace failed",
            &repository.stderr,
        ));
    }
    if !repository.stdout.starts_with("true\n") {
        return Ok(Vec::new());
    }

    let mut diff = match scope {
        GitDiffScope::Staged => successful_output(
            output(&git, &[&["diff", "--cached"], flags, &["--"]].concat()).await?,
            "staged git diff failed",
        )?,
        GitDiffScope::Unstaged => successful_output(
            output(&git, &[&["diff"], flags, &["--"]].concat()).await?,
            "unstaged git diff failed",
        )?,
        GitDiffScope::Committed => {
            let head = output(&git, &["rev-parse", "--verify", "--quiet", "HEAD"]).await?;
            if head.exit_code != 0 {
                Vec::new()
            } else {
                successful_output(
                    output(
                        &git,
                        &[&["show", "--format="], flags, &["HEAD", "--"]].concat(),
                    )
                    .await?,
                    "committed git diff failed",
                )?
            }
        }
    };

    if scope == GitDiffScope::Unstaged {
        append_untracked(
            &git,
            workspace,
            &mut diff,
            flags,
            numstat,
            repository.stdout == "true\nsha1\n",
        )
        .await?;
    }
    Ok(diff)
}

async fn append_untracked(
    git: &GitOperation<'_>,
    workspace: &Path,
    diff: &mut Vec<u8>,
    flags: &[&str],
    numstat: bool,
    sha1: bool,
) -> std::result::Result<(), Rejection> {
    let untracked = successful_output(
        output(
            git,
            &["ls-files", "--others", "--exclude-standard", "-z", "--"],
        )
        .await?,
        "listing untracked files failed",
    )?;
    // Only the display patch has a budget, so it starts each file only after checking it.
    // Counts must cover every file, so they may run ahead; patches still arrive in order.
    let concurrency = if numstat {
        UNTRACKED_TOTALS_CONCURRENCY
    } else {
        1
    };
    let untracked = std::str::from_utf8(&untracked).map_err(error_rejection)?;
    if untracked.is_empty() || (!numstat && diff.len() >= MAX_GIT_DIFF_BYTES) {
        return Ok(());
    }
    let header_config = [
        "config",
        "--name-only",
        "--get-regexp",
        r"^(core\.abbrev|diff\.(noprefix|mnemonicprefix|srcprefix|dstprefix))$",
    ];
    // Git exits with 1 when no custom patch header settings match.
    let direct = numstat || (sha1 && output(git, &header_config).await?.exit_code == 1);
    let paths: Vec<_> = untracked.split_terminator('\0').collect();
    for batch in paths.chunks(64) {
        if !numstat && diff.len() >= MAX_GIT_DIFF_BYTES {
            break;
        }
        // Git owns attribute-driven conversions, binary overrides and custom diff drivers.
        let attrs = successful_output(
            output(git, &[&["check-attr", "-z", "--all", "--"], batch].concat()).await?,
            "reading untracked file attributes failed",
        )?;
        let attributed: std::collections::HashSet<_> =
            attrs.split(|b| *b == 0).step_by(3).collect();
        let files = batch
            .iter()
            .map(|&path| {
                (
                    path.to_owned(),
                    direct && !attributed.contains(path.as_bytes()),
                )
            })
            .collect::<Vec<_>>();
        let mut patches = pin!(
            stream::iter(files)
                .map(|(path, direct)| async move {
                    untracked_patch(git, workspace, &path, flags, numstat, direct).await
                })
                .buffered(concurrency)
        );
        while numstat || diff.len() < MAX_GIT_DIFF_BYTES {
            let Some(patch) = patches.try_next().await? else {
                break;
            };
            if let Some(patch) = patch
                && !is_binary_diff(&patch)
            {
                append_diff(diff, &patch);
            }
        }
    }
    Ok(())
}

/// Diffs one untracked path, skipping missing files, binary data and non-regular files.
async fn untracked_patch(
    git: &GitOperation<'_>,
    workspace: &Path,
    path: &str,
    flags: &[&str],
    numstat: bool,
    direct: bool,
) -> std::result::Result<Option<Vec<u8>>, Rejection> {
    let relative = Path::new(path);
    if !safe_path(relative) {
        return Err(invalid_path());
    }
    let metadata = match tokio::fs::symlink_metadata(workspace.join(relative)).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error_rejection(error)),
    };
    if !metadata.file_type().is_file() {
        return Ok(None);
    }
    if direct
        && usize::try_from(metadata.len()).is_ok_and(|len| len <= MAX_GIT_DIFF_BYTES)
        && path
            .bytes()
            .all(|b| (b' '..=b'~').contains(&b) && !matches!(b, b'"' | b'\\'))
    {
        match git.read_untracked(path, MAX_GIT_DIFF_BYTES).await {
            Ok(bytes) => {
                if bytes.iter().take(8000).any(|b| *b == 0) {
                    return Ok(None);
                }
                // core.autocrlf can normalize even paths with no attributes.
                if !bytes.contains(&b'\r') {
                    let executable = metadata.permissions().mode() & 0o100 != 0;
                    if let Some(patch) = new_file_diff(path, &bytes, executable, numstat) {
                        return Ok(Some(patch));
                    }
                }
            }
            Err(error) => {
                tracing::debug!(%error, path, "direct untracked read fell back to git diff");
                match tokio::fs::symlink_metadata(workspace.join(relative)).await {
                    Ok(current) if !current.file_type().is_file() => return Ok(None),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    _ => {}
                }
            }
        }
    }
    untracked_diff(git, path, flags).await.map(Some)
}

fn new_file_diff(path: &str, bytes: &[u8], executable: bool, numstat: bool) -> Option<Vec<u8>> {
    use aws_lc_rs::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY};
    use std::io::Write as _;

    let lines = bytes.split_inclusive(|b| *b == b'\n').count();
    if numstat {
        let mut row = Vec::with_capacity(path.len().saturating_add(32));
        writeln!(row, "{lines}\t0\t/dev/null => {path}").ok()?;
        return Some(row);
    }
    let mut blob = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    let mut header = [0_u8; 32];
    let mut cursor = std::io::Cursor::new(header.as_mut_slice());
    write!(cursor, "blob {}\0", bytes.len()).ok()?;
    let header_len = usize::try_from(cursor.position()).ok()?;
    blob.update(header.get(..header_len)?);
    blob.update(bytes);
    let hash = blob.finish();
    let [a, b, c, d, ..] = hash.as_ref() else {
        return None;
    };
    let mode = if executable { "100755" } else { "100644" };
    let mut patch = Vec::with_capacity(
        bytes
            .len()
            .saturating_add(lines)
            .saturating_add(path.len().saturating_mul(3))
            .saturating_add(160),
    );
    write!(
        patch,
        "diff --git a/{path} b/{path}\nnew file mode {mode}\nindex 0000000..{a:02x}{b:02x}{c:02x}{:x}\n",
        d >> 4
    )
    .ok()?;
    if lines != 0 {
        let tab = if path.contains(' ') { "\t" } else { "" };
        write!(patch, "--- /dev/null\n+++ b/{path}{tab}\n@@ -0,0 +1").ok()?;
        if lines > 1 {
            write!(patch, ",{lines}").ok()?;
        }
        patch.extend_from_slice(b" @@\n");
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            patch.push(b'+');
            patch.extend_from_slice(line);
        }
        if !bytes.ends_with(b"\n") {
            patch.extend_from_slice(b"\n\\ No newline at end of file\n");
        }
    }
    Some(patch)
}

async fn output(
    git: &GitOperation<'_>,
    args: &[&str],
) -> std::result::Result<CommandOutput, Rejection> {
    git.execute(args).await.map_err(error_rejection)
}

async fn untracked_diff(
    git: &GitOperation<'_>,
    path: &str,
    flags: &[&str],
) -> std::result::Result<Vec<u8>, Rejection> {
    let command = [&["diff"], flags, &["--no-index", "--", "/dev/null", path]].concat();
    let output = output(git, &command).await?;
    if matches!(output.exit_code, 0 | 1) {
        Ok(output.stdout.into_bytes())
    } else {
        Err(failure("untracked git diff failed", &output.stderr))
    }
}

fn successful_output(
    output: CommandOutput,
    failure_message: &str,
) -> std::result::Result<Vec<u8>, Rejection> {
    if output.exit_code == 0 {
        Ok(output.stdout.into_bytes())
    } else {
        Err(failure(failure_message, &output.stderr))
    }
}

fn append_diff(target: &mut Vec<u8>, patch: &[u8]) {
    if patch.is_empty() {
        return;
    }
    if !target.is_empty() && !target.ends_with(b"\n") {
        target.push(b'\n');
    }
    target.extend_from_slice(patch);
}

fn truncate_diff(diff: &mut Vec<u8>, max_bytes: usize) -> bool {
    if diff.len() <= max_bytes {
        return false;
    }
    // Room for a rewritten header, which can be longer than the one it replaces.
    let content_bytes = max_bytes.saturating_sub(64);
    let cut = diff
        .get(..content_bytes)
        .and_then(|content| content.iter().rposition(|byte| *byte == b'\n'))
        .map_or(0, |index| index + 1);
    diff.truncate(cut);
    let file_start = diff
        .windows(12)
        .rposition(|window| window == b"\ndiff --git ")
        .map_or(0, |index| index + 1);
    let file = diff.get(file_start..).unwrap_or_default();
    let last_header = file.windows(4).rposition(|window| window == b"\n@@ ");
    let Some(header) = last_header
        .map(|index| file_start + index + 1)
        .or_else(|| file.starts_with(b"@@ ").then_some(file_start))
    else {
        // The cut landed in a file header; keep only the preceding complete files.
        diff.truncate(file_start);
        return true;
    };
    let header_end = diff
        .get(header..)
        .and_then(|rest| rest.iter().position(|byte| *byte == b'\n'))
        .map_or(diff.len(), |end| header + end + 1);
    let (mut old, mut new) = (0_usize, 0_usize);
    for line in diff
        .get(header_end..)
        .unwrap_or_default()
        .split(|byte| *byte == b'\n')
    {
        match line.first() {
            Some(b' ') => (old, new) = (old + 1, new + 1),
            Some(b'-') => old += 1,
            Some(b'+') => new += 1,
            _ => {}
        }
    }
    let line = String::from_utf8_lossy(diff.get(header..header_end).unwrap_or_default());
    let rewritten = rewrite_hunk_header(&line, old, new);
    if old + new == 0 {
        diff.truncate(header);
    } else if let Some(rewritten) = rewritten {
        diff.splice(header..header_end, rewritten.into_bytes());
    }
    true
}

fn rewrite_hunk_header(header: &str, old: usize, new: usize) -> Option<String> {
    let rest = header.strip_prefix("@@ -")?;
    let (old_range, rest) = rest.split_once(" +")?;
    let (new_range, context) = rest.split_once(" @@")?;
    Some(format!(
        "@@ -{},{old} +{},{new} @@{context}",
        old_range.split(',').next()?,
        new_range.split(',').next()?
    ))
}

/// Sums `added<TAB>deleted<TAB>path` lines; binary files report `-` and add nothing.
fn numstat_totals(numstat: &[u8]) -> DiffTotals {
    numstat
        .split(|byte| *byte == b'\n')
        .fold(DiffTotals::default(), |mut totals, line| {
            let mut counts = line
                .split(|byte| *byte == b'\t')
                .map(|count| std::str::from_utf8(count).ok()?.parse::<u64>().ok());
            if let (Some(Some(added)), Some(Some(deleted))) = (counts.next(), counts.next()) {
                totals.additions += added;
                totals.deletions += deleted;
            }
            totals
        })
}

fn safe_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn is_binary_diff(diff: &[u8]) -> bool {
    diff.split(|byte| *byte == b'\n')
        .any(|line| line.starts_with(b"Binary files "))
}

fn error_rejection(error: impl std::fmt::Display) -> Rejection {
    Rejection::new("git_error", error.to_string())
}

fn failure(prefix: &str, stderr: &str) -> Rejection {
    let detail = stderr.trim();
    Rejection::new(
        "git_error",
        if detail.is_empty() {
            prefix.into()
        } else {
            format!("{prefix}: {detail}")
        },
    )
}

fn timeout(elapsed: impl std::fmt::Display) -> Rejection {
    Rejection::new(
        "git_timeout",
        format!(
            "Git operation exceeded {} seconds: {elapsed}",
            GIT_TIMEOUT.as_secs()
        ),
    )
}

async fn kill_child(child: &mut tokio::process::Child) {
    if let Err(error) = child.kill().await {
        tracing::warn!(%error, "failed to stop the host Git credential command");
    }
}

fn invalid_credential(message: impl Into<Arc<str>>) -> Rejection {
    Rejection::new("invalid_git_credential", message)
}

fn credential_error(message: impl Into<Arc<str>>) -> Rejection {
    Rejection::new("git_credential_error", message)
}

fn invalid_credential_output() -> Rejection {
    credential_error("the host Git credential helper returned invalid data")
}

fn invalid_credential_detail(error: impl std::fmt::Display) -> Rejection {
    credential_error(format!(
        "the host Git credential helper returned invalid data: {error}"
    ))
}

fn unknown_branch() -> Rejection {
    Rejection::new(
        "unknown_git_branch",
        "the requested Git branch is not a local branch",
    )
}

fn invalid_branch_output() -> Rejection {
    Rejection::new("git_error", "Git returned an invalid local branch")
}

fn invalid_path() -> Rejection {
    Rejection::new("git_error", "Git returned an invalid untracked path")
}

#[cfg(test)]
mod tests;
