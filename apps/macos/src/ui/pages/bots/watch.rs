//! A saved watch's link to its sender, and the rows any watch shows its address and secret in.
use super::Pending;
use super::bots_ui::WatchHistory;
use super::routine_dialog::Editor;
use super::schedule::{format_local, watched_start};
use super::watch_setup::fold;
use crate::ui::Workspace;
use crate::ui::primitives::{
    Group, Row, Type, Typography as _, inline_button, inset, palette, settings_button, space,
    text_field,
};
use gpui::{
    AnyElement, App, ClipboardItem, Context, Div, Entity, IntoElement, ParentElement as _,
    SharedString, Styled as _, div,
};
use gpui_component::Disableable as _;
use mobius_gateway::wire::{ClientMessage, ReceiverSecretSource, Routine};
use std::sync::Arc;

/// Shell quoting keeps a producer's event name literal in the copied command.
pub(super) fn emit_command(bot: &str, name: &str) -> String {
    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    format!(
        "printf '%s\\n' '{{\"result\":\"ok\"}}' | mobius-gateway emit --bot {} --name {}",
        quote(bot),
        quote(name)
    )
}

pub(super) fn copy(
    id: &'static str,
    label: &'static str,
    value: &str,
    cx: &App,
) -> gpui_component::button::Button {
    let text: Arc<str> = Arc::from(value);
    inline_button(id, label, "hi.copy", cx).on_click(move |_, _, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
    })
}

/// One row of a card without a title of its own: what it holds, then its icon actions.
pub(super) fn line(
    content: impl IntoElement,
    actions: impl IntoIterator<Item = AnyElement>,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap(space::S)
        .px(space::L)
        .py(inset::ROW)
        .child(div().flex_1().min_w_0().child(content))
        .children(actions)
}

/// The two ends of `value` around an ellipsis.
// ponytail: cut by character count rather than measured width; a cut that follows the
// card's width needs a text-layout pass.
fn middle(value: &str) -> SharedString {
    const KEEP: usize = 22;
    let count = value.chars().count();
    if count <= KEEP * 2 + 1 {
        return SharedString::from(value.to_owned());
    }
    let head: String = value.chars().take(KEEP).collect();
    let tail: String = value.chars().skip(count - KEEP).collect();
    format!("{head}…{tail}").into()
}

/// A value on one line with its copy action: it is for copying, not reading.
pub(super) fn copy_line(id: &'static str, label: &'static str, value: &str, cx: &App) -> Div {
    line(
        div().typography(Type::Mono).truncate().child(middle(value)),
        [copy(id, label, value, cx).into_any_element()],
    )
}

/// A secret that exists, as dots: it is copied or replaced, never shown.
pub(super) fn secret_dots(cx: &App) -> Div {
    div()
        .typography(Type::Mono)
        .text_color(palette(cx).muted)
        .child("•".repeat(16))
}

/// A saved watch's secret: dots to rotate or copy when möbius made it, else a field for
/// the sender's own.
fn secret_line(
    editor: &Editor,
    routine: &Routine,
    history: &WatchHistory,
    busy: bool,
    cx: &App,
) -> Div {
    let draft = editor.form.read(cx);
    let id = Arc::clone(&routine.id);
    match history.secret_source {
        ReceiverSecretSource::Generated => {
            let connected = history.connected;
            let rotate = inline_button(
                "rotate-hook-secret",
                "Rotate secret",
                "hi.arrowClockwise",
                cx,
            )
            .disabled(busy)
            .on_click(editor.act(move |this, _, window, cx| {
                if !connected {
                    this.connect_watch(&id, None, cx);
                    return;
                }
                let id = Arc::clone(&id);
                this.confirm_destructive(
                    "Generate a new secret?",
                    "Senders using an earlier secret will need the new one.",
                    "Generate secret",
                    window,
                    cx,
                    move |this, _, cx| this.connect_watch(&id, None, cx),
                );
            }));
            // The gateway shows a secret once, right after it makes it.
            let copy = history
                .secret
                .as_deref()
                .map(|secret| copy("copy-hook-secret", "Copy secret", secret, cx));
            line(
                secret_dots(cx),
                std::iter::once(rotate.into_any_element())
                    .chain(copy.map(IntoElement::into_any_element)),
            )
        }
        ReceiverSecretSource::Provided => line(
            text_field(&draft.inputs.secret).aria_label("Signing secret"),
            [
                inline_button("save-hook-secret", "Update secret", "hi.check", cx)
                    .disabled(busy || draft.inputs.secret.read(cx).value().trim().is_empty())
                    .on_click(editor.act(move |this, form, window, cx| {
                        let input = Entity::clone(&form.read(cx).inputs.secret);
                        // A pasted secret often carries a trailing newline the gateway rejects.
                        let secret = input.read(cx).value().trim().to_owned();
                        input.update(cx, |input, cx| input.set_value("", window, cx));
                        this.connect_watch(&id, Some(secret), cx);
                    }))
                    .into_any_element(),
            ],
        ),
    }
}

