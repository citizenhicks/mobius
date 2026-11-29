//! A Watch sender can be connected and verified while its automation is still a draft.
use super::Pending;
use super::routine_form::{RoutineForm, SaveState};
use super::watch::{command_row, copy, emit_command, webhook_url_row};
use crate::ui::Workspace;
use crate::ui::primitives::{
    Card, CardDetail, CardGrid, Group, Row, StackedField, Type, Typography as _, button,
    dialog_body, inline_button, settings_button, space, symbol_icon_or, text_field,
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, ParentElement as _, SharedString, Styled as _,
    WeakEntity, Window, div,
};
use gpui_component::Disableable as _;
use gpui_component::button::ButtonVariants;
use gpui_component::input::{InputEvent, InputState};
use mobius_gateway::wire::{
    ClientMessage, ReceiverPreset, ReceiverSecretSource, ServerMessage, WatchSample,
    WebhookReceiverConfig,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy)]
enum SecretAction {
    KeepExisting,
    Rotate,
    FromInput,
}

pub(super) struct WatchSetup {
    pub(super) id: Arc<str>,
    pub(super) name: String,

    command: SharedString,
    url: Option<SharedString>,
    pub(super) secret: Option<Arc<str>>,
    presets: Arc<[ReceiverPreset]>,
    source: usize,
    pub(super) configured_preset: Option<Arc<str>>,
    pub(super) configuring: bool,
    selected_events: Vec<String>,
    advanced: Option<WebhookReceiverConfig>,
    secret_input: Entity<InputState>,
    custom_events: Entity<InputState>,
    match_path: Entity<InputState>,
    match_value: Entity<InputState>,
    pub(super) sample: Option<WatchSample>,
    pub(super) received_at: Option<i64>,
    pub(super) tested: bool,
}

impl WatchSetup {
    fn has_external_presets(&self) -> bool {
        self.url.is_some() && self.presets.iter().any(|preset| preset.config.is_some())
    }

    fn active_preset(&self) -> Option<&ReceiverPreset> {
        self.presets
            .get(self.source)
            .filter(|preset| preset.config.is_some())
    }

    fn preset_ready_for_updates(&self, preset: &ReceiverPreset) -> bool {
        match preset.secret_source {
            ReceiverSecretSource::Generated => true,
            ReceiverSecretSource::Provided => {
                self.configured_preset.as_deref() == Some(preset.id.as_str())
            }
        }
    }

    pub(super) fn ready_to_save(&self) -> bool {
        self.presets.get(self.source).is_some_and(|preset| {
            preset.config.is_none()
                || (!self.configuring
                    && self.configured_preset.as_deref() == Some(preset.id.as_str()))
        })
    }

    fn build_config(&self, preset: &ReceiverPreset, cx: &App) -> Option<WebhookReceiverConfig> {
        let mut config = self.advanced.as_ref().or(preset.config.as_ref())?.clone(); // rules-allow: the gateway owns the submitted copy of the editable receiver configuration
        config.secret_source = preset.secret_source;
        if self.advanced.is_none() {
            let mut events: Vec<String> = Vec::new();
            for event in &self.selected_events {
                if !events.iter().any(|existing| existing == event) {
                    events.push(event.as_str().to_owned());
                }
            }
            for event in self
                .custom_events
                .read(cx)
                .value()
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !events.iter().any(|existing| existing == event) {
                    events.push(event.to_owned());
                }
            }
            config.events = events;

            let raw_path = self.match_path.read(cx).value();
            let raw_value = self.match_value.read(cx).value();
            let path = raw_path.trim();
            let value = raw_value.trim();
            if !path.is_empty() && !value.is_empty() {
                let pointer = if path.starts_with('/') {
                    path.to_owned()
                } else {
                    format!("/{path}")
                };
                let mut matches = BTreeMap::new();
                matches.insert(pointer, serde_json::Value::String(value.to_owned()));
                config.matches = matches;
            } else {
                config.matches.clear();
            }
        }
        Some(config)
    }
}

