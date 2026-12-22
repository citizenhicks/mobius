//! On-device Apple Intelligence chat title generation and deterministic fallback previews.

use tokio::sync::oneshot;

use super::terminal::{terminal_line, truncate_bytes, truncate_width};

/// Maximum display width for the deterministic first-message preview until Apple Intelligence
/// writes a title, matching iOS's `ChatTitleWriter.previewLimit`.
const FIRST_MESSAGE_PREVIEW_COLS: usize = 42;
/// Gateway's UTF-8 byte ceiling for `ClientMessage::RenameSession`.
const MAX_SESSION_TITLE_BYTES: usize = 256;

/// Collapses whitespace onto a single sanitized line and caps the width for a compact
/// deterministic preview before Apple Intelligence names the chat (or when unavailable).
pub(super) fn first_message_preview(prompt: &str) -> Option<String> {
    let collapsed = collapse_single_line(prompt)?;
    Some(truncate_width(&collapsed, FIRST_MESSAGE_PREVIEW_COLS))
}

/// Sanitizes an explicit or generated title onto one clean line bounded to the gateway's
/// UTF-8 session title limit.
pub(super) fn clean_session_title(raw: &str) -> Option<String> {
    let mut cleaned = collapse_single_line(raw)?;
    if cleaned.len() > MAX_SESSION_TITLE_BYTES {
        truncate_bytes(&mut cleaned, MAX_SESSION_TITLE_BYTES);
        let trimmed = cleaned.trim_end();
        cleaned.truncate(trimmed.len());
    }
    (!cleaned.is_empty()).then_some(cleaned)
}

fn collapse_single_line(value: &str) -> Option<String> {
    let sanitized = terminal_line(value);
    let mut out = String::with_capacity(sanitized.len());
    for word in sanitized.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    (!out.is_empty()).then_some(out)
}

/// Warms Apple's on-device title model while the user composes in a new or untitled chat.
#[cfg(mobius_apple_intelligence)]
pub(super) fn prewarm(chat_key: &str) {
    use std::ffi::CString;

    let Ok(key) = CString::new(chat_key) else {
        return;
    };
    #[expect(
        unsafe_code,
        reason = "FFI into the Apple FoundationModels title helper compiled for macOS"
    )]
    // SAFETY: `key` is a valid NUL-terminated C string; Swift copies it before returning.
    unsafe {
        ffi::mobius_cli_titles_prewarm(key.as_ptr());
    }
}

/// No-op on platforms without Apple Intelligence.
#[cfg(not(mobius_apple_intelligence))]
pub(super) fn prewarm(_chat_key: &str) {}

/// Requests an on-device Apple Intelligence title from the chat's first user message and reply.
/// Returns `None` immediately when Apple Intelligence is unsupported or input contains a NUL byte.
#[cfg(mobius_apple_intelligence)]
pub(super) fn generate(message: &str, reply: &str) -> Option<oneshot::Receiver<Option<String>>> {
    use std::ffi::{CString, c_void};

    let message = CString::new(message).ok()?;
    let reply = CString::new(reply).ok()?;
    let (sender, receiver) = oneshot::channel::<Option<String>>();
    let context = Box::into_raw(Box::new(sender)).cast::<c_void>();
    #[expect(
        unsafe_code,
        reason = "FFI into the Apple FoundationModels title helper compiled for macOS"
    )]
    // SAFETY: `message` and `reply` are valid NUL-terminated C strings copied synchronously by
    // Swift before returning. `context` owns the boxed `oneshot::Sender` and is reclaimed
    // exactly once by `ffi::on_title_ready` when Swift invokes the callback.
    unsafe {
        ffi::mobius_cli_generate_title_async(
            message.as_ptr(),
            reply.as_ptr(),
            context,
            ffi::on_title_ready,
        );
    }
    Some(receiver)
}

/// No-op on platforms without Apple Intelligence.
#[cfg(not(mobius_apple_intelligence))]
pub(super) fn generate(_message: &str, _reply: &str) -> Option<oneshot::Receiver<Option<String>>> {
    None
}

#[cfg(mobius_apple_intelligence)]
#[expect(
    unsafe_code,
    reason = "FFI boundary into the static Swift FoundationModels title helper"
)]
mod ffi {
    use std::ffi::{CStr, c_char, c_void};
    use tokio::sync::oneshot;

    type TitleCallback = unsafe extern "C" fn(*mut c_void, *const c_char);

    unsafe extern "C" {
        pub(super) fn mobius_cli_titles_prewarm(chat_key: *const c_char);
        pub(super) fn mobius_cli_generate_title_async(
            message: *const c_char,
            reply: *const c_char,
            context: *mut c_void,
            callback: TitleCallback,
        );
    }

    pub(super) unsafe extern "C" fn on_title_ready(context: *mut c_void, title: *const c_char) {
        if context.is_null() {
            return;
        }
        // SAFETY: `context` was created by `Box::into_raw(Box::new(sender))` in `generate` and
        // Swift guarantees this callback runs at most once per call.
        let sender = unsafe { Box::from_raw(context.cast::<oneshot::Sender<Option<String>>>()) };
        let value = if title.is_null() {
            None
        } else {
            // SAFETY: Swift passes a valid NUL-terminated UTF-8 C string for the duration of
            // `withCString`, and we copy it into an owned `String` before returning.
            let raw = unsafe { CStr::from_ptr(title) }.to_string_lossy();
            super::clean_session_title(&raw)
        };
        drop(sender.send(value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_message_preview_collapses_whitespace_and_truncates_at_42_cols() {
        assert_eq!(first_message_preview("   \n\t  "), None);
        assert_eq!(
            first_message_preview("  Fix   auth\n\ttoken   refresh  "),
            Some("Fix auth token refresh".into())
        );
        let long = "Refactor the terminal tab title reporter so it only shows the session name";
        let preview = first_message_preview(long).expect("preview");
        assert!(preview.ends_with('…'));
        assert!(ratatui::text::Line::from(preview.as_str()).width() <= FIRST_MESSAGE_PREVIEW_COLS);
    }

    #[test]
    fn clean_session_title_sanitizes_control_bytes_and_enforces_byte_limit() {
        assert_eq!(clean_session_title("   "), None);
        assert_eq!(
            clean_session_title("Tab \x1b]0;evil\x07\nTitle\tRedesign"),
            Some("Tab ]0;evil Title Redesign".into())
        );
        let huge = "é".repeat(200);
        let cleaned = clean_session_title(&huge).expect("bounded");
        assert!(cleaned.len() <= MAX_SESSION_TITLE_BYTES);
        assert!(cleaned.is_char_boundary(cleaned.len()));
    }

    #[cfg(mobius_apple_intelligence)]
    #[tokio::test]
    async fn apple_intelligence_bridge_returns_cleanly_without_hanging() {
        prewarm("unit-test-chat");
        let rx = generate(
            "Help me fix a panic in the SQLite checkpoint loader when resuming a chat",
            "I found an out-of-bounds slice in the checkpoint reader and replaced it with checked indexing.",
        )
        .expect("channel");
        let title = tokio::time::timeout(std::time::Duration::from_secs(25), rx)
            .await
            .expect("title callback should finish promptly")
            .expect("oneshot sender must not drop without sending");
        // On Macs with Apple Intelligence enabled this produces a short title; on CI machines
        // without Apple Intelligence it cleanly returns None. Either way it must be clean.
        if let Some(title) = title {
            assert!(!title.is_empty());
            assert!(title.len() <= MAX_SESSION_TITLE_BYTES);
            assert!(!title.contains('\n'));
            assert!(!title.contains('\x1b'));
        }
    }
}
