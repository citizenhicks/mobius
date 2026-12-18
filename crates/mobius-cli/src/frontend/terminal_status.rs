//! Terminal tab title (`OSC 0`), Program Status Protocol (`OSC 7501`), and progress bar
//! (`OSC 9;4`) reporting for `mobius-cli`.

use std::io::{self, Write};
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::terminal::{terminal_line, truncate_width};
use super::theme::LOGO_LINE;
use super::tui::motion;

const APP_ID: &str = "mobius";
const APP_TITLE: &str = "möbius";
const ATTENTION_ICON: &str = "⢕⡷!";
const INTERRUPTED_ICON: &str = "⢕⡷×";
const MAX_STATUS_MESSAGE_COLS: usize = 160;

/// Resets `OSC 9;4` progress, clears `OSC 7501` status, and restores default `OSC 0` tab title.
pub(super) const CLEAR_SEQUENCES: &str = "\x1b]9;4;0;0\x07\x1b]7501;state=clear\x1b\\\x1b]0;\x07";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AttentionKind {
    Permission,
    Question,
}

impl AttentionKind {
    const fn osc_7501_kind(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
        }
    }
}

/// Borrowed status snapshot passed on every render frame so steady-state ticks never allocate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TabStatus<'a> {
    Idle,
    Done,
    Working,
    Attention {
        kind: AttentionKind,
        message: &'a str,
    },
    Interrupted,
}

#[derive(Debug, PartialEq, Eq)]
enum OwnedTabStatus {
    Idle,
    Done,
    Working,
    Attention {
        kind: AttentionKind,
        message: String,
    },
    Interrupted,
}

impl OwnedTabStatus {
    fn from_borrowed(status: TabStatus<'_>) -> Self {
        match status {
            TabStatus::Idle => Self::Idle,
            TabStatus::Done => Self::Done,
            TabStatus::Working => Self::Working,
            TabStatus::Attention { kind, message } => Self::Attention {
                kind,
                message: message.to_owned(),
            },
            TabStatus::Interrupted => Self::Interrupted,
        }
    }

    fn matches(&self, other: TabStatus<'_>) -> bool {
        match (self, other) {
            (Self::Idle, TabStatus::Idle)
            | (Self::Done, TabStatus::Done)
            | (Self::Working, TabStatus::Working)
            | (Self::Interrupted, TabStatus::Interrupted) => true,
            (
                Self::Attention { kind, message },
                TabStatus::Attention {
                    kind: other_kind,
                    message: other_message,
                },
            ) => *kind == other_kind && message == other_message,
            _ => false,
        }
    }
}

/// Deduplicating writer that keeps `OSC 0`, `OSC 7501`, and `OSC 9;4` in sync with TUI state
/// without allocating on unchanged frames.
#[derive(Debug, Default)]
pub(super) struct TerminalStatusReporter {
    last_cwd: String,
    last_folder: Option<String>,
    last_icon: &'static str,
    last_status: Option<OwnedTabStatus>,
    initialized: bool,
}

impl TerminalStatusReporter {
    /// Writes only the escape sequences that changed since the previous call.
    pub(super) fn sync_to<W: Write>(
        &mut self,
        writer: &mut W,
        status: TabStatus<'_>,
        cwd: &str,
        working_moon: &'static str,
    ) -> io::Result<()> {
        let icon = status_icon(status, working_moon);
        let cwd_changed = !self.initialized || self.last_cwd != cwd;
        let status_changed = self
            .last_status
            .as_ref()
            .is_none_or(|previous| !previous.matches(status));
        let icon_changed = !self.initialized || self.last_icon != icon;

        if !cwd_changed && !status_changed && !icon_changed {
            return Ok(());
        }

        let folder_changed = if cwd_changed {
            self.last_cwd.clear();
            self.last_cwd.push_str(cwd);
            let next_folder = workspace_folder(cwd);
            let changed = self.last_folder != next_folder;
            self.last_folder = next_folder;
            changed
        } else {
            false
        };

        let title_written = if !self.initialized || icon_changed || folder_changed {
            write_osc_0_title(writer, icon, self.last_folder.as_deref())?;
            self.last_icon = icon;
            true
        } else {
            false
        };

        let status_written = if status_changed || folder_changed {
            write_osc_7501_status(writer, status, self.last_folder.as_deref())?;
            writer.write_all(osc_9_4_progress(status).as_bytes())?;
            self.last_status = Some(OwnedTabStatus::from_borrowed(status));
            true
        } else {
            false
        };

        self.initialized = true;
        if title_written || status_written {
            writer.flush()?;
        }
        Ok(())
    }