impl Workspace {
    pub(super) fn observe_watch_draft(
        &self,
        form: &Entity<RoutineForm>,
        bot: &Arc<str>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(gateway) = &self.client.state.gateway {
            form.update(cx, |f, _| {
                f.watch_presets = Arc::clone(&gateway.watch_presets);
                f.watch_origin = self.watch_public_address();
            });
        }
        let editor = form.downgrade();
        let epoch = self.client.epoch;
        let bot = Arc::clone(bot);
        let input = Entity::clone(&form.read(cx).inputs.event);
        cx.subscribe_in(
            &input,
            window,
            move |this, input, event: &InputEvent, window, cx| {
                if this.client.epoch != epoch || !matches!(event, InputEvent::Change) {
                    return;
                }
                let Some(form) = editor.upgrade() else { return };
                let name = input.read(cx).value();
                let old = form.update(cx, |draft, _| {
                    draft.watch_setup.take_if(|s| s.name != name.trim())
                });
                if let Some(old) = old {
                    this.discard_watch_setup(old.id, cx);
                }
                let editor = form.downgrade();
                let bot = Arc::clone(&bot);
                let task = cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(350))
                        .await;
                    let _closed = this.update_in(cx, |this, window, cx| {
                        if this.gateway_dialog_ready(epoch)
                            && let Some(form) = editor.upgrade()
                        {
                            this.prepare_watch(&form, &bot, window, cx);
                        }
                    });
                });
                form.update(cx, |draft, _| draft.prepare_task = Some(task));
            },
        )
        .detach();
        cx.observe_release(form, move |this, form, cx| {
            if this.client.epoch == epoch
                && (matches!(form.save, SaveState::Editing) || !form.watch)
                && let Some(setup) = form.watch_setup.take()
            {
                this.discard_watch_setup(setup.id, cx);
            }
        })
        .detach();
    }

    fn discard_watch_setup(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        self.send(
            ClientMessage::DisconnectWatch {
                request_id: crate::gateway::request_id(),
                routine_id: id,
            },
            cx,
        );
    }

    pub(super) fn prepare_watch(
        &mut self,
        form: &Entity<RoutineForm>,
        bot: &Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = form.read(cx);
        let name = draft.inputs.event.read(cx).value().trim().to_owned();
        if draft.preparing_watch
            || draft.busy()
            || !draft.watch
            || draft.watch_source.is_none()
            || name.is_empty()
            || name.len() > 128
        {
            return;
        }
        if draft
            .watch_setup
            .as_ref()
            .is_some_and(|setup| setup.name == name)
        {
            return;
        }
        let id = crate::gateway::request_id();
        let pending =
            Pending::PrepareWatch(form.downgrade(), Arc::clone(bot), String::clone(&name)); // rules-allow: the asynchronous reply is checked against the exact name sent
        if self.track_bots_request(
            Arc::clone(&id),
            pending,
            ClientMessage::PrepareWatch {
                request_id: id,
                bot_id: Arc::clone(bot),
                name,
            },
            cx,
        ) {
            form.update(cx, |f, _| f.preparing_watch = true);
            window.refresh();
        }
    }

    pub(super) fn watch_prepared(
        &mut self,
        message: &ServerMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ServerMessage::WatchPrepared {
            request_id,
            setup_id: id,
            path,
            ..
        } = message
        else {
            return;
        };
        let Some(Pending::PrepareWatch(form, bot, name)) = self.bots.pending.remove(request_id)
        else {
            return;
        };
        let Some(form) = form.upgrade() else {
            self.discard_watch_setup(Arc::clone(id), cx);
            return;
        };
        form.update(cx, |form, _| form.preparing_watch = false);
        let draft = form.read(cx);
        if !draft.watch || name != draft.inputs.event.read(cx).value().trim() {
            self.discard_watch_setup(Arc::clone(id), cx);
            self.prepare_watch(&form, &bot, window, cx);
            return;
        }
        let Some(source) = draft.watch_source else {
            self.discard_watch_setup(Arc::clone(id), cx);
            return;
        };
        let presets = Arc::clone(&draft.watch_presets);
        let command =
            SharedString::from(format!("{} --receiver {}", emit_command(&bot, &name), id));
        let url = draft
            .watch_origin
            .as_deref()
            .map(|origin| SharedString::from(format!("{origin}{path}")));
        let secret_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Paste signing secret")
        });
        let custom_events = cx.new(|cx| {
            InputState::new(window, cx).placeholder("All events (or comma-separated names)")
        });
        let match_path = cx.new(|cx| InputState::new(window, cx).placeholder("/action"));
        let match_value = cx.new(|cx| InputState::new(window, cx).placeholder("opened"));
        self.bots.watch_form = Some(form.downgrade());
        form.update(cx, |form, _| {
            form.watch_setup = Some(WatchSetup {
                id: Arc::clone(id),
                name,
                command,
                url,
                secret: None,
                presets,
                source,
                configured_preset: None,
                configuring: false,
                selected_events: Vec::new(),
                advanced: None,
                secret_input,
                custom_events,
                match_path,
                match_value,
                sample: None,
                received_at: None,
                tested: false,
            });
        });
        if form
            .read(cx)
            .watch_setup
            .as_ref()
            .and_then(WatchSetup::active_preset)
            .is_some_and(|preset| preset.secret_source == ReceiverSecretSource::Generated)
        {
            self.configure_watch(&form, SecretAction::KeepExisting, window, cx);
        }
        window.refresh();
    }

    fn select_watch_source(
        &mut self,
        form: &Entity<RoutineForm>,
        source: usize,
        bot: &Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if form.read(cx).watch_source != Some(source) {
            let old = form.update(cx, |draft, _| {
                draft.watch_source = Some(source);
                draft.watch_setup.take()
            });
            if let Some(old) = old {
                self.discard_watch_setup(old.id, cx);
            }
        }
        self.prepare_watch(form, bot, window, cx);
        window.refresh();
    }

    fn toggle_watch_event(
        &mut self,
        form: &Entity<RoutineForm>,
        event: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_apply = form.update(cx, |f, cx| {
            let Some(setup) = &mut f.watch_setup else {
                return false;
            };
            setup.advanced = None;
            if let Some(pos) = setup.selected_events.iter().position(|e| e == event) {
                setup.selected_events.remove(pos);
            } else {
                setup.selected_events.push(event.to_owned());
            }
            cx.notify();
            setup
                .active_preset()
                .is_some_and(|preset| setup.preset_ready_for_updates(preset))
        });
        if should_apply {
            self.configure_watch(form, SecretAction::KeepExisting, window, cx);
        } else {
            window.refresh();
        }
    }

    fn configure_watch(
        &mut self,
        form: &Entity<RoutineForm>,
        secret_action: SecretAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(setup) = &form.read(cx).watch_setup else {
            return;
        };
        if setup.configuring {
            return;
        }
        let Some(preset) = setup.active_preset() else {
            return;
        };
        let secret = match secret_action {
            SecretAction::KeepExisting => setup.secret.as_deref().map(str::to_owned),
            SecretAction::Rotate => None,
            SecretAction::FromInput => {
                let raw = setup.secret_input.read(cx).value();
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    self.report("Paste the signing secret from the sender.");
                    return;
                }
                Some(trimmed.to_owned())
            }
        };
        let Some(config) = setup.build_config(preset, cx) else {
            return;
        };
        let setup_id = Arc::clone(&setup.id);
        let preset_id: Arc<str> = Arc::from(preset.id.as_str());
        let clear_input = matches!(secret_action, SecretAction::FromInput);
        let input = Entity::clone(&setup.secret_input);
        let request_id = crate::gateway::request_id();
        if self.track_bots_request(
            Arc::clone(&request_id),
            Pending::ConfigureWatch(form.downgrade(), Arc::clone(&setup_id), preset_id),
            ClientMessage::ConfigureWatch {
                request_id,
                setup_id,
                config: Box::new(config),
                secret,
            },
            cx,
        ) {
            form.update(cx, |f, cx| {
                if let Some(s) = &mut f.watch_setup {
                    s.configuring = true;
                    cx.notify();
                }
            });
            if clear_input {
                input.update(cx, |i, cx| i.set_value("", window, cx));
            }
            window.refresh();
        }
    }
}

