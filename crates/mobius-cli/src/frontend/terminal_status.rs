//! Terminal tab title (`OSC 0`), Program Status Protocol (`OSC 7501`), and progress bar
//! (`OSC 9;4`) reporting for `mobius-cli`.

use std::io::{self, Write};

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
    last_raw_title: String,
    last_title: Option<String>,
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
        title: &str,
        working_moon: &'static str,
    ) -> io::Result<()> {
        let icon = status_icon(status, working_moon);
        let raw_title_changed = !self.initialized || self.last_raw_title != title;
        let status_changed = self
            .last_status
            .as_ref()
            .is_none_or(|previous| !previous.matches(status));
        let icon_changed = !self.initialized || self.last_icon != icon;

        if !raw_title_changed && !status_changed && !icon_changed {
            return Ok(());
        }

        let title_changed = if raw_title_changed {
            self.last_raw_title.clear();
            self.last_raw_title.push_str(title);
            let next_title = sanitize_tab_title(title);
            let changed = self.last_title != next_title;
            self.last_title = next_title;
            changed
        } else {
            false
        };

        let osc_0_written = if !self.initialized || icon_changed || title_changed {
            write_osc_0_title(writer, icon, self.last_title.as_deref())?;
            self.last_icon = icon;
            true
        } else {
            false
        };

        let status_written = if status_changed || title_changed {
            write_osc_7501_status(writer, status, self.last_title.as_deref())?;
            writer.write_all(osc_9_4_progress(status).as_bytes())?;
            self.last_status = Some(OwnedTabStatus::from_borrowed(status));
            true
        } else {
            false
        };

        self.initialized = true;
        if osc_0_written || status_written {
            writer.flush()?;
        }
        Ok(())
    }

    /// Synchronizes `writer` using the live shared animation clock.
    pub(super) fn sync<W: Write>(
        &mut self,
        writer: &mut W,
        status: TabStatus<'_>,
        title: &str,
    ) -> io::Result<()> {
        let moon = motion::tab_moon(matches!(status, TabStatus::Working));
        self.sync_to(writer, status, title, moon)
    }
}

/// Sanitizes a session title onto one clean line for `OSC 0` and `OSC 7501`.
pub(super) fn sanitize_tab_title(title: &str) -> Option<String> {
    let sanitized = terminal_line(title);
    let mut out = String::with_capacity(sanitized.len());
    for word in sanitized.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    (!out.is_empty()).then_some(out)
}

pub(super) const fn status_icon(status: TabStatus<'_>, working_moon: &'static str) -> &'static str {
    match status {
        TabStatus::Idle | TabStatus::Done => LOGO_LINE,
        TabStatus::Working => working_moon,
        TabStatus::Attention { .. } => ATTENTION_ICON,
        TabStatus::Interrupted => INTERRUPTED_ICON,
    }
}

fn write_osc_0_title<W: Write>(writer: &mut W, icon: &str, title: Option<&str>) -> io::Result<()> {
    match title {
        Some(title) if !title.is_empty() => write!(writer, "\x1b]0;{icon} {title}\x07"),
        _ => write!(writer, "\x1b]0;{icon} {APP_TITLE}\x07"),
    }
}