    /// Synchronizes `writer` using the live shared animation clock.
    pub(super) fn sync<W: Write>(
        &mut self,
        writer: &mut W,
        status: TabStatus<'_>,
        cwd: &str,
    ) -> io::Result<()> {
        let moon = motion::tab_moon(matches!(status, TabStatus::Working));
        self.sync_to(writer, status, cwd, moon)
    }
}

/// Extracts the display workspace folder name from `cwd`, ignoring sentinel placeholder labels.
pub(super) fn workspace_folder(cwd: &str) -> Option<String> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() || matches!(trimmed, "Auto workspace" | "Bot conversation") {
        return None;
    }
    if trimmed == "~" {
        return Some("~".to_owned());
    }
    let path = Path::new(trimmed);
    let raw = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .or_else(|| (trimmed == "/").then_some(std::borrow::Cow::Borrowed("/")));
    let sanitized = terminal_line(raw?.as_ref());
    let cleaned = sanitized.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

pub(super) const fn status_icon(status: TabStatus<'_>, working_moon: &'static str) -> &'static str {
    match status {
        TabStatus::Idle | TabStatus::Done => LOGO_LINE,
        TabStatus::Working => working_moon,
        TabStatus::Attention { .. } => ATTENTION_ICON,
        TabStatus::Interrupted => INTERRUPTED_ICON,
    }
}

fn write_osc_0_title<W: Write>(writer: &mut W, icon: &str, folder: Option<&str>) -> io::Result<()> {
    match folder {
        Some(folder) if !folder.is_empty() => {
            write!(writer, "\x1b]0;{icon} {APP_TITLE} • {folder}\x07")
        }
        _ => write!(writer, "\x1b]0;{icon} {APP_TITLE}\x07"),
    }
}

fn write_osc_7501_status<W: Write>(
    writer: &mut W,
    status: TabStatus<'_>,
    folder: Option<&str>,
) -> io::Result<()> {
    writer.write_all(b"\x1b]7501;state=")?;
    match status {
        TabStatus::Idle => writer.write_all(b"idle")?,
        TabStatus::Done => writer.write_all(b"done")?,
        TabStatus::Working => writer.write_all(b"working")?,
        TabStatus::Attention { kind, .. } => {
            write!(writer, "blocked:kind={}", kind.osc_7501_kind())?;
        }
        TabStatus::Interrupted => writer.write_all(b"error")?,
    }
    write!(writer, ":app={APP_ID}")?;
    if let Some(folder) = folder {
        let mut wrote_key = false;
        for ch in terminal_line(folder)
            .trim()
            .chars()
            .filter(|ch| !matches!(ch, ':' | ';' | '='))
        {
            if !wrote_key {
                writer.write_all(b":title=")?;
                wrote_key = true;
            }
            let mut buf = [0_u8; 4];
            writer.write_all(ch.encode_utf8(&mut buf).as_bytes())?;
        }
    }
    if let TabStatus::Attention { message, .. } = status {
        let trimmed = terminal_line(message);
        let bounded = truncate_width(trimmed.trim(), MAX_STATUS_MESSAGE_COLS);
        if !bounded.is_empty() {
            write!(writer, ":msg={}", STANDARD.encode(bounded.as_bytes()))?;
        }
    }
    writer.write_all(b"\x1b\\")
}

