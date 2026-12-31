//! The automation dialog: a schedule's form, a watch's connect flow and its edit form
//! (RoutineViews.swift `RoutineForm`, BotsView.swift `WatchPickerSheet`).

use super::Pending;
use super::recipes::{automation_owner, watch_source};
use super::routine_form::{
    DURATIONS, ENDS, EventRule, Inputs, MODES, Mode, RoutineForm, Stage, UNITS, edited_bindings,
    rule_field,
};
use super::schedule::WEEKDAYS;
use super::watch_setup::{self, WatchSetup};
use crate::ui::Workspace;
use crate::ui::navigation::workspace_name;
use crate::ui::primitives::{
    FontSet, Group, Leading, MenuChoice, Row, StackedField, button, dialog_bar, dialog_body,
    heading, menu_select, segmented, space, text_field, textarea, toolbar_button, width,
};
use crate::ui::router::PageTab;
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Div, Entity, InteractiveElement as _,
    IntoElement as _, ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _,
    Styled as _, WeakEntity, Window, div, px,
};
use gpui_component::button::ButtonVariants as _;
use gpui_component::input::{InputState, NumberInput};
use gpui_component::select::Select;
use gpui_component::{Disableable, WindowExt as _};
use mobius_gateway::wire::{
    AutomationRecipeTrigger, ClientMessage, HookSelector, Routine, RoutineAction, RoutineCommand,
    RoutineCompletionPolicy, RoutineDefinition, RoutineDestination,
};
use std::rc::Rc;
use std::sync::Arc;

/// A handler that edits the form and redraws the dialog.
fn edit<E: 'static>(
    form: &Entity<RoutineForm>,
    update: impl Fn(&mut RoutineForm, &E) + 'static,
) -> impl Fn(&E, &mut Window, &mut App) + 'static {
    let form = Entity::clone(form);
    move |event, window, cx| {
        form.update(cx, |form, _| {
            if !form.busy() {
                update(form, event);
            }
        });
        window.refresh();
    }
}

fn menu<T: Copy + PartialEq + 'static>(
    id: &'static str,
    form: &Entity<RoutineForm>,
    options: impl IntoIterator<Item = (T, String)>,
    current: T,
    set: fn(&mut RoutineForm, T),
    cx: &App,
) -> AnyElement {
    let mut label = SharedString::default();
    let items = options
        .into_iter()
        .map(|(value, text)| {
            let text = SharedString::from(text);
            if value == current {
                label = SharedString::clone(&text);
            }
            MenuChoice::new(
                text,
                value == current,
                edit(form, move |form, _: &ClickEvent| set(form, value)),
            )
        })
        .collect();
    menu_select(id, label, None, items, cx)
        .disabled(form.read(cx).busy())
        .into_any_element()
}

fn share_policy(policy: &RoutineCompletionPolicy) -> RoutineCompletionPolicy {
    match policy {
        RoutineCompletionPolicy::NotifyPersistentChat { recipe } => {
            RoutineCompletionPolicy::NotifyPersistentChat {
                recipe: recipe.as_ref().map(Arc::clone),
            }
        }
    }
}

/// What an open automation dialog draws from.
pub(super) struct Editor {
    pub(super) form: Entity<RoutineForm>,
    pub(super) bot_id: Arc<str>,
    pub(super) routine: Option<Rc<Routine>>,
    pub(super) view: WeakEntity<Workspace>,
    epoch: u64,
    workspaces: Vec<SharedString>,
    chats: Vec<(mobius::SessionId, String)>,
}

impl Editor {
    /// The events this watch's source lists; none for a webhook or script of the user's own.
    pub(super) fn events<'a>(&self, cx: &'a App) -> &'a [String] {
        let f = self.form.read(cx);
        let source = if self.routine.is_some() {
            let recipes = self
                .view
                .upgrade()
                .and_then(|view| view.read(cx).client.state.gateway.as_ref())
                .map_or(&[][..], |gateway| gateway.automation_recipes.as_slice());
            let name = f.inputs.event.read(cx).value();
            watch_source(name.trim(), &f.watch_presets, recipes)
        } else {
            f.source()
        };
        source.map_or(&[][..], |source| source.suggested_events.as_slice())
    }

    /// A click that runs on the workspace while this dialog's gateway is still connected.
    pub(super) fn act(
        &self,
        run: impl Fn(&mut Workspace, &Entity<RoutineForm>, &mut Window, &mut Context<Workspace>)
        + 'static,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let (view, form, epoch) = (
            WeakEntity::clone(&self.view),
            self.form.downgrade(),
            self.epoch,
        );
        move |_, window, cx| {
            if let (Some(view), Some(form)) = (view.upgrade(), form.upgrade()) {
                view.update(cx, |this, cx| {
                    this.submit_gateway_dialog(epoch, cx, |this, cx| {
                        run(this, &form, window, cx);
                        false
                    });
                });
            }
            window.refresh();
        }
    }
}

