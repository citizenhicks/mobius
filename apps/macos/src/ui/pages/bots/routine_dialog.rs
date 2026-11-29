//! The routine editor dialog (RoutineViews.swift `RoutineForm`).

use super::Pending;
use super::create::dialog_heading;
use super::routine_form::{
    DURATIONS, ENDS, Inputs, MODES, Mode, RoutineForm, UNITS, edited_bindings,
};
use super::schedule::WEEKDAYS;
use crate::ui::Workspace;
use crate::ui::navigation::workspace_name;
use crate::ui::primitives::{
    FontSet, Group, Leading, MenuChoice, Row, StackedField, dialog_actions, dialog_body, labelled,
    menu_select, segmented, text_field, textarea, width,
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Div, Entity, InteractiveElement as _,
    IntoElement as _, ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _,
    Styled as _, WeakEntity, Window, div, px,
};
use gpui_component::input::{InputState, NumberInput};
use gpui_component::select::Select;
use gpui_component::{Disableable, WindowExt as _};
use mobius_gateway::wire::{
    ClientMessage, HookSelector, Routine, RoutineAction, RoutineCommand, RoutineDefinition,
    RoutineDestination,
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

impl Workspace {
    pub(in crate::ui) fn routine_dialog(
        &self,
        bot_id: Arc<str>,
        routine: Option<Rc<Routine>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.routine_dialog_in(bot_id, routine, None, window, cx);
    }

    pub(in crate::ui) fn routine_dialog_in(
        &self,
        bot_id: Arc<str>,
        routine: Option<Rc<Routine>>,
        chat: Option<mobius::SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspaces = self.routine_workspaces();
        let chats = self.routine_chats(&bot_id);
        let inputs = Inputs::new(routine.as_deref(), window, cx);
        let min_interval = self.client.state.gateway.as_ref().map_or(0, |gateway| {
            gateway.agent_catalog.limits.min_routine_interval_seconds
        });
        let form =
            cx.new(|_| RoutineForm::new(routine.as_deref(), &workspaces, inputs, min_interval));
        self.observe_watch_draft(&form, &bot_id, window, cx);
        if let Some(session_id) = chat.filter(|id| chats.iter().any(|(chat, _)| chat == id)) {
            form.update(cx, |f, _| {
                f.answer_in = RoutineDestination::Chat { session_id }
            });
        }
        let editor = Entity::clone(&form);
        let (view, epoch) = (cx.entity().downgrade(), self.client.epoch);
        window.open_dialog(cx, move |dialog, window, cx| {
            let close = form.read(cx).should_close(window, cx);
            if close {
                let editor = form.downgrade();
                window.defer(cx, move |window, cx| {
                    // A delayed acknowledgement must not dismiss a newer dialog.
                    if let Some(editor) = editor.upgrade()
                        && editor.read(cx).should_close(window, cx)
                    {
                        window.close_dialog(cx);
                    }
                });
            }
            let f = form.read(cx);
            let inputs = &f.inputs;
            let on = f.selector(&bot_id, cx);
            let instructions = inputs.instructions.read(cx).value().trim().to_owned();
            let ready = view
                .upgrade()
                .is_some_and(|view| view.read(cx).gateway_dialog_ready(epoch));
            let valid = ready
                && !f.busy()
                && (!f.watch
                    || routine.is_some()
                    || f.watch_setup
                        .as_ref()
                        .is_some_and(super::watch_setup::WatchSetup::ready_to_save))
                && !instructions.is_empty()
                && (on.is_some()
                    || (!f.watch && f.mode == Mode::Bindings && f.saved_triggers.is_some()));
            let title = if routine.is_some() {
                "Edit automation"
            } else {
                "New automation"
            };
            let submit = RoutineSubmit {
                bot_id: Arc::clone(&bot_id),
                routine: routine.as_ref().map(Rc::clone),
                workspace: if f.answer_in == RoutineDestination::Run {
                    SharedString::clone(&f.workspace)
                } else {
                    SharedString::default()
                },
                answer_in: f.answer_in.clone(), // rules-allow: the submission and the open editor each own a destination
                instructions,
                on,
            };
            let view = WeakEntity::clone(&view);
            let editor = Entity::clone(&form);
            dialog
                .w(width::DIALOG_FORM)
                .child(
                    div()
                        .id("automation-editor-scroll")
                        .max_h(window.viewport_size().height * 0.60)
                        .overflow_y_scroll()
                        .child(
                            editor_body(&form, title, &view, &bot_id, routine.is_none(), epoch, cx)
                                .child(routine_rows(&form, &workspaces, &chats, cx)),
                        ),
                )
                .map(|dialog| {
                    dialog_actions(
                        dialog,
                        if routine.is_some() { "Save" } else { "Create" },
                        valid,
                        move |window, cx| {
                            editor.update(cx, |form, cx| form.focus_on_submit(window, cx));
                            let submit = submit.clone(); // rules-allow: the Save button may run more than once and each run sends its own copy of the form
                            if let Some(view) = view.upgrade() {
                                view.update(cx, |this, cx| {
                                    this.submit_gateway_dialog(epoch, cx, |this, cx| {
                                        this.save_routine(submit, &editor, cx);
                                        false
                                    });
                                });
                            }
                            window.refresh();
                            false
                        },
                    )
                })
        });
        let focus = window.focused(cx);
        editor.update(cx, |form, _| form.focus = focus);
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

    fn save_routine(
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
        };
        let message = match submit.routine {
            Some(routine) => ClientMessage::RoutineCommand {
                request_id: Arc::clone(&request_id),
                command: RoutineCommand {
                    routine_id: Arc::clone(&routine.id),
                    action: RoutineAction::Update { definition },
                },
            },
            None => ClientMessage::CreateRoutine {
                request_id: Arc::clone(&request_id),
                bot_id: submit.bot_id,
                watch_setup_id: draft
                    .watch_setup
                    .as_ref()
                    .filter(|s| draft.watch && s.name == draft.inputs.event.read(cx).value().trim())
                    .map(|s| Arc::clone(&s.id)),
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

#[derive(Clone)]
struct RoutineSubmit {
    bot_id: Arc<str>,
    routine: Option<Rc<Routine>>,
    workspace: SharedString,
    instructions: String,
    on: Option<HookSelector>,
    answer_in: RoutineDestination,
}

fn editor_body(
    form: &Entity<RoutineForm>,
    title: &'static str,
    view: &WeakEntity<Workspace>,
    bot: &Arc<str>,
    creating: bool,
    epoch: u64,
    cx: &App,
) -> Div {
    let p = *cx.global::<crate::ui::theme::Palette>();
    let f = form.read(cx);
    dialog_body()
        .child(dialog_heading(
            "hi.clock",
            title,
            f.inputs.summary(f, cx),
            &p,
        ))
        .child(
            segmented(
                "automation-kind",
                ["Schedule", "Watch"],
                Some(usize::from(f.watch)),
                edit(form, |f, index: &usize| f.watch = *index == 1),
            )
            .full_width()
            .disabled(f.busy()),
        )
        .when(f.watch, |body| {
            let field = Group::new().child(
                StackedField::new("Event name").control(
                    text_field(&f.inputs.event)
                        .aria_label("Event name")
                        .disabled(f.busy()),
                ),
            );
            body.when(creating, |body| {
                body.child(super::watch_setup::source_grid(form, bot, view, epoch, cx))
            })
            .child(field)
            .children(super::watch_setup::source_details(form, view, epoch, cx))
        })
        .child(labelled(
            "Prompt",
            textarea(&f.inputs.instructions)
                .aria_label("Automation prompt")
                .disabled(f.busy()),
            p.muted,
        ))
}

fn routine_rows(
    form: &Entity<RoutineForm>,
    workspaces: &[SharedString],
    chats: &[(mobius::SessionId, String)],
    cx: &App,
) -> Group {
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
    let mut group = Group::new().child(Row::new("automation-answer", "Action").control(
        menu_select("automation-destination", current, None, choices, cx).disabled(f.busy()),
    ));
    if f.answer_in == RoutineDestination::Run {
        let paths = std::iter::once(SharedString::default())
            .chain(workspaces.iter().map(SharedString::clone));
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
        group = group
            .child(
                Row::new("automation-project", "Workspace").control(
                    menu_select("automation-workspace", name(&f.workspace), None, items, cx)
                        .disabled(f.busy()),
                ),
            )
            .footer("Find the result in Run history.");
    }
    if f.watch {
        return group;
    }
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
    let mut group = group.child(Row::new("routine-repeat", "Repeat").control(menu(
        "routine-repeat-menu",
        form,
        modes,
        f.mode,
        |form, mode| form.mode = mode,
        cx,
    )));
    group = schedule_rows(group, form, f, cx);
    group = end_rows(group, form, f);
    group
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
fn end_rows(mut group: Group, form: &Entity<RoutineForm>, f: &RoutineForm) -> Group {
    let inputs = &f.inputs;
    if !matches!(f.mode, Mode::Once | Mode::Bindings) {
        group = group.child(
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
        group = match f.ends {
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
        };
    }
    group
}