pub(super) fn source_grid(
    form: &Entity<RoutineForm>,
    bot: &Arc<str>,
    workspace: &WeakEntity<Workspace>,
    epoch: u64,
    cx: &App,
) -> CardGrid {
    let draft = form.read(cx);
    let tiles = draft
        .watch_presets
        .iter()
        .enumerate()
        .filter(|(_, preset)| preset.config.is_none() || draft.watch_origin.is_some())
        .map(|(source, preset)| {
            let workspace = WeakEntity::clone(workspace);
            let editor = form.downgrade();
            let bot = Arc::clone(bot);
            Card::new(
                SharedString::from(format!("watch-source-{}", preset.id)),
                SharedString::from(preset.label.as_str()),
                symbol_icon_or(preset.symbol.as_ref(), "hi.plugsConnected"),
            )
            .detail(CardDetail::Selection(draft.watch_source == Some(source)))
            .disabled(draft.busy())
            .on_click(move |_, window, cx| {
                if let (Some(view), Some(editor)) = (workspace.upgrade(), editor.upgrade()) {
                    view.update(cx, |this, cx| {
                        if this.gateway_dialog_ready(epoch) {
                            this.select_watch_source(&editor, source, &bot, window, cx);
                        }
                    });
                }
            })
        });
    CardGrid::paired(tiles)
}