impl Workspace {
    /// A new schedule, or the automation `routine` for editing.
    pub(in crate::ui) fn routine_dialog(
        &mut self,
        bot_id: Arc<str>,
        routine: Option<Rc<Routine>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.routine_dialog_in(bot_id, routine, None, window, cx);
    }

    pub(in crate::ui) fn routine_dialog_in(
        &mut self,
        bot_id: Arc<str>,
        routine: Option<Rc<Routine>>,
        chat: Option<mobius::SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspaces = self.routine_workspaces();
        let inputs = Inputs::new(routine.as_deref(), window, cx);
        let form = cx.new(|_| {
            RoutineForm::new(routine.as_deref(), &workspaces, inputs, self.min_interval())
        });
        let chats = self.routine_chats(&bot_id);
        if let Some(session_id) = chat.filter(|id| chats.iter().any(|(chat, _)| chat == id)) {
            form.update(cx, |f, _| {
                f.answer_in = RoutineDestination::Chat { session_id }
            });
        }
        // A saved watch's cards open from the filter its receiver holds.
        if let Some(routine) = routine.as_ref().filter(|_| form.read(cx).watch) {
            self.bots.watch_form = Some(form.downgrade());
            self.load_watch_history(&routine.id, cx);
        }
        self.open_automation(bot_id, routine, form, window, cx);
    }

    /// The sources a new watch can listen to; one opens its page, and Connect its setup.
    pub(in crate::ui) fn watch_dialog(
        &self,
        bot_id: Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let inputs = Inputs::new(None, window, cx);
        let form = cx.new(|_| {
            let mut form = RoutineForm::new(None, &[], inputs, self.min_interval());
            form.watch = true;
            form.stage = Stage::Sources;
            form.from_sources = true;
            form
        });
        self.open_automation(bot_id, None, form, window, cx);
    }

    /// A recipe is the schedule form or the connect flow, filled in ahead; one that is
    /// already on opens as the automation it is.
    pub(in crate::ui) fn recipe_dialog(
        &mut self,
        bot_id: Arc<str>,
        recipe_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(gateway) = self.client.state.gateway.as_ref() else {
            return;
        };
        let Some(recipe) = gateway
            .automation_recipes
            .iter()
            .find(|candidate| candidate.id.as_ref() == recipe_id)
        else {
            return;
        };
        if let Some(routine) = automation_owner(recipe, &self.client.state.routines, &bot_id) {
            let routine = Rc::new(routine.clone()); // rules-allow: the editor owns the routine it opens on
            self.routine_dialog(bot_id, Some(routine), window, cx);
            return;
        }
        // A recipe this gateway cannot run says why rather than opening a form that cannot save.
        if !recipe.available {
            let reason = recipe
                .unavailable_reason
                .as_deref()
                .unwrap_or("This gateway can't run this automation yet.")
                .to_owned();
            if matches!(recipe.trigger, AutomationRecipeTrigger::Watch { .. })
                && reason.contains("Connectors")
            {
                Self::open_unavailable_recipe_dialog(Arc::clone(&recipe.label), reason, window, cx);
            } else {
                self.report(reason);
            }
            return;
        }
        let recipe = Rc::new(recipe.clone()); // rules-allow: the form is built from the recipe after the catalog borrow ends
        let presets = Arc::clone(&gateway.watch_presets);
        let inputs = Inputs::for_recipe(&recipe, None, window, cx);
        let form = cx
            .new(|_| RoutineForm::for_recipe(&recipe, None, &presets, inputs, self.min_interval()));
        // The recipe's event heads its card when the source lists it.
        if let AutomationRecipeTrigger::Watch {
            preset_id,
            event_name,
        } = &recipe.trigger
            && let Some(source) = presets.iter().find(|p| p.id.as_str() == &**preset_id)
            && !source.suggested_events.is_empty()
        {
            let listed = source
                .suggested_events
                .iter()
                .any(|e| e.as_str() == &**event_name);
            let event = listed.then(|| event_name.to_string());
            let instruction = rule_field(&recipe.default_instruction, window, cx);
            form.update(cx, |form, _| {
                form.rules = vec![EventRule { event, instruction }];
            });
        }
        self.open_automation(Arc::clone(&bot_id), None, Entity::clone(&form), window, cx);
        if form.read(cx).watch {
            if form.read(cx).uses_connected_connector() {
                form.update(cx, |form, _| form.stage = Stage::Connect(2));
            } else {
                self.prepare_watch(&form, &bot_id, window, cx);
            }
        }
    }