pub(super) const fn osc_9_4_progress(status: TabStatus<'_>) -> &'static str {
    match status {
        TabStatus::Idle | TabStatus::Done => "\x1b]9;4;0;0\x07",
        TabStatus::Working => "\x1b]9;4;3;0\x07",
        TabStatus::Attention { .. } => "\x1b]9;4;4;0\x07",
        TabStatus::Interrupted => "\x1b]9;4;2;0\x07",
    }
}

/// Emits the initial idle tab title for the current working directory.
pub(super) fn initial_sequences_for_cwd(cwd: Option<&Path>) -> String {
    let folder = cwd.and_then(|path| workspace_folder(&path.display().to_string()));
    let mut out = Vec::with_capacity(96);
    drop(write_osc_0_title(&mut out, LOGO_LINE, folder.as_deref()));
    drop(write_osc_7501_status(
        &mut out,
        TabStatus::Idle,
        folder.as_deref(),
    ));
    drop(out.write_all(osc_9_4_progress(TabStatus::Idle).as_bytes()));
    String::from_utf8(out).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_title(status: TabStatus<'_>, folder: Option<&str>, moon: &'static str) -> String {
        let mut out = Vec::new();
        write_osc_0_title(&mut out, status_icon(status, moon), folder).expect("osc 0");
        let seq = String::from_utf8(out).expect("utf8");
        seq.strip_prefix("\x1b]0;")
            .and_then(|value| value.strip_suffix('\x07'))
            .expect("osc 0 framing")
            .to_owned()
    }

    #[test]
    fn workspace_folder_extracts_basename_and_skips_placeholders() {
        assert_eq!(
            workspace_folder("/Users/citizenhicks/Documents"),
            Some("Documents".into())
        );
        assert_eq!(
            workspace_folder("/Users/citizenhicks/Documents/mobius/"),
            Some("mobius".into())
        );
        assert_eq!(workspace_folder("/"), Some("/".into()));
        assert_eq!(workspace_folder("~"), Some("~".into()));
        assert_eq!(workspace_folder(""), None);
        assert_eq!(workspace_folder("Auto workspace"), None);
        assert_eq!(workspace_folder("Bot conversation"), None);
    }

    #[test]
    fn concept_1_formats_titles_for_every_status() {
        assert_eq!(
            rendered_title(TabStatus::Idle, Some("Documents"), "⢾⡷"),
            "⢕⡷ möbius • Documents"
        );
        assert_eq!(
            rendered_title(TabStatus::Done, Some("Documents"), "⢾⡷"),
            "⢕⡷ möbius • Documents"
        );
        assert_eq!(
            rendered_title(TabStatus::Working, Some("Documents"), "⢾⡷"),
            "⢾⡷ möbius • Documents"
        );
        assert_eq!(
            rendered_title(
                TabStatus::Attention {
                    kind: AttentionKind::Permission,
                    message: "bash",
                },
                Some("Documents"),
                "⢾⡷",
            ),
            "⢕⡷! möbius • Documents"
        );
        assert_eq!(
            rendered_title(TabStatus::Interrupted, Some("Documents"), "⢾⡷"),
            "⢕⡷× möbius • Documents"
        );
        assert_eq!(rendered_title(TabStatus::Idle, None, "⢾⡷"), "⢕⡷ möbius");
    }

    #[test]
    fn reporter_deduplicates_status_and_only_reemits_osc_0_on_moon_frame_change() {
        let mut reporter = TerminalStatusReporter::default();
        let mut out = Vec::new();
        reporter
            .sync_to(
                &mut out,
                TabStatus::Working,
                "/Users/example/Documents",
                "⢾⡷",
            )
            .expect("initial working sync");
        let first = String::from_utf8(out).expect("utf8");
        assert!(first.contains("\x1b]0;⢾⡷ möbius • Documents\x07"));
        assert!(first.contains("\x1b]7501;state=working:app=mobius:title=Documents\x1b\\"));
        assert!(first.contains("\x1b]9;4;3;0\x07"));

        // Same frame and status emits nothing.
        let mut out = Vec::new();
        reporter
            .sync_to(
                &mut out,
                TabStatus::Working,
                "/Users/example/Documents",
                "⢾⡷",
            )
            .expect("repeat sync");
        assert!(out.is_empty());

        // Advancing moon phase emits ONLY OSC 0, not duplicate OSC 7501 / 9;4.
        let mut out = Vec::new();
        reporter
            .sync_to(
                &mut out,
                TabStatus::Working,
                "/Users/example/Documents",
                "⠀⡷",
            )
            .expect("moon step");
        let step = String::from_utf8(out).expect("utf8");
        assert_eq!(step, "\x1b]0;⠀⡷ möbius • Documents\x07");

        // Attention state emits blocked OSC 7501 with base64 msg and paused OSC 9;4.
        let mut out = Vec::new();
        reporter
            .sync_to(
                &mut out,
                TabStatus::Attention {
                    kind: AttentionKind::Permission,
                    message: "Allow cargo test",
                },
                "/Users/example/Documents",
                "⠀⡷",
            )
            .expect("attention sync");
        let blocked = String::from_utf8(out).expect("utf8");
        assert!(blocked.contains("\x1b]0;⢕⡷! möbius • Documents\x07"));
        assert!(blocked.contains(&format!(
            "\x1b]7501;state=blocked:kind=permission:app=mobius:title=Documents:msg={}\x1b\\",
            STANDARD.encode("Allow cargo test")
        )));
        assert!(blocked.contains("\x1b]9;4;4;0\x07"));
    }

    #[test]
    fn osc_sanitization_strips_escape_and_delimiter_injection() {
        let folder = workspace_folder("/tmp/mobius \x1b]52;c;evil\x07");
        let title = rendered_title(TabStatus::Idle, folder.as_deref(), "⢾⡷");
        assert!(!title.contains('\x1b'));
        assert!(!title.contains('\x07'));

        let mut out = Vec::new();
        write_osc_7501_status(&mut out, TabStatus::Working, Some("a:b;c=d")).expect("osc 7501");
        let status = String::from_utf8(out).expect("utf8");
        assert_eq!(
            status,
            "\x1b]7501;state=working:app=mobius:title=abcd\x1b\\"
        );
    }
}