fn write_osc_7501_status<W: Write>(
    writer: &mut W,
    status: TabStatus<'_>,
    title: Option<&str>,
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
    if let Some(title) = title {
        let mut wrote_key = false;
        for ch in terminal_line(title)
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

/// Emits the initial idle tab status before a chat session has been mounted.
pub(super) fn initial_sequences() -> String {
    let mut out = Vec::with_capacity(96);
    drop(write_osc_0_title(&mut out, LOGO_LINE, None));
    drop(write_osc_7501_status(&mut out, TabStatus::Idle, None));
    drop(out.write_all(osc_9_4_progress(TabStatus::Idle).as_bytes()));
    String::from_utf8(out).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_title(status: TabStatus<'_>, title: Option<&str>, moon: &'static str) -> String {
        let mut out = Vec::new();
        write_osc_0_title(&mut out, status_icon(status, moon), title).expect("osc 0");
        let seq = String::from_utf8(out).expect("utf8");
        seq.strip_prefix("\x1b]0;")
            .and_then(|value| value.strip_suffix('\x07'))
            .expect("osc 0 framing")
            .to_owned()
    }

    #[test]
    fn formats_session_title_only_with_moon_status_prefix() {
        assert_eq!(
            rendered_title(TabStatus::Idle, Some("Auth Token Refresh"), "⢾⡷"),
            "⢕⡷ Auth Token Refresh"
        );
        assert_eq!(
            rendered_title(TabStatus::Done, Some("Auth Token Refresh"), "⢾⡷"),
            "⢕⡷ Auth Token Refresh"
        );
        assert_eq!(
            rendered_title(TabStatus::Working, Some("Auth Token Refresh"), "⢾⡷"),
            "⢾⡷ Auth Token Refresh"
        );
        assert_eq!(
            rendered_title(
                TabStatus::Attention {
                    kind: AttentionKind::Permission,
                    message: "bash",
                },
                Some("Auth Token Refresh"),
                "⢾⡷",
            ),
            "⢕⡷! Auth Token Refresh"
        );
        assert_eq!(
            rendered_title(TabStatus::Interrupted, Some("Auth Token Refresh"), "⢾⡷"),
            "⢕⡷× Auth Token Refresh"
        );
        assert_eq!(
            rendered_title(TabStatus::Idle, Some("New chat"), "⢾⡷"),
            "⢕⡷ New chat"
        );
        assert_eq!(rendered_title(TabStatus::Idle, None, "⢾⡷"), "⢕⡷ möbius");
    }

    #[test]
    fn initial_sequences_emit_clean_fallback_without_folder() {
        let initial = initial_sequences();
        assert!(initial.contains("\x1b]0;⢕⡷ möbius\x07"));
        assert!(initial.contains("\x1b]7501;state=idle:app=mobius\x1b\\"));
        assert!(initial.contains("\x1b]9;4;0;0\x07"));
        assert!(!initial.contains("•"));
    }

    #[test]
    fn reporter_deduplicates_status_and_updates_when_session_title_changes() {
        let mut reporter = TerminalStatusReporter::default();
        let mut out = Vec::new();
        reporter
            .sync_to(&mut out, TabStatus::Working, "Fix login timeout…", "⢾⡷")
            .expect("initial working sync");
        let first = String::from_utf8(out).expect("utf8");
        assert!(first.contains("\x1b]0;⢾⡷ Fix login timeout…\x07"));
        assert!(
            first.contains("\x1b]7501;state=working:app=mobius:title=Fix login timeout…\x1b\\")
        );
        assert!(first.contains("\x1b]9;4;3;0\x07"));

        // Same frame, status, and title emits nothing.
        let mut out = Vec::new();
        reporter
            .sync_to(&mut out, TabStatus::Working, "Fix login timeout…", "⢾⡷")
            .expect("repeat sync");
        assert!(out.is_empty());

        // Advancing moon phase emits ONLY OSC 0, not duplicate OSC 7501 / 9;4.
        let mut out = Vec::new();
        reporter
            .sync_to(&mut out, TabStatus::Working, "Fix login timeout…", "⠀⡷")
            .expect("moon step");
        let step = String::from_utf8(out).expect("utf8");
        assert_eq!(step, "\x1b]0;⠀⡷ Fix login timeout…\x07");

        // Replacing the preview with an Apple Intelligence session title updates OSC 0 and 7501.
        let mut out = Vec::new();
        reporter
            .sync_to(&mut out, TabStatus::Done, "Login Timeout Fix", "⠀⡷")
            .expect("rename sync");
        let renamed = String::from_utf8(out).expect("utf8");
        assert!(renamed.contains("\x1b]0;⢕⡷ Login Timeout Fix\x07"));
        assert!(renamed.contains("\x1b]7501;state=done:app=mobius:title=Login Timeout Fix\x1b\\"));
        assert!(renamed.contains("\x1b]9;4;0;0\x07"));

        // Attention state emits blocked OSC 7501 with base64 msg and paused OSC 9;4.
        let mut out = Vec::new();
        reporter
            .sync_to(
                &mut out,
                TabStatus::Attention {
                    kind: AttentionKind::Permission,
                    message: "Allow cargo test",
                },
                "Login Timeout Fix",
                "⠀⡷",
            )
            .expect("attention sync");
        let blocked = String::from_utf8(out).expect("utf8");
        assert!(blocked.contains("\x1b]0;⢕⡷! Login Timeout Fix\x07"));
        assert!(blocked.contains(&format!(
            "\x1b]7501;state=blocked:kind=permission:app=mobius:title=Login Timeout Fix:msg={}\x1b\\",
            STANDARD.encode("Allow cargo test")
        )));
        assert!(blocked.contains("\x1b]9;4;4;0\x07"));
    }

    #[test]
    fn osc_sanitization_strips_escape_and_delimiter_injection() {
        let title = sanitize_tab_title("  mobius \x1b]52;c;evil\x07\nname  ");
        let rendered = rendered_title(TabStatus::Idle, title.as_deref(), "⢾⡷");
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\x07'));
        assert!(!rendered.contains('\n'));

        let mut out = Vec::new();
        write_osc_7501_status(&mut out, TabStatus::Working, Some("a:b;c=d")).expect("osc 7501");
        let status = String::from_utf8(out).expect("utf8");
        assert_eq!(
            status,
            "\x1b]7501;state=working:app=mobius:title=abcd\x1b\\"
        );
    }
}