    pub(super) fn min_interval(&self) -> u64 {
        self.client.state.gateway.as_ref().map_or(0, |gateway| {
            gateway.agent_catalog.limits.min_routine_interval_seconds
        })
    }

    fn open_unavailable_recipe_dialog(
        label: Arc<str>,
        reason: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = SharedString::from(label);
        let body = SharedString::from(reason);
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view = WeakEntity::clone(&view);
            let open = Rc::new(move |window: &mut Window, cx: &mut App| {
                view.update(cx, |this, cx| {
                    this.open_page(PageTab::Extensions, window, cx);
                })
                .is_ok()
            });
            let on_ok = Rc::clone(&open);
            alert
                .title(heading(SharedString::clone(&title)))
                .description(SharedString::clone(&body))
                .width(width::DIALOG)
                .footer(
                    div()
                        .w_full()
                        .flex()
                        .justify_end()
                        .gap(space::S)
                        .child(
                            button("recipe-cancel", "Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            button("recipe-open-connectors", "Open Connectors")
                                .primary()
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    open(window, cx);
                                }),
                        ),
                )
                .on_ok(move |_, window, cx| on_ok(window, cx))
        });
    }

    pub(super) fn open_automation(
        &self,
        bot_id: Arc<str>,
        routine: Option<Rc<Routine>>,
        form: Entity<RoutineForm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.observe_watch_draft(&form, &bot_id, window, cx);
        let focus_form = Entity::clone(&form);
        let editor = Editor {
            workspaces: self.routine_workspaces(),
            chats: self.routine_chats(&bot_id),
            form,
            bot_id,
            routine,
            view: cx.entity().downgrade(),
            epoch: self.client.epoch,
        };
        window.open_dialog(cx, move |dialog, window, cx| {
            if editor.form.read(cx).should_close(window, cx) {
                let form = editor.form.downgrade();
                window.defer(cx, move |window, cx| {
                    // A delayed acknowledgement must not dismiss a newer dialog.
                    if let Some(form) = form.upgrade()
                        && form.read(cx).should_close(window, cx)
                    {
                        window.close_dialog(cx);
                    }
                });
            }
            dialog
                .w(width::DIALOG_FORM)
                .close_button(false)
                .child(bar(&editor, cx))
                .child(
                    div()
                        .id("automation-editor-scroll")
                        .max_h(window.viewport_size().height * 0.60)
                        .overflow_y_scroll()
                        .child(body(&editor, window, cx)),
                )
        });
        let focus = window.focused(cx);
        focus_form.update(cx, |form, _| form.focus = focus);
    }

    fn routine_chats(&self, bot_id: &str) -> Vec<(mobius::SessionId, String)> {
        let bot = self.client.state.bot(bot_id);
        self.client
            .state
            .sessions
            .iter()
            .filter(|session| {
                session.session_context.owner_id.as_ref() == bot_id
                    && bot.is_none_or(|bot| session.session_id != bot.conversation_session_id)
            })
            .map(|session| {
                (
                    session.session_id.share(),
                    crate::ui::navigation::session_title(session),
                )
            })
            .collect()
    }

    pub(super) fn save_routine(
        &mut self,
        submit: RoutineSubmit,
        form: &Entity<RoutineForm>,
        cx: &mut Context<Self>,
    ) {
        let draft = form.read(cx);
        if draft.busy() {
            return;
        }
        let request_id = crate::gateway::request_id();
        let bindings = edited_bindings(submit.routine.as_deref(), submit.on);
        let definition = RoutineDefinition {
            answer_in: submit.answer_in,
            workspace: String::from(submit.workspace).into(),
            instructions: submit.instructions,
            bindings,
            completion_policy: submit.completion_policy,
        };
        // Only a change made on the cards moves a saved watch's filter.
        let filter = draft
            .loaded_events
            .as_ref()
            .filter(|loaded| !draft.rules.iter().map(|rule| &rule.event).eq(loaded.iter()))
            .map(|_| draft.selected_events());
        let setup = if draft.uses_connected_connector() {
            None
        } else {
            draft
                .watch_setup
                .as_ref()
                .filter(|s| draft.watch && s.name == draft.inputs.event.read(cx).value().trim())
                .map(|s| Arc::clone(&s.id))
        };
        let message = match submit.routine {
            Some(routine) => {
                if let Some(events) = filter {
                    self.send(
                        ClientMessage::SetWatchEvents {
                            request_id: crate::gateway::request_id(),
                            routine_id: Arc::clone(&routine.id),
                            events,
                        },
                        cx,
                    );
                }
                ClientMessage::RoutineCommand {
                    request_id: Arc::clone(&request_id),
                    command: RoutineCommand {
                        routine_id: Arc::clone(&routine.id),
                        action: RoutineAction::Update { definition },
                    },
                }
            }
            None => ClientMessage::CreateRoutine {
                request_id: Arc::clone(&request_id),
                bot_id: submit.bot_id,
                watch_setup_id: setup,
                definition,
            },
        };
        self.track_bots_request(
            request_id,
            Pending::SaveRoutine(form.downgrade()),
            message,
            cx,
        );
    }
}

