//! A Watch sender can be connected and verified while its automation is still a draft.
use super::Pending;
use super::recipes::{source_glyph, watch_source};
use super::routine_dialog::{Editor, instructions_card, name_row};
use super::routine_form::{EventRule, RoutineForm, SaveState, Stage, rule_field, saved_rules};
use super::schedule::format_local;
use super::watch::{copy, copy_line, emit_command, line, secret_dots};
use crate::ui::Workspace;
use crate::ui::primitives::{
    Card, CardGrid, Group, Leading, MenuChoice, Row, Shape as _, Spinner, Type, Typography as _,
    chevron, glyph, heading, heading_menu, icon, inline_button, inset, palette, settings_button,
    space, status_dot, text_field, textarea,
};
use gpui::{
    AnyElement, App, Context, Entity, IntoElement as _, ParentElement as _, SharedString,
    Styled as _, Window, div,
};
use gpui_component::Disableable as _;
use gpui_component::input::InputEvent;
use mobius_gateway::wire::{
    ClientMessage, ExtensionKind, ReceiverPreset, ReceiverSecretSource, ServerMessage, WatchSample,
    WebhookReceiverConfig,
};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy)]
pub(super) enum SecretAction {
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
    pub(super) sample: Option<WatchSample>,
    pub(super) received_at: Option<i64>,
    pub(super) tested: bool,
}

impl WatchSetup {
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

