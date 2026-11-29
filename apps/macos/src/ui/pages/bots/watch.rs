//! Connections to named events and user controls for standalone Bot bindings.
use super::{Pending, dialog_heading};
use crate::ui::Workspace;
use crate::ui::primitives::{
    Group, Row, StackedField, Type, Typography as _, button, dialog_body, inline_button, space,
    text_field, width,
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, ClipboardItem, Context, Entity, ParentElement as _, SharedString,
    Styled as _, WeakEntity, Window, div,
};
use gpui_component::WindowExt as _;
use gpui_component::input::InputState;
use mobius_gateway::wire::{ClientMessage, ReceiverSecretSource};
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

pub(super) fn command_row(command: &SharedString, cx: &App) -> StackedField {
    StackedField::new("Send from a local script")
        .help("Copy this command into your script on the gateway machine and run it once.")
        .control(
            div()
                .flex()
                .items_start()
                .gap(space::S)
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .typography(Type::Code)
                        .child(SharedString::clone(command)),
                )
                .child(copy("copy-event-command", "Copy emit command", command, cx)),
        )
}

pub(super) fn webhook_url_row(url: &SharedString, cx: &App) -> Row {
    Row::new("hook-url", "Webhook URL")
        .mono(SharedString::clone(url))
        .control(copy("copy-hook-url", "Copy URL", url, cx))
}

pub(super) fn credential_rows(group: Group, url: &SharedString, secret: &str, cx: &App) -> Group {
    group.child(webhook_url_row(url, cx)).child(
        Row::new("hook-secret", "Signing secret").control(copy(
            "copy-hook-secret",
            "Copy secret",
            secret,
            cx,
        )),
    )
}

fn webhook_actions_group(
    id: &Arc<str>,
    view: &WeakEntity<Workspace>,
    history: &super::bots_ui::WatchHistory,
    input: &Entity<InputState>,
) -> Group {
    let connect = WeakEntity::clone(view);
    let revoke = WeakEntity::clone(view);
    let create_id = Arc::clone(id);
    let provided = history.secret_source == ReceiverSecretSource::Provided;
    let mut group = Group::new();
    if provided {
        group =
            group.child(StackedField::new("Signing secret from sender").control(text_field(input)));
    }
    let input = Entity::clone(input);
    let revoke_id = Arc::clone(id);
    group.child(
        Row::new("https-hook", "Webhook credentials")
            .subtitle(if !history.connected {
                "Connect an external sender to this watch."
            } else if provided {
                "Replace the signing secret with the one from your sender."
            } else {
                "Rotate the secret and update it in your sender."
            })
            .control(
                button(
                    "connect-watch",
                    if !history.connected {
                        "Connect"
                    } else if provided {
                        "Save secret"
                    } else {
                        "Rotate secret"
                    },
                )
                .on_click(move |_, window, cx| {
                    if let Some(view) = connect.upgrade() {
                        view.update(cx, |this, cx| {
                            let request_id = crate::gateway::request_id();
                            let (pending, secret) = if provided {
                                let value = input.read(cx).value();
                                if value.trim().is_empty() {
                                    this.report("Paste the signing secret from the sender.");
                                    return;
                                }
                                (Pending::Routine, Some(value.trim().to_owned()))
                            } else {
                                (Pending::GeneratedWatchSecret, None)
                            };
                            this.track_bots_request(
                                Arc::clone(&request_id),
                                pending,
                                ClientMessage::ConnectWatch {
                                    request_id,
                                    routine_id: Arc::clone(&create_id),
                                    secret,
                                },
                                cx,
                            );
                            window.close_dialog(cx);
                        });
                    }
                }),
            )
            .when(history.connected, |row| {
                row.control(button("disconnect-watch", "Disconnect").on_click(
                    move |_, window, cx| {
                        if let Some(view) = revoke.upgrade() {
                            view.update(cx, |this, cx| {
                                let request_id = crate::gateway::request_id();
                                this.track_bots_request(
                                    Arc::clone(&request_id),
                                    Pending::Routine,
                                    ClientMessage::DisconnectWatch {
                                        request_id,
                                        routine_id: Arc::clone(&revoke_id),
                                    },
                                    cx,
                                );
                                window.close_dialog(cx);
                            });
                        }
                    },
                ))
            }),
    )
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

    pub(super) fn watch_connect_dialog(
        &mut self,
        id: &Arc<str>,
        command: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = Arc::clone(id);
        let request_id = crate::gateway::request_id();
        self.bots.watch_history = None;
        self.track_bots_request(
            Arc::clone(&request_id),
            Pending::Routine,
            ClientMessage::WatchHistory {
                request_id,
                routine_id: Arc::clone(&id),
            },
            cx,
        );
        let command = SharedString::from(format!("{command} --receiver {id}"));
        let url = self
            .watch_public_address()
            .map(|origin| SharedString::from(format!("{origin}/hooks/{id}")));
        let secret_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Paste signing secret")
        });
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let palette = crate::ui::primitives::palette(cx);
            let mut body = dialog_body().child(dialog_heading(
                "hi.link",
                "Connect hook",
                "When your service or script sends this event, the watch runs its prompt.",
                &palette,
            ));
            if let Some(view) = view.upgrade()
                && let Some(history) = &view.read(cx).bots.watch_history
                && history.routine == id
            {
                let mut activity =
                    Group::new().child(Row::new("connection-status", "External webhook").status(
                        if history.connected {
                            palette.signal
                        } else {
                            palette.muted
                        },
                        if history.connected {
                            "Connected"
                        } else {
                            "Disconnected"
                        },
                    ));
                for (index, delivery) in history.deliveries.iter().enumerate() {
                    activity = activity.child(
                        Row::new(
                            SharedString::from(format!("receipt-{index}")),
                            super::schedule::format_local(delivery.received_at),
                        )
                        .dense()
                        .value(format!("{} · {}", delivery.http_status, delivery.status)),
                    );
                }
                body = body.child(activity);
                if let Some(url) = &url {
                    body = body.child(Group::new().child(webhook_url_row(url, cx)));
                    body = body.child(webhook_actions_group(
                        &id,
                        &view.downgrade(),
                        history,
                        &secret_input,
                    ));
                }
            }
            body = body.child(Group::new().child(command_row(&command, cx)));
            dialog.w(width::DIALOG_FORM).child(body)
        });
    }

    pub(super) fn watch_credential_dialog(
        url: String,
        secret: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = SharedString::from(url);
        let secret: Arc<str> = Arc::from(secret);
        window.open_dialog(cx, move |dialog, _, cx| {
            let palette = crate::ui::primitives::palette(cx);
            let setup = credential_rows(Group::new(), &url, &secret, cx);
            dialog.w(width::DIALOG_FORM).child(
                dialog_body()
                    .child(dialog_heading(
                        "hi.link",
                        "Connect hook",
                        "Update the endpoint and secret in the sender. Open Receiver activity to check the next delivery.",
                        &palette,
                    ))
                    .child(setup),
            )
        });
    }
}