fn submit_state(editor: &Editor, cx: &App) -> (bool, RoutineSubmit) {
    let Editor {
        form,
        bot_id,
        routine,
        view,
        epoch,
        ..
    } = editor;
    let f = form.read(cx);
    let on = f.selector(bot_id, cx);
    let instructions = f.instructions(cx);
    let ready = view
        .upgrade()
        .is_some_and(|view| view.read(cx).gateway_dialog_ready(*epoch));
    let valid = ready
        && !f.busy()
        && (!f.watch
            || routine.is_some()
            || f.uses_connected_connector()
            || f.watch_setup
                .as_ref()
                .is_some_and(WatchSetup::ready_to_save))
        && !instructions.is_empty()
        && (on.is_some() || (!f.watch && f.mode == Mode::Bindings && f.saved_triggers.is_some()));
    let completion_policy = (f.answer_in == RoutineDestination::Run)
        .then(|| f.completion_policy.as_ref().map(share_policy))
        .flatten();
    let submit = RoutineSubmit {
        bot_id: Arc::clone(bot_id),
        routine: routine.as_ref().map(Rc::clone),
        workspace: if f.answer_in == RoutineDestination::Run {
            SharedString::clone(&f.workspace)
        } else {
            SharedString::default()
        },
        answer_in: f.answer_in.clone(), // rules-allow: the submission and the open editor each own a destination
        completion_policy,
        instructions,
        on,
    };
    (valid, submit)
}

#[derive(Clone)]
pub(super) struct RoutineSubmit {
    pub(super) bot_id: Arc<str>,
    pub(super) routine: Option<Rc<Routine>>,
    pub(super) workspace: SharedString,
    pub(super) instructions: String,
    pub(super) on: Option<HookSelector>,
    pub(super) answer_in: RoutineDestination,
    pub(super) completion_policy: Option<RoutineCompletionPolicy>,
}