pub(super) fn source_details(
    form: &Entity<RoutineForm>,
    workspace: &WeakEntity<Workspace>,
    epoch: u64,
    cx: &App,
) -> Option<gpui::Div> {
    let draft = form.read(cx);
    let p = cx.global::<crate::ui::theme::Palette>();
    let Some(setup) = draft.watch_setup.as_ref() else {
        let instruction = draft
            .watch_presets
            .get(draft.watch_source?)?
            .instructions
            .as_str();
        return Some(
            div()
                .typography(Type::Caption)
                .text_color(p.muted)
                .child(SharedString::from(instruction)),
        );
    };
    Some(match setup.active_preset() {
        Some(preset) => preset_setup_body(setup, preset, form, workspace, epoch, p, cx),
        None => {
            dialog_body()
                .child(div().typography(Type::Caption).text_color(p.muted).child(
                    SharedString::from(
                        draft.watch_presets.get(setup.source)?.instructions.as_str(),
                    ),
                ))
                .child(local_script_body(setup, form, workspace, epoch, cx))
        }
    })
}

fn preset_setup_body(
    setup: &WatchSetup,
    preset: &ReceiverPreset,
    form: &Entity<RoutineForm>,
    workspace: &WeakEntity<Workspace>,
    epoch: u64,
    p: &crate::ui::theme::Palette,
    cx: &App,
) -> gpui::Div {
    let secret_saved = setup.preset_ready_for_updates(preset);
    dialog_body()
        .child(
            div()
                .typography(Type::Caption)
                .text_color(p.muted)
                .child(SharedString::from(preset.instructions.as_str())),
        )
        .child(credentials_group(
            setup,
            preset,
            secret_saved,
            form,
            workspace,
            epoch,
            cx,
        ))
        .child(filters_group(
            setup,
            preset,
            secret_saved,
            form,
            workspace,
            epoch,
            cx,
        ))
        .child(live_status_group(setup, secret_saved, p))
}

fn credentials_group(
    setup: &WatchSetup,
    preset: &ReceiverPreset,
    secret_saved: bool,
    form: &Entity<RoutineForm>,
    workspace: &WeakEntity<Workspace>,
    epoch: u64,
    cx: &App,
) -> Group {
    let mut credentials = Group::new();
    if let Some(url) = &setup.url {
        credentials = credentials.child(webhook_url_row(url, cx));
    }
    match preset.secret_source {
        ReceiverSecretSource::Generated => {
            if let Some(secret) = &setup.secret {
                let rotate_view = WeakEntity::clone(workspace);
                let rotate_form = form.downgrade();
                credentials = credentials.child(
                    Row::new("hook-secret", "Signing secret")
                        .control(copy("copy-hook-secret", "Copy secret", secret, cx))
                        .control(
                            inline_button(
                                "rotate-hook-secret",
                                "Rotate secret",
                                "hi.arrowClockwise",
                                cx,
                            )
                            .disabled(setup.configuring)
                            .on_click(move |_, window, cx| {
                                if let (Some(view), Some(editor)) =
                                    (rotate_view.upgrade(), rotate_form.upgrade())
                                {
                                    view.update(cx, |this, cx| {
                                        if this.gateway_dialog_ready(epoch) {
                                            this.configure_watch(
                                                &editor,
                                                SecretAction::Rotate,
                                                window,
                                                cx,
                                            );
                                        }
                                    });
                                }
                            }),
                        ),
                );
            }
        }
        ReceiverSecretSource::Provided => {
            credentials = credentials.child(provided_secret_field(
                setup,
                secret_saved,
                form,
                workspace,
                epoch,
            ));
        }
    }
    credentials
}