/// A saved watch's link to its sender: whether it is connected, where the sender posts,
/// the secret, and what arrived lately.
pub(super) fn connection_card(editor: &Editor, routine: &Routine, cx: &App) -> Group {
    let p = palette(cx);
    let draft = editor.form.read(cx);
    let view = editor.view.upgrade();
    let history = view
        .as_ref()
        .and_then(|view| view.read(cx).bots.watch_history.as_ref())
        .filter(|history| history.routine == routine.id);
    let status = Row::new("watch-connection", "Connection");
    let Some(history) = history else {
        return Group::new().child(status.value("Loading…"));
    };
    let mut status = if history.connected {
        status.status(p.signal, "Connected")
    } else {
        status.status(p.muted, "Disconnected")
    };
    let busy = view.is_some_and(|view| view.read(cx).is_pending(&Pending::WatchSecret));
    if history.connected {
        let id = Arc::clone(&routine.id);
        status = status.control(
            settings_button("disconnect-watch", "Disconnect")
                .disabled(busy)
                .on_click(editor.act(move |this, _, _, cx| {
                    let request_id = crate::gateway::request_id();
                    let message = ClientMessage::DisconnectWatch {
                        request_id: Arc::clone(&request_id),
                        routine_id: Arc::clone(&id),
                    };
                    this.track_bots_request(request_id, Pending::Routine, message, cx);
                    this.load_watch_history(&id, cx);
                })),
        );
    }
    let mut card = Group::new().child(status);
    if let Some(origin) = &draft.watch_origin {
        // ponytail: the gateway serves every receiver at /hooks/<its id>.
        let url = format!("{origin}/hooks/{}", routine.id);
        card = card.child(copy_line("copy-hook-url", "Copy URL", &url, cx));
        card = card.child(secret_line(editor, routine, history, busy, cx));
    }
    // A script on the gateway reaches the watch by command rather than by address.
    if draft.watch_origin.is_none() || (!history.connected && editor.events(cx).is_empty()) {
        let name = watched_start(routine).map_or("", |(_, name)| name);
        let command = format!(
            "{} --receiver {}",
            emit_command(&routine.bot_id, name),
            routine.id
        );
        card = card.child(copy_line(
            "copy-event-command",
            "Copy command",
            &command,
            cx,
        ));
    }
    if history.deliveries.is_empty() {
        return card;
    }
    card = card.child(fold(
        "watch-deliveries",
        "Recent deliveries",
        history.deliveries.len(),
        draft.deliveries_open,
        editor,
        |form| form.deliveries_open = !form.deliveries_open,
        cx,
    ));
    if draft.deliveries_open {
        for (index, delivery) in history.deliveries.iter().enumerate() {
            card = card.child(
                Row::new(
                    SharedString::from(format!("receipt-{index}")),
                    format_local(delivery.received_at),
                )
                .dense()
                .value(format!("{} · {}", delivery.http_status, delivery.status)),
            );
        }
    }
    card
}

impl Workspace {
    pub(in crate::ui) fn refresh_subscriptions(
        &mut self,
        bot_id: &Arc<str>,
        cx: &mut Context<Self>,
    ) {
        self.send(
            ClientMessage::ListSubscriptions {
                request_id: crate::gateway::request_id(),
                bot_id: Arc::clone(bot_id),
            },
            cx,
        );
    }

    pub(super) fn watch_public_address(&self) -> Option<String> {
        let endpoint = if self.client.local_gateway {
            crate::gateway::local::public_endpoint()?
        } else {
            self.client.endpoint.as_str().to_owned()
        };
        let address = endpoint
            .strip_prefix("tls://")
            .or_else(|| endpoint.strip_prefix("wss://"))?;
        Some(format!("https://{}", address.trim_end_matches('/')))
    }

    /// Asks what a saved watch's receiver holds: its connection, its filter and its receipts.
    pub(super) fn load_watch_history(&mut self, id: &Arc<str>, cx: &mut Context<Self>) {
        let request_id = crate::gateway::request_id();
        let message = ClientMessage::WatchHistory {
            request_id: Arc::clone(&request_id),
            routine_id: Arc::clone(id),
        };
        self.track_bots_request(request_id, Pending::Routine, message, cx);
    }

    /// Replaces a saved watch's secret with `secret`, or with one the gateway generates.
    fn connect_watch(&mut self, id: &Arc<str>, secret: Option<String>, cx: &mut Context<Self>) {
        let request_id = crate::gateway::request_id();
        let message = ClientMessage::ConnectWatch {
            request_id: Arc::clone(&request_id),
            routine_id: Arc::clone(id),
            secret,
        };
        self.track_bots_request(request_id, Pending::WatchSecret, message, cx);
    }
}