/// Everything the dialog does stands on its bar: close or back, then its actions; for an
/// automation that exists, deleting it, running it now and opening its chat.
fn bar(editor: &Editor, cx: &App) -> Div {
    let f = editor.form.read(cx);
    let close = || {
        toolbar_button("automation-close", "Close", "hi.x", cx)
            .on_click(|_, window, cx| window.close_dialog(cx))
            .into_any_element()
    };
    let back = |to: Option<Stage>| {
        toolbar_button("automation-back", "Back", "hi.arrowLeft", cx)
            .disabled(f.busy())
            .on_click(editor.act(move |this, form, _, cx| match to {
                Some(stage) => form.update(cx, |form, _| form.stage = stage),
                None => this.leave_connect(form, cx),
            }))
            .into_any_element()
    };
    let paired = f.uses_connected_connector()
        || f.watch_setup
            .as_ref()
            .is_some_and(WatchSetup::ready_to_save);
    let (leading, title, actions) = match f.stage {
        Stage::Sources => (close(), "New watch", Vec::new()),
        Stage::Source => {
            let bot = Arc::clone(&editor.bot_id);
            let connect = button("watch-connect", "Connect")
                .primary()
                .disabled(!watch_setup::reachable(f))
                .on_click(editor.act(move |this, form, window, cx| {
                    this.connect_source(form, &bot, window, cx);
                }));
            let leading = back(Some(Stage::Sources));
            (leading, "Watch", vec![connect.into_any_element()])
        }
        Stage::Connect(step @ (0 | 1)) => {
            let next = toolbar_button("automation-next", "Next", "hi.caretRight", cx)
                .disabled(!paired)
                .on_click(editor.act(move |_, form, _, cx| {
                    form.update(cx, |form, _| form.stage = Stage::Connect(step + 1));
                }));
            let leading = match step {
                0 if f.from_sources => back(None),
                0 => close(),
                _ => back(Some(Stage::Connect(step - 1))),
            };
            (leading, "New watch", vec![next.into_any_element()])
        }
        Stage::Connect(_) => {
            let leading = if f.uses_connected_connector() {
                if f.from_sources { back(None) } else { close() }
            } else {
                back(Some(Stage::Connect(1)))
            };
            (leading, "New watch", vec![save_action(editor, cx)])
        }
        Stage::Edit => {
            let title = match (editor.routine.is_some(), f.watch) {
                (_, true) => "Edit watch",
                (true, false) => "Edit schedule",
                (false, false) => "New schedule",
            };
            let mut actions = match (&editor.routine, f.watch) {
                (Some(routine), true) => super::watch::connection_status(editor, routine, cx),
                _ => Vec::new(),
            };
            actions.extend(manage_actions(editor, cx));
            actions.push(save_action(editor, cx));
            (close(), title, actions)
        }
    };
    dialog_bar(leading, title, actions)
}

/// The tick that creates or saves.
fn save_action(editor: &Editor, cx: &App) -> AnyElement {
    let (valid, submit) = submit_state(editor, cx);
    let label = if editor.routine.is_some() {
        "Save"
    } else {
        "Create"
    };
    toolbar_button("automation-save", label, "hi.check", cx)
        .disabled(!valid)
        .on_click(editor.act(move |this, form, window, cx| {
            form.update(cx, |form, cx| form.focus_on_submit(window, cx));
            let submit = submit.clone(); // rules-allow: the tick may run more than once and each run sends its own copy of the form
            this.save_routine(submit, form, cx);
        }))
        .into_any_element()
}

/// What an automation that exists can be told from its form, on its live state.
fn manage_actions(editor: &Editor, cx: &App) -> Vec<AnyElement> {
    let Some((routine, view)) = editor.routine.as_ref().zip(editor.view.upgrade()) else {
        return Vec::new();
    };
    let this = view.read(cx);
    let Some(live) = this
        .client
        .state
        .routines
        .iter()
        .find(|r| r.id == routine.id)
    else {
        return Vec::new();
    };
    let busy = editor.form.read(cx).busy();
    let (delete, run) = (Arc::clone(&live.id), Arc::clone(&live.id));
    let mut actions = vec![
        toolbar_button("automation-delete", "Delete", "hi.trash", cx)
            .disabled(busy)
            .on_click(editor.act(move |this, _, window, cx| {
                window.close_dialog(cx);
                this.delete_routine(&delete, window, cx);
            }))
            .into_any_element(),
        toolbar_button("automation-run", "Run now", "hi.playFill", cx)
            .disabled(busy || !live.enabled || !this.routine_runnable(live))
            .on_click(editor.act(move |this, _, window, cx| {
                this.run_routine(&run, cx);
                window.close_dialog(cx);
            }))
            .into_any_element(),
    ];
    if let Some(chat) = this.routine_chat(live) {
        actions.push(
            toolbar_button("automation-chat", "Open chat", "hi.chatCircle", cx)
                .on_click(editor.act(move |this, _, window, cx| {
                    window.close_dialog(cx);
                    this.open_page(PageTab::Chat(chat.share()), window, cx);
                }))
                .into_any_element(),
        );
    }
    actions
}