fn provided_secret_field(
    setup: &WatchSetup,
    secret_saved: bool,
    form: &Entity<RoutineForm>,
    workspace: &WeakEntity<Workspace>,
    epoch: u64,
) -> StackedField {
    let save_view = WeakEntity::clone(workspace);
    let save_form = form.downgrade();
    let save_label = if secret_saved {
        "Update secret"
    } else {
        "Save secret"
    };
    let help = if secret_saved {
        "Signing secret saved. Paste a new secret to replace it."
    } else {
        "Paste the signing secret from the sender to start verifying events."
    };
    StackedField::new("Signing secret").help(help).control(
        div()
            .flex()
            .items_center()
            .gap(space::S)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(text_field(&setup.secret_input)),
            )
            .child(
                button("save-hook-secret", save_label)
                    .when(!secret_saved, ButtonVariants::primary)
                    .disabled(setup.configuring)
                    .on_click(move |_, window, cx| {
                        if let (Some(view), Some(editor)) =
                            (save_view.upgrade(), save_form.upgrade())
                        {
                            view.update(cx, |this, cx| {
                                if this.gateway_dialog_ready(epoch) {
                                    this.configure_watch(
                                        &editor,
                                        SecretAction::FromInput,
                                        window,
                                        cx,
                                    );
                                }
                            });
                        }
                    }),
            ),
    )
}

fn filters_group(
    setup: &WatchSetup,
    preset: &ReceiverPreset,
    secret_saved: bool,
    form: &Entity<RoutineForm>,
    workspace: &WeakEntity<Workspace>,
    epoch: u64,
    cx: &App,
) -> Group {
    Group::new()
        .child(events_filter_field(
            setup,
            preset,
            secret_saved,
            form,
            workspace,
            epoch,
            cx,
        ))
        .child(match_filter_field(
            setup,
            secret_saved,
            form,
            workspace,
            epoch,
        ))
        .child(advanced_rules_row(
            setup, preset, form, workspace, epoch, cx,
        ))
}

fn events_filter_field(
    setup: &WatchSetup,
    preset: &ReceiverPreset,
    secret_saved: bool,
    form: &Entity<RoutineForm>,
    workspace: &WeakEntity<Workspace>,
    epoch: u64,
    cx: &App,
) -> StackedField {
    if preset.suggested_events.is_empty() {
        let apply_view = WeakEntity::clone(workspace);
        let apply_form = form.downgrade();
        return StackedField::new("Events")
            .help("Leave blank to accept all events.")
            .control(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(text_field(&setup.custom_events)),
                    )
                    .child(
                        settings_button("apply-custom-events", "Apply")
                            .disabled(setup.configuring || !secret_saved)
                            .on_click(move |_, window, cx| {
                                if let (Some(view), Some(editor)) =
                                    (apply_view.upgrade(), apply_form.upgrade())
                                {
                                    view.update(cx, |this, cx| {
                                        if this.gateway_dialog_ready(epoch) {
                                            editor.update(cx, |f, _| {
                                                if let Some(s) = &mut f.watch_setup {
                                                    s.advanced = None;
                                                }
                                            });
                                            this.configure_watch(
                                                &editor,
                                                SecretAction::KeepExisting,
                                                window,
                                                cx,
                                            );
                                        }
                                    });
                                }
                            }),
                    ),
            );
    }
    let mut choices = div().flex().flex_wrap().gap(space::S);
    for (index, event) in preset.suggested_events.iter().enumerate() {
        let selected = setup.selected_events.iter().any(|e| e == event);
        let event_name: Arc<str> = Arc::from(event.as_str());
        let view = WeakEntity::clone(workspace);
        let editor = form.downgrade();
        choices = choices.child(
            button(
                SharedString::from(format!("suggested-event-{index}")),
                SharedString::from(event.as_str()),
            )
            .toggled(selected)
            .when(selected, |button| {
                let palette = cx.global::<crate::ui::theme::Palette>();
                button.primary().icon(
                    crate::ui::primitives::icon("hi.check", palette)
                        .text_color(palette.on_button_accent()),
                )
            })
            .disabled(setup.configuring)
            .on_click(move |_, window, cx| {
                if let (Some(view), Some(editor)) = (view.upgrade(), editor.upgrade()) {
                    view.update(cx, |this, cx| {
                        if this.gateway_dialog_ready(epoch) {
                            this.toggle_watch_event(&editor, &event_name, window, cx);
                        }
                    });
                }
            }),
        );
    }
    StackedField::new("Events")
        .help("Select events to filter. With none selected, all events are accepted.")
        .control(choices)
}

