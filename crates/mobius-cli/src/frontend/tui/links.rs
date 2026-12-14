//! Parsing, validation, routing, and browser dispatch for clickable transcript links.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use url::Url;

use crate::frontend::terminal::{shorten_home, terminal_line};

const MAX_PATH_BYTES: usize = 4_096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FileTarget {
    pub(super) path: String,
    pub(super) line: Option<u32>,
    pub(super) column: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LinkTarget {
    Browser(String),
    File(FileTarget),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct RemoteFileTarget {
    pub(super) gateway_path: String,
    /// Workspace-relative path accepted by `WriteWorkspaceFile`, if editable.
    pub(super) write_path: Option<String>,
    pub(super) display_name: String,
    pub(super) display_path: String,
    pub(super) line: Option<u32>,
    pub(super) column: Option<u32>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FileOpenRoute {
    Local {
        path: PathBuf,
        display_name: String,
        display_path: String,
        line: Option<u32>,
        column: Option<u32>,
    },
    Remote(RemoteFileTarget),
    Unavailable(String),
}

/// Validates and classifies a Markdown link destination into a browser URL or file target.
pub(super) fn parse(href: &str) -> Option<LinkTarget> {
    if href.is_empty() || href.len() > MAX_PATH_BYTES || href.chars().any(char::is_control) {
        return None;
    }
    if has_web_scheme(href) {
        let url = Url::parse(href).ok()?;
        return matches!(url.scheme(), "http" | "https").then(|| LinkTarget::Browser(url.into()));
    }
    if has_file_scheme(href) {
        if !safe_file_href(href) {
            return None;
        }
        let url = Url::parse(href).ok()?;
        if url.scheme() != "file" || !matches!(url.host_str(), None | Some("" | "localhost")) {
            return None;
        }
        let location = url.fragment().and_then(parse_fragment_location);
        let path = url.to_file_path().ok()?.to_string_lossy().into_owned();
        if path.is_empty() || path.len() > MAX_PATH_BYTES || path.chars().any(char::is_control) {
            return None;
        }
        return Some(LinkTarget::File(FileTarget {
            path,
            line: location.map(|loc| loc.line),
            column: location.and_then(|loc| loc.column),
        }));
    }
    if href.starts_with('#') || href.starts_with('?') {
        return None;
    }
    let (without_fragment, fragment) = href
        .split_once('#')
        .map_or((href, None), |(base, frag)| (base, Some(frag)));
    let raw_base = without_fragment
        .split_once('?')
        .map_or(without_fragment, |(base, _)| base);
    if raw_base.is_empty() {
        return None;
    }
    let (raw_path, suffix_location) = split_line_suffix(raw_base);
    if raw_path.is_empty() || has_disallowed_colon(raw_path) || !safe_file_href(raw_path) {
        return None;
    }
    let decoded = decode_file_path(raw_path)?;
    if decoded.is_empty()
        || decoded.len() > MAX_PATH_BYTES
        || decoded.chars().any(char::is_control)
        || decoded.split(['/', '\\']).any(|segment| segment == "..")
    {
        return None;
    }
    let location = fragment
        .and_then(parse_fragment_location)
        .or(suffix_location);
    Some(LinkTarget::File(FileTarget {
        path: decoded,
        line: location.map(|loc| loc.line),
        column: location.and_then(|loc| loc.column),
    }))
}

/// Routes a validated file link either to a local filesystem path or through a remote gateway.
pub(super) fn route_file(
    target: FileTarget,
    workspace: Option<&Path>,
    local_gateway: bool,
) -> FileOpenRoute {
    let display_name = file_display_name(&target.path);
    let display_path = shorten_home(&target.path);
    if !local_gateway {
        let write_path = remote_write_path(&target.path, workspace);
        return FileOpenRoute::Remote(RemoteFileTarget {
            gateway_path: target.path,
            write_path,
            display_name,
            display_path,
            line: target.line,
            column: target.column,
        });
    }
    let Some(resolved) = resolve_local_path(&target.path, workspace) else {
        return FileOpenRoute::Unavailable(format!(
            "Cannot resolve {display_path} without a workspace"
        ));
    };
    match std::fs::metadata(&resolved) {
        Ok(metadata) if metadata.is_dir() => {
            FileOpenRoute::Unavailable(format!("Cannot open folder in editor: {display_path}"))
        }
        Ok(_) => FileOpenRoute::Local {
            path: resolved,
            display_name,
            display_path,
            line: target.line,
            column: target.column,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            FileOpenRoute::Unavailable(format!("File not found: {display_path}"))
        }
        Err(error) => FileOpenRoute::Unavailable(format!("Cannot open {display_path}: {error}")),
    }
}

/// Launches a validated `http://` or `https://` URL in the native system browser without
/// touching the terminal's stdio.
pub(super) fn open_browser(url: &str) -> Result<(), String> {
    if !matches!(parse(url), Some(LinkTarget::Browser(_))) {
        return Err("Only http:// and https:// links can be opened in a browser".into());
    }
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut cmd = Command::new("open");
        cmd.arg(url);
        cmd
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(url);
        cmd
    };
    #[cfg(windows)]
    let mut command = {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        cmd
    };
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Could not open browser: {error}"))?;
    if let Err(error) = std::thread::Builder::new()
        .name("mobius-open-browser".into())
        .spawn(move || {
            let _status = child.wait();
        })
    {
        drop(error);
    }
    Ok(())
}

/// Whether `gateway_endpoint` addresses the local machine's gateway.
pub(super) fn is_local_gateway(gateway_endpoint: &str) -> bool {
    gateway_endpoint
        .parse::<mobius_gateway::client::Endpoint>()
        .is_ok_and(|endpoint| endpoint.is_plaintext())
}

fn file_display_name(path: &str) -> String {
    let raw = Path::new(path)
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(path);
    terminal_line(raw)
}

fn resolve_local_path(path: &str, workspace: Option<&Path>) -> Option<PathBuf> {
    if let Some(rest) = path.strip_prefix("~/") {
        return Some(std::env::home_dir()?.join(rest));
    }
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        return Some(candidate.to_path_buf());
    }
    if let Some(workspace) = workspace {
        return Some(workspace.join(candidate));
    }
    std::env::current_dir().ok().map(|cwd| cwd.join(candidate))
}

fn remote_write_path(path: &str, workspace: Option<&Path>) -> Option<String> {
    if path.starts_with("~/") {
        return None;
    }
    let candidate = Path::new(path);
    let relative = if candidate.is_absolute() {
        candidate.strip_prefix(workspace?).ok()?
    } else {
        candidate
    };
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(value) if value != OsStr::new(".git") => {
                parts.push(value.to_str()?);
            }
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn has_web_scheme(href: &str) -> bool {
    href.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn has_file_scheme(href: &str) -> bool {
    href.split_once(':')
        .is_some_and(|(scheme, rest)| scheme.eq_ignore_ascii_case("file") && rest.starts_with("//"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TextLocation {
    line: u32,
    column: Option<u32>,
}

#[cfg(not(windows))]
fn has_disallowed_colon(path: &str) -> bool {
    path.contains(':')
}

#[cfg(windows)]
fn has_disallowed_colon(path: &str) -> bool {
    if !path.contains(':') {
        return false;
    }
    let mut chars = path.chars();
    let is_drive_prefix = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.next() == Some(':')
        && matches!(chars.next(), Some('/' | '\\'))
        && !chars.any(|c| c == ':');
    !is_drive_prefix
}

fn split_line_suffix(raw: &str) -> (&str, Option<TextLocation>) {
    let Some((prefix, last)) = raw.rsplit_once(':') else {
        return (raw, None);
    };
    let Ok(last_num) = last.parse::<u32>() else {
        return (raw, None);
    };
    if last_num == 0 || prefix.is_empty() {
        return (raw, None);
    }
    if let Some((path, line_str)) = prefix.rsplit_once(':')
        && !path.is_empty()
        && let Ok(line_num) = line_str.parse::<u32>()
        && line_num > 0
    {
        return (
            path,
            Some(TextLocation {
                line: line_num,
                column: Some(last_num),
            }),
        );
    }
    (
        prefix,
        Some(TextLocation {
            line: last_num,
            column: None,
        }),
    )
}

fn parse_fragment_location(fragment: &str) -> Option<TextLocation> {
    let start = fragment.split_once('-').map_or(fragment, |(head, _)| head);
    if let Some(rest) = start.strip_prefix(['L', 'l']) {
        if let Some((line_str, col_str)) = rest.split_once(['C', 'c', ':']) {
            let line = line_str.parse::<u32>().ok().filter(|&n| n > 0)?;
            let col = col_str.parse::<u32>().ok().filter(|&n| n > 0)?;
            return Some(TextLocation {
                line,
                column: Some(col),
            });
        }
        let line = rest.parse::<u32>().ok().filter(|&n| n > 0)?;
        return Some(TextLocation { line, column: None });
    }
    if let Some((line_str, col_str)) = start.split_once(':') {
        let line = line_str.parse::<u32>().ok().filter(|&n| n > 0)?;
        let col = col_str.parse::<u32>().ok().filter(|&n| n > 0)?;
        return Some(TextLocation {
            line,
            column: Some(col),
        });
    }
    let line = start.parse::<u32>().ok().filter(|&n| n > 0)?;
    Some(TextLocation { line, column: None })
}

fn decode_file_path(raw: &str) -> Option<String> {
    if let Some(rest) = raw.strip_prefix("~/") {
        let decoded = decode_relative_or_abs(rest, false)?;
        return Some(format!("~/{decoded}"));
    }
    decode_relative_or_abs(raw, raw.starts_with('/'))
}

fn decode_relative_or_abs(raw: &str, absolute: bool) -> Option<String> {
    let uri = Url::parse("file:///").ok()?.join(raw).ok()?;
    let decoded = uri.to_file_path().ok()?;
    let decoded = if absolute {
        decoded.as_path()
    } else {
        decoded.strip_prefix("/").ok()?
    };
    Some(decoded.to_string_lossy().into_owned())
}

/// Checks the URI before URL resolution can erase traversal segments or control bytes.
fn safe_file_href(href: &str) -> bool {
    let mut bytes = href.split(['#', '?']).next().unwrap_or_default().bytes();
    let (mut dots, mut only_dots) = (0_usize, true);
    while let Some(mut byte) = bytes.next() {
        if byte == b'%' {
            let Some(high) = bytes.next().and_then(|byte| char::from(byte).to_digit(16)) else {
                return false;
            };
            let Some(low) = bytes.next().and_then(|byte| char::from(byte).to_digit(16)) else {
                return false;
            };
            let Ok(decoded) = u8::try_from(high * 16 + low) else {
                return false;
            };
            byte = decoded;
        }
        if byte.is_ascii_control() {
            return false;
        }
        if matches!(byte, b'/' | b'\\') {
            if only_dots && dots == 2 {
                return false;
            }
            (dots, only_dots) = (0, true);
        } else if byte == b'.' {
            dots += 1;
        } else {
            only_dots = false;
        }
    }
    !(only_dots && dots == 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_file_links_anchors_line_numbers_and_web_urls() {
        assert_eq!(
            parse("docs/completion.md"),
            Some(LinkTarget::File(FileTarget {
                path: "docs/completion.md".into(),
                line: None,
                column: None,
            }))
        );
        assert_eq!(
            parse("proof-environments.md#inkling-replay"),
            Some(LinkTarget::File(FileTarget {
                path: "proof-environments.md".into(),
                line: None,
                column: None,
            }))
        );
        assert_eq!(
            parse("src/main.rs#L42-L55"),
            Some(LinkTarget::File(FileTarget {
                path: "src/main.rs".into(),
                line: Some(42),
                column: None,
            }))
        );
        assert_eq!(
            parse("src/main.rs#L42C7"),
            Some(LinkTarget::File(FileTarget {
                path: "src/main.rs".into(),
                line: Some(42),
                column: Some(7),
            }))
        );
        assert_eq!(
            parse("src/main.rs:88:12"),
            Some(LinkTarget::File(FileTarget {
                path: "src/main.rs".into(),
                line: Some(88),
                column: Some(12),
            }))
        );
        assert_eq!(
            parse("file:///tmp/hello%20world.md#L10"),
            Some(LinkTarget::File(FileTarget {
                path: "/tmp/hello world.md".into(),
                line: Some(10),
                column: None,
            }))
        );
        assert_eq!(
            parse("~/notes/plan.md"),
            Some(LinkTarget::File(FileTarget {
                path: "~/notes/plan.md".into(),
                line: None,
                column: None,
            }))
        );
        assert_eq!(
            parse("https://example.com/docs?q=1#top"),
            Some(LinkTarget::Browser(
                "https://example.com/docs?q=1#top".into()
            ))
        );
    }

    #[test]
    fn rejects_traversal_control_chars_and_unsupported_schemes() {
        for href in [
            "",
            "#heading",
            "?query=1",
            "javascript:alert(1)",
            "mailto:user@example.com",
            "data:text/plain,hi",
            "../secret.txt",
            "src/../secret.txt",
            "src/%2e%2E/secret.txt",
            "file:///tmp/%2E%2E/secret.txt",
            "file://evil.example/share/secret.txt",
            "src/file%0A.rs",
            "src/file\n.rs",
        ] {
            assert_eq!(parse(href), None, "expected None for {href:?}");
        }
    }

    #[test]
    fn routes_local_and_remote_files_safely() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("report.md");
        std::fs::write(&file, "# Report\n").expect("write");

        let local = route_file(
            FileTarget {
                path: "report.md".into(),
                line: Some(3),
                column: None,
            },
            Some(dir.path()),
            true,
        );
        assert!(matches!(
            local,
            FileOpenRoute::Local {
                ref path,
                ref display_name,
                line: Some(3),
                ..
            } if path == &file && display_name == "report.md"
        ));

        let missing = route_file(
            FileTarget {
                path: "missing.md".into(),
                line: None,
                column: None,
            },
            Some(dir.path()),
            true,
        );
        assert!(matches!(missing, FileOpenRoute::Unavailable(msg) if msg.contains("not found")));

        let folder = route_file(
            FileTarget {
                path: dir.path().display().to_string(),
                line: None,
                column: None,
            },
            Some(dir.path()),
            true,
        );
        assert!(matches!(folder, FileOpenRoute::Unavailable(msg) if msg.contains("folder")));

        let remote_rel = route_file(
            FileTarget {
                path: "docs/report.md".into(),
                line: Some(5),
                column: None,
            },
            Some(Path::new("/srv/project")),
            false,
        );
        assert!(matches!(
            remote_rel,
            FileOpenRoute::Remote(RemoteFileTarget {
                ref gateway_path,
                write_path: Some(ref wp),
                line: Some(5),
                ..
            }) if gateway_path == "docs/report.md" && wp == "docs/report.md"
        ));

        let remote_abs_inside = route_file(
            FileTarget {
                path: "/srv/project/docs/report.md".into(),
                line: None,
                column: None,
            },
            Some(Path::new("/srv/project")),
            false,
        );
        assert!(matches!(
            remote_abs_inside,
            FileOpenRoute::Remote(RemoteFileTarget {
                write_path: Some(ref wp),
                ..
            }) if wp == "docs/report.md"
        ));

        let remote_outside = route_file(
            FileTarget {
                path: "/etc/hosts".into(),
                line: None,
                column: None,
            },
            Some(Path::new("/srv/project")),
            false,
        );
        assert!(matches!(
            remote_outside,
            FileOpenRoute::Remote(RemoteFileTarget {
                write_path: None,
                ..
            })
        ));
    }
}