fn body(editor: &Editor, window: &mut Window, cx: &mut App) -> Div {
    let body = dialog_body().pt(space::L);
    let (stage, single_step, reports, watch) = {
        let f = editor.form.read(cx);
        (f.stage, f.uses_connected_connector(), f.reports(), f.watch)
    };
    match stage {
        Stage::Sources => body.child(watch_setup::sources(editor, cx)),
        Stage::Source => body.children(watch_setup::source_page(editor, cx)),
        Stage::Connect(step) => {
            let flow = watch_setup::connect_flow(editor, step, window, cx);
            let show_action = (step == 2 || single_step) && !reports;
            body.children(flow)
                .children(show_action.then(|| action_card(editor, cx)))
        }
        Stage::Edit if watch => body
            .children(
                editor
                    .routine
                    .as_deref()
                    .map(|routine| super::watch::connection_card(editor, routine, cx)),
            )
            .children(watch_setup::instruction_cards(editor, cx))
            .children((!reports).then(|| action_card(editor, cx))),
        Stage::Edit => {
            let f = editor.form.read(cx);
            body.child(instructions_card(f))
                .child(repeat_card(&editor.form, f, cx))
                .children(end_card(&editor.form, f))
                .children((!reports).then(|| action_card(editor, cx)))
        }
    }
}

/// The one large field a schedule, or a watch without listed events, is told in.
pub(super) fn instructions_card(f: &RoutineForm) -> Group {
    Group::new().child(
        div().px(space::S).py(space::XS).child(
            textarea(&f.inputs.instructions)
                .aria_label("Instructions")
                .appearance(false)
                .disabled(f.busy()),
        ),
    )
}

/// The name a webhook or script of the user's own sends its events under.
pub(super) fn name_row(f: &RoutineForm) -> Row {
    Row::new("automation-event", "Name").control(
        div().w(width::FIELD).child(
            text_field(&f.inputs.event)
                .aria_label("Event name")
                .disabled(f.busy()),
        ),
    )
}

/// Where the answer goes, and for a separate run, the workspace it runs in.
fn action_card(editor: &Editor, cx: &App) -> Group {
    let Editor {
        form,
        workspaces,
        chats,
        ..
    } = editor;
    let f = form.read(cx);
    let mut destinations = vec![(RoutineDestination::Bot, "Reply in main bot chat".to_owned())];
    destinations.extend(chats.iter().map(|(id, name)| {
        (
            RoutineDestination::Chat {
                session_id: id.share(),
            },
            format!("Reply in {name}"),
        )
    }));
    destinations.push((RoutineDestination::Run, "Start a separate run".to_owned()));
    let mut current = SharedString::from("Reply in saved chat");
    let choices = destinations
        .into_iter()
        .map(|(dest, label)| {
            let selected = dest == f.answer_in;
            let label = SharedString::from(label);
            if selected {
                current = SharedString::clone(&label);
            }
            MenuChoice::new(
                label,
                selected,
                edit(form, move |f, _: &ClickEvent| {
                    f.answer_in = dest.clone(); // rules-allow: the menu can be reused after the draft takes its destination
                }),
            )
        })
        .collect();
    let group = Group::new().child(Row::new("automation-answer", "Action").control(
        menu_select("automation-destination", current, None, choices, cx).disabled(f.busy()),
    ));
    if f.answer_in != RoutineDestination::Run {
        return group;
    }
    let paths =
        std::iter::once(SharedString::default()).chain(workspaces.iter().map(SharedString::clone));
    let name = |path: &SharedString| {
        if path.is_empty() {
            "No project".to_owned()
        } else {
            workspace_name(path).to_owned()
        }
    };
    let items = paths
        .map(|path| {
            MenuChoice::new(
                name(&path),
                path == f.workspace,
                edit(form, move |f, _: &ClickEvent| {
                    f.workspace = SharedString::clone(&path);
                }),
            )
        })
        .collect();
    group
        .child(
            Row::new("automation-project", "Workspace").control(
                menu_select("automation-workspace", name(&f.workspace), None, items, cx)
                    .disabled(f.busy()),
            ),
        )
        .footer("Find the result in Run history.")
}

/// How often a schedule runs: its repeat kind, then that kind's own controls.
fn repeat_card(form: &Entity<RoutineForm>, f: &RoutineForm, cx: &App) -> Group {
    let modes = MODES
        .into_iter()
        .filter(|(mode, _)| *mode != Mode::Bindings || f.saved_triggers.is_some())
        .map(|(mode, label)| {
            let label = if mode == Mode::Bindings && f.saved_triggers == Some(0) {
                "Manual"
            } else {
                label
            };
            (mode, label.to_owned())
        });
    let group = Group::new().child(Row::new("routine-repeat", "Repeat").control(menu(
        "routine-repeat-menu",
        form,
        modes,
        f.mode,
        |form, mode| form.mode = mode,
        cx,
    )));
    schedule_rows(group, form, f, cx)
}