fn match_filter_field(
    setup: &WatchSetup,
    secret_saved: bool,
    form: &Entity<RoutineForm>,
    workspace: &WeakEntity<Workspace>,
    epoch: u64,
) -> StackedField {
    let match_view = WeakEntity::clone(workspace);
    let match_form = form.downgrade();
    StackedField::new("Match field")
        .help("Optional JSON Pointer filter (for example /action = opened).")
        .control(
            div()
                .flex()
                .items_center()
                .gap(space::S)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(text_field(&setup.match_path)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(text_field(&setup.match_value)),
                )
                .child(
                    settings_button("apply-match", "Apply")
                        .disabled(setup.configuring || !secret_saved)
                        .on_click(move |_, window, cx| {
                            if let (Some(view), Some(editor)) =
                                (match_view.upgrade(), match_form.upgrade())
                            {
                                view.update(cx, |this, cx| {
                                    if this.gateway_dialog_ready(epoch) {
                                        editor.update(cx, |f, _| {
                                            if let Some(s) = &mut f.watch_setup {
                                                s.advanced = None;
                                            }
                                        });
                                        this.configure_watch(
                                            &editor,
                                            SecretAction::KeepExisting,
                                            window,
                                            cx,
                                        );
                                    }
                                });
                            }
                        }),
                ),
        )
}

fn advanced_rules_row(
    setup: &WatchSetup,
    preset: &ReceiverPreset,
    form: &Entity<RoutineForm>,
    workspace: &WeakEntity<Workspace>,
    epoch: u64,
    cx: &App,
) -> Row {
    let advanced_view = WeakEntity::clone(workspace);
    let advanced_form = form.downgrade();
    let current_config = setup.build_config(preset, cx);
    let settings = serde_json::to_string_pretty(&current_config).unwrap_or_default();
    let edit_rules = settings_button("receiver-rules", "Edit JSON")
        .disabled(setup.configuring)
        .on_click(move |_, window, cx| {
            let editor = WeakEntity::clone(&advanced_form);
            if let Some(view) = advanced_view.upgrade() {
                view.update(cx, |this, cx| {
                    this.edit_text(
                        crate::ui::primitives::TextEdit::new("Receiver rules", settings.as_str())
                            .kind(crate::ui::primitives::EditKind::Multiline { min: 5, max: 12 })
                            .caption(
                                "Set authentication, matching fields and the fields sent to the Bot.",
                            ),
                        window,
                        cx,
                        move |this, value, window, cx| {
                            let Ok(config) = serde_json::from_str(&value) else {
                                this.report("Check the receiver rules JSON.");
                                return false;
                            };
                            if let Some(editor) = editor.upgrade() {
                                let should_apply = editor.update(cx, |f, _| {
                                    let Some(s) = &mut f.watch_setup else {
                                        return false;
                                    };
                                    s.advanced = Some(config);
                                    s.active_preset()
                                        .is_some_and(|p| s.preset_ready_for_updates(p))
                                });
                                if should_apply && this.gateway_dialog_ready(epoch) {
                                    this.configure_watch(
                                        &editor,
                                        SecretAction::KeepExisting,
                                        window,
                                        cx,
                                    );
                                } else {
                                    window.refresh();
                                }
                            }
                            true
                        },
                    );
                });
            }
        });
    Row::new("advanced-rules", "Advanced rules")
        .dense()
        .control(edit_rules)
}

