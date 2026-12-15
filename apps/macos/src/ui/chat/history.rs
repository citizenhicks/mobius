use super::*;
use std::time::{Duration, Instant};

const IDLE: Duration = Duration::from_millis(350);
const BETWEEN_PAGES: Duration = Duration::from_millis(120);

#[derive(Default)]
pub(in crate::ui) struct History {
    timer: Option<Task<()>>,
    last_scroll: Option<Instant>,
    page: Page,
}

#[derive(Debug, Default)]
enum Page {
    #[default]
    First,
    Next,
    Loading {
        id: Arc<str>,
        manual: bool,
    },
    Retry,
}

impl History {
    pub(in crate::ui) fn scrolled(&mut self) {
        self.last_scroll = Some(Instant::now());
    }

    // Check before the shared reducer consumes the cursor. Even a reopened chat
    // with the same session id must ignore a reply from its previous selection.
    pub(in crate::ui) fn accept(&mut self, request: &str, advanced: bool) -> bool {
        if !matches!(&self.page, Page::Loading { id, .. } if **id == *request) {
            return false;
        }
        self.page = if advanced { Page::Next } else { Page::Retry };
        true
    }

    /// Transitions a matching in-flight request to retry, returning whether it was manual.
    pub(super) fn reject(&mut self, request: &str) -> Option<bool> {
        let Page::Loading { id, manual } = &self.page else {
            return None;
        };
        if **id != *request {
            return None;
        }
        let manual = *manual;
        self.page = Page::Retry;
        Some(manual)
    }
}

impl Workspace {
    fn history_available(&self) -> bool {
        self.active_session_ready() && self.client.link.is_ready() && !self.client.state.replaying
    }

    fn backfill_visible(&self, window: &Window, cx: &App) -> bool {
        self.history_pending()
            && self.history_available()
            && window.is_window_active()
            && !self.turn_running()
            && (self.active_content().is_none() || self.pane_split(window, cx).is_some())
    }

    /// Remaining wait while the user is scrolling or a transcript glide is active.
    fn history_scroll_wait(&self) -> Option<Duration> {
        let remaining = self
            .chat_ui
            .history
            .last_scroll
            .and_then(|t| IDLE.checked_sub(t.elapsed()))
            .filter(|delay| !delay.is_zero());
        if remaining.is_some() {
            return remaining;
        }
        let id = self.client.state.selected_session_id.as_ref()?;
        self.chat_scroll(id)
            .is_some_and(transcript::TranscriptScroll::gliding)
            .then_some(BETWEEN_PAGES)
    }

    pub(in crate::ui) fn sync_history(&mut self, window: &Window, cx: &Context<Self>) {
        if !self.backfill_visible(window, cx) {
            self.chat_ui.history.timer = None;
            return;
        }
        if self.chat_ui.history.timer.is_some() {
            return;
        }
        let delay = match self.chat_ui.history.page {
            Page::First => IDLE,
            Page::Next => BETWEEN_PAGES,
            Page::Loading { .. } | Page::Retry => return,
        };
        let delay = self
            .history_scroll_wait()
            .map_or(delay, |wait| delay.max(wait));
        self.schedule_history(delay, window, cx);
    }