/// Trailing widths sized to their content: a time or a count, and a date with its time.
const SHORT_FIELD: Pixels = px(120.);
const DATE_FIELD: Pixels = px(180.);

fn sized_field(
    input: &Entity<InputState>,
    width: Pixels,
    label: &'static str,
    form: &RoutineForm,
) -> Div {
    div()
        .w(width)
        .child(text_field(input).aria_label(label).disabled(form.busy()))
}

/// The controls of the chosen repeat mode, then the time zone of clock schedules.
fn schedule_rows(mut group: Group, form: &Entity<RoutineForm>, f: &RoutineForm, cx: &App) -> Group {
    let inputs = &f.inputs;
    group = match f.mode {
        Mode::Bindings => group,
        Mode::Once => group.child(Row::new("routine-at", "Run at").control(sized_field(&inputs.at, DATE_FIELD, "Run at", f))),
        Mode::Every => group.child(
            Row::new("routine-every", "Every")
                .control(NumberInput::new(&inputs.every).w(SHORT_FIELD).disabled(f.busy()))
                .control(segmented("routine-unit", UNITS.map(|(label, _)| label), Some(f.unit), edit(form, |form, unit: &usize| form.unit = *unit)).disabled(f.busy())),
        ),
        Mode::Weekdays | Mode::Daily => group.child(Row::new("routine-time", "Time").control(sized_field(&inputs.time, SHORT_FIELD, "Time", f))),
        Mode::Weekly => {
            let days = (0u32..).zip(WEEKDAYS).map(|(day, name)| (day, name.to_owned()));
            group
                .child(Row::new("routine-day", "Day").control(menu("routine-day-menu", form, days, f.weekday, |form, day| form.weekday = day, cx)))
                .child(Row::new("routine-time", "Time").control(sized_field(&inputs.time, SHORT_FIELD, "Time", f)))
        }
        Mode::Advanced => group.child(
            StackedField::new("Cron expression")
                .control(text_field(&inputs.cron).disabled(f.busy()).aria_label("Cron expression").font_family(FontSet::current().mono()))
                .help("Five fields: minute, hour, day of month, month and weekday, in the time zone below."),
        ),
    };
    if matches!(
        f.mode,
        Mode::Weekdays | Mode::Daily | Mode::Weekly | Mode::Advanced
    ) {
        group = group.child(
            Row::new("routine-zone", "Time zone").control(
                div().w(width::FIELD).child(
                    Select::new(&inputs.zone)
                        .disabled(f.busy())
                        .accessibility_label("Time zone")
                        .search_placeholder("Search time zones"),
                ),
            ),
        );
    }
    group
}

/// When a repeating routine ends.
fn end_card(form: &Entity<RoutineForm>, f: &RoutineForm) -> Option<Group> {
    let inputs = &f.inputs;
    if matches!(f.mode, Mode::Once | Mode::Bindings) {
        return None;
    }
    let group = Group::new().child(
        Row::new("routine-ends", "Ends").control(
            segmented(
                "routine-ends-choice",
                ENDS,
                Some(f.ends),
                edit(form, |form, ends: &usize| form.ends = *ends),
            )
            .disabled(f.busy()),
        ),
    );
    Some(match f.ends {
        1 => group.child(
            Row::new("routine-duration", "After")
                .leading(Leading::Gutter)
                .control(
                    NumberInput::new(&inputs.duration)
                        .w(SHORT_FIELD)
                        .disabled(f.busy()),
                )
                .control(
                    segmented(
                        "routine-duration-unit",
                        DURATIONS.map(|(label, _)| label),
                        Some(f.duration_unit),
                        edit(form, |form, unit: &usize| form.duration_unit = *unit),
                    )
                    .disabled(f.busy()),
                ),
        ),
        2 => group.child(
            Row::new("routine-end-at", "End at")
                .leading(Leading::Gutter)
                .control(sized_field(&inputs.end_at, DATE_FIELD, "End at", f)),
        ),
        _ => group,
    })
}