    /// The preset's receiver rules, accepting `events` (none accepts all).
    fn build_config(preset: &ReceiverPreset, events: Vec<String>) -> Option<WebhookReceiverConfig> {
        let mut config = preset.config.as_ref()?.clone(); // rules-allow: the gateway owns the submitted copy of the preset's receiver configuration
        config.secret_source = preset.secret_source;
        config.events = events;
        config.matches.clear();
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
            let connected: std::collections::BTreeSet<Arc<str>> = gateway
                .agent_catalog
                .extensions
                .iter()
                .filter(|ext| ext.kind == ExtensionKind::Connector && ext.webhook_connected)
                .map(|ext| Arc::clone(&ext.name))
                .collect();
            form.update(cx, |f, _| {
                f.watch_presets = Arc::clone(&gateway.watch_presets);
                f.watch_origin = self.watch_public_address();
                f.connected_connectors = connected;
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
            || !matches!(draft.stage, Stage::Connect(_))
            || draft.uses_connected_connector()
            || !reachable(draft)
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
        // The reply is for a name since changed, or a flow since left.
        if !matches!(draft.stage, Stage::Connect(_))
            || name != draft.inputs.event.read(cx).value().trim()
        {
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
        self.bots.watch_form = Some(form.downgrade());
        form.update(cx, |form, _| {
            form.replaces_secret = false;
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

    /// Connect on a source's page: its setup starts, under the source's own name when it
    /// lists its events and under the name typed on the first step when it does not.
    pub(super) fn connect_source(
        &mut self,
        form: &Entity<RoutineForm>,
        bot: &Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = form.read(cx);
        let Some(source) = draft.source() else { return };
        let listed = !source.suggested_events.is_empty();
        let name = if listed { source.id.as_str() } else { "" }.to_owned();
        let connected = draft.uses_connected_connector();
        let event = Entity::clone(&draft.inputs.event);
        event.update(cx, |input, cx| input.set_value(&name, window, cx));
        let rule = listed.then(|| EventRule {
            event: None,
            instruction: rule_field("", window, cx),
        });
        form.update(cx, |form, _| {
            form.stage = if connected {
                Stage::Connect(2)
            } else {
                Stage::Connect(0)
            };
            form.rules = rule.into_iter().collect();
        });
        if !connected {
            self.prepare_watch(form, bot, window, cx);
        }
    }

    /// Back from the first step: the source's page again, and nothing reserved for it.
    pub(super) fn leave_connect(&mut self, form: &Entity<RoutineForm>, cx: &mut Context<Self>) {
        let old = form.update(cx, |form, _| {
            form.stage = Stage::Source;
            form.rules.clear();
            form.watch_setup.take()
        });
        if let Some(old) = old {
            self.discard_watch_setup(old.id, cx);
        }
    }

    /// The cards changed: a paired receiver takes the events they now name.
    fn rules_changed(
        &mut self,
        form: &Entity<RoutineForm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paired = form.read(cx).watch_setup.as_ref().is_some_and(|setup| {
            setup
                .active_preset()
                .is_some_and(|preset| setup.preset_ready_for_updates(preset))
        });
        if paired {
            self.configure_watch(form, SecretAction::KeepExisting, window, cx);
        }
    }

    /// A saved watch's cards, from the filter its receiver holds and its one instruction.
    pub(super) fn load_saved_rules(
        &self,
        routine: &str,
        filter: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = self
            .bots
            .watch_form
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
        else {
            return;
        };
        let draft = form.read(cx);
        if draft.routine_id.as_deref() != Some(routine) || draft.loaded_events.is_some() {
            return;
        }
        let name = draft.inputs.event.read(cx).value();
        let recipes = self
            .client
            .state
            .gateway
            .as_ref()
            .map_or(&[][..], |gateway| gateway.automation_recipes.as_slice());
        // Only a source that lists its events has cards.
        if watch_source(&name, &draft.watch_presets, recipes)
            .is_none_or(|source| source.suggested_events.is_empty())
        {
            return;
        }
        let saved = saved_rules(&draft.inputs.instructions.read(cx).value(), filter);
        let rules: Vec<_> = saved
            .into_iter()
            .map(|(event, text)| EventRule {
                event,
                instruction: rule_field(&text, window, cx),
            })
            .collect();
        form.update(cx, |form, _| {
            let events = rules.iter().map(|rule| rule.event.clone()); // rules-allow: the cards are compared with the events they opened on
            form.loaded_events = Some(events.collect());
            form.rules = rules;
        });
    }

    pub(super) fn configure_watch(
        &mut self,
        form: &Entity<RoutineForm>,
        secret_action: SecretAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = form.read(cx);
        let Some(setup) = &draft.watch_setup else {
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
                // A pasted secret often carries a trailing newline the gateway rejects.
                let raw = draft.inputs.secret.read(cx).value();
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    self.report("Paste the signing secret from the sender.");
                    return;
                }
                Some(trimmed.to_owned())
            }
        };
        let Some(config) = WatchSetup::build_config(preset, draft.selected_events()) else {
            return;
        };
        let setup_id = Arc::clone(&setup.id);
        let preset_id: Arc<str> = Arc::from(preset.id.as_str());
        let clear_input = matches!(secret_action, SecretAction::FromInput);
        let input = Entity::clone(&draft.inputs.secret);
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
                f.replaces_secret = false;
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

/// A webhook needs an address its sender can reach.
pub(super) fn reachable(f: &RoutineForm) -> bool {
    f.source()
        .is_none_or(|source| source.config.is_none() || f.watch_origin.is_some())
}

/// What a new watch can listen to, as cards; one opens its page.
pub(super) fn sources(editor: &Editor, cx: &App) -> CardGrid {
    let draft = editor.form.read(cx);
    CardGrid::paired(
        draft
            .watch_presets
            .iter()
            .enumerate()
            .map(|(source, preset)| {
                Card::new(
                    SharedString::from(format!("watch-source-{}", preset.id)),
                    SharedString::from(preset.label.as_str()),
                    source_glyph(&preset.id),
                )
                .on_click(editor.act(move |_, form, _, cx| {
                    form.update(cx, |form, _| {
                        form.watch_source = Some(source);
                        form.events_open = false;
                        form.stage = Stage::Source;
                    });
                }))
            }),
    )
}

/// A row that folds the rows after it: its count while shut, a caret either way.
pub(super) fn fold(
    id: &'static str,
    title: &'static str,
    count: usize,
    open: bool,
    editor: &Editor,
    toggle: fn(&mut RoutineForm),
    cx: &App,
) -> Row {
    Row::new(id, title)
        .value(count.to_string())
        .control(chevron(open, &palette(cx)))
        .on_click(editor.act(move |_, form, _, cx| form.update(cx, |form, _| toggle(form))))
}

/// One watch source: what it is and what it sends. Connect, on the bar, starts its setup.
pub(super) fn source_page(editor: &Editor, cx: &App) -> Vec<AnyElement> {
    let p = palette(cx);
    let draft = editor.form.read(cx);
    let Some(source) = draft.source() else {
        return Vec::new();
    };
    let webhook = source.config.is_some();
    let caption = |text: SharedString| {
        div()
            .typography(Type::Caption)
            .text_color(p.muted)
            .child(text)
    };
    let mut page = vec![
        div()
            .flex()
            .items_center()
            .gap(space::S)
            .child(icon(source_glyph(&source.id), &p).size(glyph::HERO))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(space::XXS)
                    .child(heading(SharedString::from(source.label.as_str())))
                    .child(caption(
                        if webhook {
                            "Events sent to this bot by webhook"
                        } else {
                            "Events from a script on the gateway"
                        }
                        .into(),
                    )),
            )
            .into_any_element(),
    ];
    // However many there are, the events are one folded row until asked for.
    if !source.suggested_events.is_empty() {
        let mut events = Group::new().child(fold(
            "watch-events",
            "Events",
            source.suggested_events.len(),
            draft.events_open,
            editor,
            |form| form.events_open = !form.events_open,
            cx,
        ));
        if draft.events_open {
            for (index, event) in source.suggested_events.iter().enumerate() {
                events = events.child(
                    Row::new(
                        SharedString::from(format!("watch-event-{index}")),
                        SharedString::from(event.as_str()),
                    )
                    .mono_title()
                    .dense(),
                );
            }
        }
        page.push(events.into_any_element());
    }
    let security = match (webhook, source.secret_source) {
        (false, _) => "Runs on the gateway".to_owned(),
        (true, ReceiverSecretSource::Generated) => "Secret from möbius".to_owned(),
        (true, ReceiverSecretSource::Provided) => format!("Secret from {}", source.label),
    };
    let mut details = Group::new().child(Row::new("watch-security", "Security").value(security));
    if webhook {
        details = details.child(Row::new("watch-needs", "Needs").value("HTTPS address"));
    }
    if !reachable(draft) {
        details = details.footer("This gateway has no HTTPS address a webhook can reach.");
    }
    page.push(details.into_any_element());
    page
}

/// Pair the source, see an event arrive, then say what to do with each one.
/// A connected Connector skips pairing and testing and lands directly on the rules step.
pub(super) fn connect_flow(
    editor: &Editor,
    step: usize,
    window: &mut Window,
    cx: &mut App,
) -> Vec<AnyElement> {
    let p = palette(cx);
    let draft = editor.form.read(cx);
    let Some(source) = draft.source() else {
        return Vec::new();
    };
    let single_step = draft.uses_connected_connector();
    let active_step = if single_step { 2 } else { step };
    let label = source.label.as_str();
    let (title, caption) = match active_step {
        0 => (
            format!("Connect {label}"),
            source.instructions.as_str().to_owned(),
        ),
        1 => (
            "Send a test event".to_owned(),
            format!("Send an event from {label}, then check that it arrived."),
        ),
        _ => (
            "Choose what happens".to_owned(),
            if draft.reports() {
                "Say what this bot does with each event.".to_owned()
            } else {
                "Say what this bot does with each event, and where it answers.".to_owned()
            },
        ),
    };
    let scene = match active_step {
        0 => crate::ui::welcome::SetupScene::Gateway,
        1 => crate::ui::welcome::SetupScene::Provider,
        _ => crate::ui::welcome::SetupScene::Chat,
    };
    let artwork = crate::ui::welcome::setup_artwork(scene, 0.72, window, cx);
    let mut header = div()
        .flex()
        .flex_col()
        .items_center()
        .gap(space::S)
        .child(artwork);
    if !single_step {
        let progress = div()
            .w_full()
            .flex()
            .gap(space::XS)
            .children((0..3).map(|index| {
                div()
                    .flex_1()
                    .h(space::XS)
                    .pill_corners()
                    .bg(if index <= active_step {
                        p.accent
                    } else {
                        p.separator
                    })
            }));
        header = header.child(progress);
    }
    let header = header.child(heading(title)).child(
        div()
            .typography(Type::Caption)
            .text_color(p.muted)
            .text_center()
            .child(caption),
    );
    let mut flow = vec![header.into_any_element()];
    match active_step {
        0 => flow.push(pair_card(editor, cx).into_any_element()),
        1 => flow.push(test_card(editor, cx).into_any_element()),
        _ => flow.extend(instruction_cards(editor, cx)),
    }
    flow
}

/// Where the sender posts and the secret that signs it, on one card.
fn pair_card(editor: &Editor, cx: &App) -> Group {
    let draft = editor.form.read(cx);
    let mut card = Group::new();
    let Some(source) = draft.source() else {
        return card;
    };
    // A known service names its own event; your own sender needs one.
    if source.suggested_events.is_empty() {
        card = card.child(name_row(draft));
    }
    if !reachable(draft) {
        return card.footer(format!(
            "{} sends events through a webhook, which needs this gateway to be reachable over HTTPS.",
            source.label
        ));
    }
    let Some(setup) = &draft.watch_setup else {
        return if draft.preparing_watch {
            card.child(line(Spinner::new(glyph::INLINE), None::<AnyElement>))
        } else {
            card
        };
    };
    if source.config.is_none() {
        return card.child(copy_line(
            "copy-event-command",
            "Copy command",
            &setup.command,
            cx,
        ));
    }
    if let Some(url) = &setup.url {
        card = card.child(copy_line("copy-hook-url", "Copy URL", url, cx));
    }
    let configure = |action: SecretAction| {
        editor.act(move |this, form, window, cx| this.configure_watch(form, action, window, cx))
    };
    match source.secret_source {
        ReceiverSecretSource::Generated => match &setup.secret {
            Some(secret) => card.child(line(
                secret_dots(cx),
                [
                    inline_button(
                        "rotate-hook-secret",
                        "Rotate secret",
                        "hi.arrowClockwise",
                        cx,
                    )
                    .disabled(setup.configuring)
                    .on_click(configure(SecretAction::Rotate))
                    .into_any_element(),
                    copy("copy-hook-secret", "Copy secret", secret, cx).into_any_element(),
                ],
            )),
            None => card,
        },
        ReceiverSecretSource::Provided
            if setup.preset_ready_for_updates(source) && !draft.replaces_secret =>
        {
            card.child(line(
                secret_dots(cx),
                [inline_button(
                    "replace-hook-secret",
                    "Replace secret",
                    "hi.pencilSimple",
                    cx,
                )
                .on_click(editor.act(|_, form, _, cx| {
                    form.update(cx, |form, _| form.replaces_secret = true);
                }))
                .into_any_element()],
            ))
        }
        ReceiverSecretSource::Provided => card.child(line(
            text_field(&draft.inputs.secret).aria_label("Signing secret"),
            [
                inline_button("save-hook-secret", "Save secret", "hi.check", cx)
                    .disabled(
                        setup.configuring || draft.inputs.secret.read(cx).value().trim().is_empty(),
                    )
                    .on_click(configure(SecretAction::FromInput))
                    .into_any_element(),
            ],
        )),
    }
}

/// Whether an event has arrived, and a way to ask again.
fn test_card(editor: &Editor, cx: &App) -> Group {
    let p = palette(cx);
    let draft = editor.form.read(cx);
    let card = Group::new();
    let (Some(source), Some(setup)) = (draft.source(), &draft.watch_setup) else {
        return card;
    };
    let webhook = source.config.is_some();
    let (tone, state) = if setup.configuring {
        (None, "Updating…".to_owned())
    } else if let Some(at) = setup.received_at {
        (Some(p.signal), format!("Received {}", format_local(at)))
    } else if !webhook {
        let state = if setup.tested {
            "Gateway test passed"
        } else {
            "Waiting for test event"
        };
        (Some(p.muted), state.to_owned())
    } else if setup.sample.is_some() {
        (Some(p.muted), "Waiting for a matching event".to_owned())
    } else {
        (Some(p.muted), "Waiting for first event".to_owned())
    };
    let mark = match tone {
        Some(tone) => status_dot(tone).into_any_element(),
        None => Spinner::new(glyph::INLINE).into_any_element(),
    };
    // A script's check sends a sample through the gateway; a webhook's asks what arrived.
    let setup_id = Arc::clone(&setup.id);
    let check = inline_button(
        "check-watch",
        if webhook { "Check" } else { "Test gateway" },
        if webhook {
            "hi.arrowClockwise"
        } else {
            "hi.link"
        },
        cx,
    )
    .disabled(setup.configuring)
    .on_click(editor.act(move |this, form, _, cx| {
        let request_id = crate::gateway::request_id();
        let setup_id = Arc::clone(&setup_id);
        let message = if webhook {
            ClientMessage::GetWatchSetup {
                request_id: Arc::clone(&request_id),
                setup_id,
            }
        } else {
            ClientMessage::TestWatchSetup {
                request_id: Arc::clone(&request_id),
                setup_id,
            }
        };
        let pending = Pending::WatchStatus(form.downgrade(), !webhook);
        this.track_bots_request(request_id, pending, message, cx);
    }));
    let card = card.child(
        Row::new("watch-received", state)
            .leading(Leading::Content(mark))
            .control(check),
    );
    let Some(sample) = &setup.sample else {
        return card;
    };
    let mut event = Row::new(
        "sample-event",
        SharedString::from(sample.event_name.as_str()),
    )
    .dense()
    .value(if sample.matched {
        "Matched"
    } else {
        "Filtered"
    });
    if let Some(summary) = sample.headers_summary.as_deref().filter(|s| !s.is_empty()) {
        event = event.subtitle(SharedString::from(summary));
    }
    card.child(event).child(
        div()
            .px(space::L)
            .py(inset::ROW)
            .typography(Type::Code)
            .child(SharedString::from(sample.preview.as_str())),
    )
}

/// What the bot does with what the watch receives: one card per event when its source
/// lists them, else the watch's name and one instruction.
pub(super) fn instruction_cards(editor: &Editor, cx: &App) -> Vec<AnyElement> {
    let p = palette(cx);
    let draft = editor.form.read(cx);
    let events = editor.events(cx);
    if events.is_empty() || draft.rules.is_empty() {
        // The name of a new watch was given when it was paired.
        let name = (events.is_empty() && draft.stage == Stage::Edit)
            .then(|| Group::new().child(name_row(draft)).into_any_element());
        return name
            .into_iter()
            .chain([instructions_card(draft).into_any_element()])
            .collect();
    }
    let busy = draft.busy()
        || draft
            .watch_setup
            .as_ref()
            .is_some_and(|setup| setup.configuring);
    let mut cards: Vec<AnyElement> = Vec::new();
    for (index, rule) in draft.rules.iter().enumerate() {
        let choice = |event: Option<&String>| {
            let label = event.map_or("Any event", String::as_str).to_owned();
            let event = event.cloned(); // rules-allow: each menu item owns the event it selects
            MenuChoice::new(
                label,
                rule.event == event,
                editor.act(move |this, form, window, cx| {
                    let event = event.clone(); // rules-allow: the menu can be reused after the card takes its event
                    form.update(cx, |form, _| {
                        if let Some(rule) = form.rules.get_mut(index) {
                            rule.event = event;
                        }
                    });
                    this.rules_changed(form, window, cx);
                }),
            )
        };
        let choices = std::iter::once(choice(None))
            .chain(events.iter().map(|event| choice(Some(event))))
            .collect();
        let current = rule.event.as_deref().unwrap_or("Any event").to_owned();
        let menu = heading_menu(
            SharedString::from(format!("automation-event-{index}")),
            current,
            choices,
            p.accent,
            cx,
        )
        .disabled(busy);
        let remove = (draft.rules.len() > 1).then(|| {
            inline_button(
                SharedString::from(format!("remove-event-{index}")),
                "Remove event",
                "hi.trash",
                cx,
            )
            .disabled(busy)
            .on_click(editor.act(move |this, form, window, cx| {
                form.update(cx, |form, _| {
                    if index < form.rules.len() {
                        form.rules.remove(index);
                    }
                });
                this.rules_changed(form, window, cx);
            }))
            .into_any_element()
        });
        let field = textarea(&rule.instruction)
            .aria_label("What should this bot do?")
            .appearance(false)
            .disabled(draft.busy());
        cards.push(
            Group::new()
                .child(line(div().flex().child(menu), remove))
                .child(div().px(space::S).py(space::XS).child(field))
                .into_any_element(),
        );
    }
    if draft.rules.len() < events.len() && !busy {
        cards.push(
            // The app's own button, standing free of the cards it adds to.
            div()
                .flex()
                .child(
                    settings_button("automation-add-event", "Add event").on_click(editor.act(
                        |this, form, window, cx| {
                            let instruction = rule_field("", window, cx);
                            form.update(cx, |form, _| {
                                form.rules.push(EventRule {
                                    event: None,
                                    instruction,
                                });
                            });
                            this.rules_changed(form, window, cx);
                        },
                    )),
                )
                .into_any_element(),
        );
    }
    cards
}

#[cfg(feature = "snapshot")]
impl Workspace {
    /// A new watch at a later page, as clicks would leave it, on sources this gateway may
    /// lack: `step` is a step of Connect, or none for the source's own page.
    pub(in crate::ui) fn snapshot_watch(
        &self,
        bot_id: &Arc<str>,
        source: usize,
        step: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui::AppContext as _;
        let preset =
            |id: &str, label: &str, secret_source, events: &[&str], webhook: bool| ReceiverPreset {
                id: id.into(),
                label: label.into(),
                symbol: None,
                instructions: format!("Add the address and the secret to {label}'s webhook."),
                secret_source,
                suggested_events: events.iter().map(|event| (*event).to_owned()).collect(),
                config: webhook.then(Default::default),
            };
        let (generated, provided) = (
            ReceiverSecretSource::Generated,
            ReceiverSecretSource::Provided,
        );
        let presets: Arc<[ReceiverPreset]> = Arc::from([
            preset(
                "github",
                "GitHub",
                generated,
                &["push", "pull_request", "issues"],
                true,
            ),
            preset(
                "agentmail",
                "AgentMail",
                provided,
                &["message.received"],
                true,
            ),
            preset("custom", "Custom webhook", generated, &[], true),
            preset("local", "Local script", generated, &[], false),
        ]);
        let Some(picked) = presets.get(source) else {
            return;
        };
        let listed = picked.suggested_events.first().map(String::as_str);
        let name = listed.map_or("tests-finished", |_| picked.id.as_str());
        let inputs = super::routine_form::Inputs::new(None, window, cx);
        inputs
            .event
            .update(cx, |input, cx| input.set_value(name, window, cx));
        let rules = listed.map(|event| EventRule {
            event: Some(event.to_owned()),
            instruction: rule_field("Summarise what changed and say what needs me.", window, cx),
        });
        let form = cx.new(|_| RoutineForm::new(None, &[], inputs, self.min_interval()));
        self.open_automation(Arc::clone(bot_id), None, Entity::clone(&form), window, cx);
        let origin = "https://gateway.example.com";
        let generated = picked.secret_source == generated;
        let setup = step.map(|step| WatchSetup {
            id: Arc::from("snapshot"),
            name: name.to_owned(),
            command: format!("{} --receiver snapshot", emit_command(bot_id, name)).into(),
            url: picked
                .config
                .as_ref()
                .map(|_| format!("{origin}/hooks/snapshot").into()),
            secret: (generated || step > 0).then(|| Arc::from("snapshot")),
            presets: Arc::clone(&presets),
            source,
            configured_preset: (generated || step > 0).then(|| Arc::from(picked.id.as_str())),
            configuring: false,
            sample: None,
            received_at: None,
            tested: false,
        });
        form.update(cx, |form, _| {
            form.watch = true;
            form.from_sources = true;
            form.watch_presets = presets;
            form.watch_origin = Some(origin.to_owned());
            form.watch_source = Some(source);
            form.stage = step.map_or(Stage::Source, Stage::Connect);
            form.rules = rules.into_iter().collect();
            form.watch_setup = setup;
        });
    }
}