fn live_status_group(
    setup: &WatchSetup,
    secret_saved: bool,
    p: &crate::ui::theme::Palette,
) -> Group {
    let (status_tone, status_label, status_detail) = if let Some(at) = setup.received_at {
        (
            p.signal,
            "Connected",
            format!("Received {}", super::schedule::format_local(at)),
        )
    } else if setup.configuring {
        (
            p.muted,
            "Updating",
            "Applying receiver settings...".to_owned(),
        )
    } else if !secret_saved {
        (
            p.warning,
            "Secret needed",
            "Save the signing secret from the sender, then send a test event.".to_owned(),
        )
    } else {
        (
            p.muted,
            "Waiting",
            "Send a test event from the sender. The prompt starts running after you create the watch."
                .to_owned(),
        )
    };
    let mut live = Group::new().child(
        Row::new("sender-status", "Connection")
            .status(status_tone, status_label)
            .subtitle(status_detail),
    );
    if let Some(sample) = &setup.sample {
        let mut event_row = Row::new(
            "sample-event",
            SharedString::from(sample.event_name.as_str()),
        )
        .dense()
        .status(
            if sample.matched { p.signal } else { p.muted },
            if sample.matched {
                "Matched"
            } else {
                "Filtered"
            },
        );
        if let Some(summary) = sample.headers_summary.as_deref().filter(|s| !s.is_empty()) {
            event_row = event_row.subtitle(SharedString::from(summary));
        }
        live = live.child(event_row).child(
            StackedField::new("Latest payload").control(
                div()
                    .typography(Type::Code)
                    .child(SharedString::from(sample.preview.as_str())),
            ),
        );
    }
    live
}

fn local_script_body(
    setup: &WatchSetup,
    form: &Entity<RoutineForm>,
    workspace: &WeakEntity<Workspace>,
    epoch: u64,
    cx: &App,
) -> gpui::Div {
    let mut group = Group::new().child(command_row(&setup.command, cx));
    if let Some(sample) = &setup.sample {
        group = group.child(
            StackedField::new(if sample.matched {
                "Matched event"
            } else {
                "Filtered event"
            })
            .help(format!(
                "{}  {}  {}",
                sample.event_name,
                sample.headers_summary.as_deref().unwrap_or_default(),
                sample.preview
            )),
        );
    }
    let status = setup.received_at.map_or_else(
        || "Waiting for test event".to_owned(),
        |at| format!("Received {}", super::schedule::format_local(at)),
    );
    let view = WeakEntity::clone(workspace);
    let editor = form.downgrade();
    let setup_id = Arc::clone(&setup.id);
    let test_button = button("send-test", "Test gateway").on_click(move |_, _, cx| {
        if let Some(view) = view.upgrade() {
            view.update(cx, |this, cx| {
                if !this.gateway_dialog_ready(epoch) {
                    return;
                }
                let request_id = crate::gateway::request_id();
                let key = Arc::clone(&request_id);
                let setup_id = Arc::clone(&setup_id);
                let message = ClientMessage::TestWatchSetup {
                    request_id,
                    setup_id,
                };
                let pending = Pending::WatchStatus(WeakEntity::clone(&editor), true);
                this.track_bots_request(key, pending, message, cx);
            });
        }
    });
    let test_label = if setup.tested {
        "Gateway test passed"
    } else {
        "Gateway connection"
    };
    group = group
        .child(Row::new("sender-status", status))
        .child(Row::new("connection-test", test_label).control(test_button));
    if !setup.has_external_presets() {
        group = group.child(
            StackedField::new("External webhooks").help(
                "To receive events from another service, configure HTTPS or a public tunnel on this gateway.",
            ),
        );
    }
    dialog_body().child(group)
}