    fn schedule_history(&mut self, delay: Duration, window: &Window, cx: &Context<Self>) {
        self.chat_ui.history.timer = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(delay).await;
            if let Err(error) = this.update_in(cx, |this, window, cx| {
                this.chat_ui.history.timer = None;
                if !this.backfill_visible(window, cx) {
                    return;
                }
                if let Some(wait) = this.history_scroll_wait() {
                    this.schedule_history(wait, window, cx);
                } else {
                    this.request_history(false, cx);
                }
            }) {
                tracing::debug!(%error, "chat closed before history backfill");
            }
        }));
    }

    fn request_history(&mut self, manual: bool, cx: &mut Context<Self>) {
        if !self.history_available() || matches!(self.chat_ui.history.page, Page::Loading { .. }) {
            return;
        }
        let (Some(session), Some(before)) = (
            self.client.state.session.as_ref(),
            &self.client.state.history,
        ) else {
            return;
        };
        let id = crate::gateway::request_id();
        let message = mobius_gateway::wire::ClientMessage::GetSessionHistory {
            request_id: Arc::clone(&id),
            session_id: session.session.session_id.share(),
            before: Some(mobius_gateway::wire::HistoryCursor {
                session_id: before.session_id.share(),
                before_sequence: before.before_sequence,
            }),
        };
        self.chat_ui.history.page = match self.enqueue(message) {
            Ok(()) => Page::Loading { id, manual },
            Err(error) => {
                if manual {
                    self.report(error);
                } else {
                    tracing::debug!(%error, "background chat history request failed to send");
                }
                Page::Retry
            }
        };
        if manual || matches!(self.chat_ui.history.page, Page::Retry) {
            cx.notify();
        }
    }

    /// Only a manual retry floats a control at the head of the transcript.
    pub(super) fn earlier_history(
        &self,
        scope: &str,
        list: &gpui::ListState,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if !self.history_pending() || !self.history_available() {
            return None;
        }
        let p = self.palette;
        let loading = match self.chat_ui.history.page {
            Page::Loading { manual: true, .. } => true,
            Page::Retry => false,
            Page::First | Page::Next | Page::Loading { manual: false, .. } => return None,
        };
        let at_head = if list.is_following_tail() {
            // A transcript shorter than its view cannot be scrolled to ask.
            list.max_offset_for_scrollbar().y <= px(0.)
        } else {
            list.logical_scroll_top().item_ix == 0
        };
        if !loading && !at_head {
            return None;
        }
        let label = if loading {
            div()
                .flex()
                .items_center()
                .gap(space::S)
                .child(Spinner::new(glyph::MARK).color(p.muted))
                .child(composer::shimmer_text("Loading earlier messages…"))
                .into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .gap(space::XS)
                .child(chevron(true, &p))
                .child("Earlier messages")
                .into_any_element()
        };
        let header = self.bot_chat_header_height();
        let pill = div()
            .id("earlier-history")
            .px(space::L)
            .py(space::XS)
            .pill_corners()
            .bg(p.card)
            .border_1()
            .border_color(p.separator)
            .typography(Type::Caption)
            .text_color(p.muted)
            .child(label)
            .when(!loading, |pill| {
                pill.role(gpui::accesskit::Role::Button)
                    .aria_label("Load earlier messages")
                    .cursor_pointer()
                    .hover(|style| style.text_color(p.text))
                    .on_click(cx.listener(|this, _, _, cx| this.request_history(true, cx)))
            });
        Some(
            div()
                .absolute()
                .top(space::S + header)
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(motion::fade_in(
                    pill,
                    SharedString::from(format!("{scope}:earlier")),
                    motion::APPEAR,
                    cx,
                ))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_pages_cannot_advance_a_reopened_chat_and_failures_wait_for_retry() {
        let mut history = History::default();
        assert!(!history.accept("old", true));
        assert_eq!(history.reject("old"), None);
        history.page = Page::Loading {
            id: "new".into(),
            manual: false,
        };
        assert!(!history.accept("old", true));
        assert_eq!(history.reject("other"), None);
        assert_eq!(history.reject("new"), Some(false));
        assert!(matches!(history.page, Page::Retry));
        history.page = Page::Loading {
            id: "retry".into(),
            manual: true,
        };
        assert_eq!(history.reject("retry"), Some(true));
        assert!(matches!(history.page, Page::Retry));
        history.page = Page::Loading {
            id: "retry-2".into(),
            manual: true,
        };
        assert!(history.accept("retry-2", true));
        assert!(!history.accept("retry-2", true));
        assert!(matches!(history.page, Page::Next));
    }
}
