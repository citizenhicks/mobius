//! The routine editor's state: its choices, its inputs and the schedule they describe.

use super::schedule::{
    CronDay, SimpleCron, format_local, local_zone, now, parse_clock, parse_local, schedule_summary,
    scheduled_start, watched_start,
};
use crate::ui::Workspace;
use crate::ui::primitives::live_field;
use gpui::{App, AppContext as _, Context, Entity, FocusHandle, Result, SharedString, Window};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use gpui_component::searchable_list::SearchableVec;
use gpui_component::select::SelectState;
use mobius_gateway::wire::{
    HookKind, HookSelector, HookSource, Routine, RoutineAction, RoutineBinding, RoutineDestination,
    RoutineSchedule, RoutineScheduleKind,
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Once,
    Every,
    Daily,
    Weekdays,
    Weekly,
    Advanced,
    Bindings,
}

pub(super) const MODES: [(Mode, &str); 7] = [
    (Mode::Once, "Once"),
    (Mode::Every, "Every"),
    (Mode::Daily, "Daily"),
    (Mode::Weekdays, "Weekdays"),
    (Mode::Weekly, "Weekly"),
    (Mode::Advanced, "Advanced cron"),
    (Mode::Bindings, "Existing triggers"),
];
pub(super) const UNITS: [(&str, u64); 3] = [("Seconds", 1), ("Minutes", 60), ("Hours", 3_600)];
pub(super) const DURATIONS: [(&str, i64); 3] =
    [("Minutes", 60), ("Hours", 3_600), ("Days", 86_400)];
pub(super) const ENDS: [&str; 3] = ["Never", "After duration", "At date"];

/// The dialog's choices; its text lives in `Inputs`.
pub(in crate::ui) struct RoutineForm {
    pub(super) inputs: Inputs,
    pub(super) focus: Option<FocusHandle>,
    pub(super) save: SaveState,
    pub(super) workspace: SharedString,
    pub(super) answer_in: RoutineDestination,
    pub(super) watch: bool,
    pub(super) watch_setup: Option<super::watch_setup::WatchSetup>,
    pub(super) preparing_watch: bool,
    pub(super) watch_source: Option<usize>,
    pub(super) watch_origin: Option<String>,
    pub(super) watch_presets: std::sync::Arc<[mobius_gateway::wire::ReceiverPreset]>,
    pub(super) prepare_task: Option<gpui::Task<()>>,
    pub(super) mode: Mode,
    pub(super) unit: usize,
    pub(super) weekday: u32,
    pub(super) ends: usize,
    pub(super) duration_unit: usize,
    /// Bindings retained when this existing routine has no timer the editor changes.
    pub(super) saved_triggers: Option<usize>,
    pub(super) min_interval_seconds: u64,
}

pub(super) enum SaveState {
    Editing,
    Pending,
    Saved,
}

pub(super) struct Inputs {
    pub(super) instructions: Entity<TextareaState>,
    pub(super) event: Entity<InputState>,
    pub(super) at: Entity<InputState>,
    pub(super) every: Entity<InputState>,
    pub(super) time: Entity<InputState>,
    pub(super) cron: Entity<InputState>,
    pub(super) duration: Entity<InputState>,
    pub(super) end_at: Entity<InputState>,
    pub(super) zone: Entity<SelectState<SearchableVec<String>>>,
}

fn interval_seconds(text: &str, unit: u64) -> Option<u64> {
    text.parse::<u64>().ok()?.checked_mul(unit)
}

fn duration_end(text: &str, unit: i64, now: i64) -> Option<i64> {
    now.checked_add(text.parse::<i64>().ok()?.checked_mul(unit)?)
}

fn text(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().trim().to_owned()
}

impl RoutineForm {
    /// Disabling the submitted fields can clear focus. Keep it on the owning
    /// dialog so only that dialog may dismiss itself when the gateway replies.
    pub(super) fn focus_on_submit(&self, window: &mut Window, cx: &mut App) {
        if let Some(focus) = &self.focus {
            focus.focus(window, cx);
        }
    }

    pub(super) fn should_close(&self, window: &Window, cx: &App) -> bool {
        matches!(self.save, SaveState::Saved)
            && self
                .focus
                .as_ref()
                .is_some_and(|focus| focus.is_focused(window) || focus.contains_focused(window, cx))
    }

    pub(super) fn busy(&self) -> bool {
        matches!(self.save, SaveState::Pending | SaveState::Saved)
    }

    /// The routine's own choices, or a daily schedule in the first workspace.
    pub(super) fn new(
        routine: Option<&Routine>,
        workspaces: &[SharedString],
        inputs: Inputs,
        min_interval_seconds: u64,
    ) -> Self {
        let timer = routine.and_then(|routine| scheduled_start(&routine.bindings));
        let schedule = timer.map(|(_, schedule, _)| schedule);
        let parsed = schedule
            .and_then(|schedule| schedule.expression.as_deref())
            .and_then(SimpleCron::parse);
        let mode = match schedule.map(|schedule| schedule.kind) {
            Some(RoutineScheduleKind::Once) => Mode::Once,
            Some(RoutineScheduleKind::Interval) => Mode::Every,
            Some(RoutineScheduleKind::Cron) => match parsed {
                Some(SimpleCron {
                    day: CronDay::Every,
                    ..
                }) => Mode::Daily,
                Some(SimpleCron {
                    day: CronDay::Weekdays,
                    ..
                }) => Mode::Weekdays,
                Some(_) => Mode::Weekly,
                None => Mode::Advanced,
            },
            None if routine.is_some_and(|r| watched_start(r).is_none()) => Mode::Bindings,
            None => Mode::Daily,
        };
        Self {
            inputs,
            answer_in: routine.map_or(RoutineDestination::Bot, |r| r.answer_in.clone()), // rules-allow: the editor owns its editable destination
            watch: timer.is_none() && routine.and_then(watched_start).is_some(),
            focus: None,
            watch_setup: None,
            preparing_watch: false,
            watch_source: None,
            watch_origin: None,
            watch_presets: Default::default(),
            prepare_task: None,
            save: SaveState::Editing,
            workspace: routine
                .map(|routine| routine.workspace.to_string_lossy().into_owned().into())
                .or_else(|| workspaces.first().map(SharedString::from))
                .unwrap_or_default(),
            mode,
            unit: interval_unit(interval(routine)),
            min_interval_seconds,
            weekday: match parsed.map(|cron| cron.day) {
                Some(CronDay::Day(day)) => day,
                _ => 1,
            },
            ends: if timer.and_then(|(_, _, ends_at)| ends_at).is_some() {
                2
            } else {
                0
            },
            duration_unit: 1,
            saved_triggers: routine
                .filter(|_| timer.is_none())
                .map(|routine| routine.bindings.len()),
        }
    }
}

fn interval(routine: Option<&Routine>) -> u64 {
    routine
        .and_then(|routine| scheduled_start(&routine.bindings))
        .and_then(|(_, schedule, _)| schedule.every_seconds)
        .unwrap_or(600)
}

/// The largest unit that divides `seconds`.
fn interval_unit(seconds: u64) -> usize {
    UNITS
        .iter()
        .rposition(|(_, size)| seconds.is_multiple_of(*size))
        .unwrap_or(0)
}

impl Inputs {
    /// The routine's own text, or 9:00 and this Mac's time zone.
    pub(super) fn new(
        routine: Option<&Routine>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        let timer = routine.and_then(|routine| scheduled_start(&routine.bindings));
        let schedule = timer.map(|(_, schedule, _)| schedule);
        let parsed = schedule
            .and_then(|schedule| schedule.expression.as_deref())
            .and_then(SimpleCron::parse);
        let clock = parsed.map_or_else(
            || "09:00".to_owned(),
            |cron| format!("{:02}:{:02}", cron.hour, cron.minute),
        );
        let local;
        let zone = if let Some(zone) = schedule.and_then(|schedule| schedule.time_zone.as_ref()) {
            zone
        } else {
            local = local_zone();
            &local
        };
        let seconds = interval(routine);
        let instructions = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Describe what this Bot should do")
                .auto_grow(3, 6)
        });
        let text = routine.map_or("", |routine| routine.instructions.as_str());
        instructions.update(cx, |input, cx| input.set_value(text, window, cx));
        cx.subscribe(&instructions, |_, _, _: &InputEvent, cx| cx.notify())
            .detach();
        let zones: Vec<String> = chrono_tz::TZ_VARIANTS
            .iter()
            .map(|zone| zone.name().to_owned())
            .collect();
        let zone = cx.new(|cx| {
            let mut state =
                SelectState::new(SearchableVec::new(zones), None, window, cx).searchable(true);
            state.set_selected_value(zone, window, cx);
            state
        });
        let at = schedule
            .and_then(|schedule| schedule.at)
            .unwrap_or_else(|| now() + 3_600);
        let end = timer
            .and_then(|(_, _, ends_at)| ends_at)
            .unwrap_or_else(|| now() + 86_400);
        let expression = schedule
            .and_then(|schedule| schedule.expression.as_deref())
            .unwrap_or_default();
        Self {
            instructions,
            event: live_field(
                routine.and_then(watched_start).map_or("", |(_, name)| name),
                "Name sent by your script or service",
                window,
                cx,
            ),
            at: live_field(&format_local(at), "YYYY-MM-DD HH:MM", window, cx),
            every: live_field(
                &UNITS
                    .get(interval_unit(seconds))
                    .map_or(seconds, |(_, size)| seconds / size)
                    .to_string(),
                "Repeat interval",
                window,
                cx,
            ),
            time: live_field(&clock, "HH:MM", window, cx),
            cron: live_field(expression, "0 9 * * 1-5", window, cx),
            duration: live_field("1", "Duration", window, cx),
            end_at: live_field(&format_local(end), "YYYY-MM-DD HH:MM", window, cx),
            zone,
        }
    }
    pub(super) fn schedule(&self, form: &RoutineForm, cx: &App) -> Option<RoutineSchedule> {
        let zone = self.zone.read(cx).selected_value();
        let cron = |expression: String| {
            RoutineSchedule::cron(expression, zone.map_or_else(local_zone, String::clone)) // rules-allow: the wire schedule owns its time zone while the picker retains its selection
        };
        match form.mode {
            Mode::Bindings => None,
            Mode::Once => parse_local(&text(&self.at, cx)).map(RoutineSchedule::once),
            Mode::Every => {
                let (_, unit) = UNITS.get(form.unit)?;
                let seconds = interval_seconds(&text(&self.every, cx), *unit)
                    .filter(|seconds| *seconds >= form.min_interval_seconds)?;
                Some(RoutineSchedule::interval(seconds))
            }
            Mode::Daily | Mode::Weekdays | Mode::Weekly => {
                let (hour, minute) = parse_clock(&text(&self.time, cx))?;
                let day = match form.mode {
                    Mode::Weekdays => CronDay::Weekdays,
                    Mode::Weekly => CronDay::Day(form.weekday),
                    _ => CronDay::Every,
                };
                Some(cron(SimpleCron { minute, hour, day }.expression()))
            }
            Mode::Advanced => {
                let expression = text(&self.cron, cx);
                (!expression.is_empty()).then(|| cron(expression))
            }
        }
    }

    /// When the routine stops; `Err` when the chosen end is invalid or already past.
    pub(super) fn ends_at(&self, form: &RoutineForm, cx: &App) -> Result<Option<i64>, ()> {
        let at = match (form.mode, form.ends) {
            (Mode::Once | Mode::Bindings, _) | (_, 0) => return Ok(None),
            (_, 1) => DURATIONS
                .get(form.duration_unit)
                .and_then(|(_, unit)| duration_end(&text(&self.duration, cx), *unit, now())),
            _ => parse_local(&text(&self.end_at, cx)),
        };
        at.filter(|at| *at > now()).map(Some).ok_or(())
    }

    pub(super) fn summary(&self, form: &RoutineForm, cx: &App) -> String {
        if form.watch {
            return "Run the prompt when your script or service sends a named event.".to_owned();
        }
        if form.mode == Mode::Bindings {
            return if form.saved_triggers == Some(0) {
                "Runs when you start it."
            } else {
                "Runs when its saved triggers occur."
            }
            .into();
        }
        match (self.schedule(form, cx), self.ends_at(form, cx)) {
            (Some(schedule), Ok(Some(end))) => {
                format!(
                    "{} · ends {}",
                    schedule_summary(&schedule),
                    format_local(end)
                )
            }
            (Some(schedule), _) => schedule_summary(&schedule),
            (None, _) => "Choose a valid schedule.".into(),
        }
    }
}

/// Replace just the trigger represented by the editor, preserving its identity.
pub(super) fn edited_bindings(
    routine: Option<&Routine>,
    on: Option<HookSelector>,
) -> Vec<RoutineBinding> {
    let mut bindings = routine.map_or_else(Vec::new, |r| r.bindings.clone()); // rules-allow: the editor saves a new definition while the catalog retains its copy
    if let Some(on) = on {
        let index = routine.and_then(|r| {
            scheduled_start(&r.bindings)
                .map(|(i, _, _)| i)
                .or_else(|| watched_start(r).map(|(i, _)| i))
        });
        if let Some(binding) = index.and_then(|i| bindings.get_mut(i)) {
            binding.on = on;
        } else {
            bindings.push(RoutineBinding {
                id: crate::gateway::request_id(),
                on,
                action: RoutineAction::Start,
            });
        }
    }
    bindings
}

impl RoutineForm {
    pub(super) fn selector(&self, bot_id: &std::sync::Arc<str>, cx: &App) -> Option<HookSelector> {
        if self.watch {
            let name = text(&self.inputs.event, cx);
            return (!name.is_empty() && name.len() <= 128).then(|| HookSelector::Event {
                source: HookSource::Bot {
                    bot_id: std::sync::Arc::clone(bot_id),
                },
                kind: HookKind::CustomReceived,
                routine_outcome: None,
                session_outcome: None,
                custom_name: Some(name),
            });
        }
        Some(HookSelector::Schedule {
            schedule: self.inputs.schedule(self, cx)?,
            ends_at: self.inputs.ends_at(self, cx).ok()?,
        })
    }
}

#[cfg(test)]
mod numeric_tests {
    use super::duration_end;

    #[test]
    fn routine_end_dates_reject_multiplication_and_addition_overflow() {
        assert_eq!(duration_end("2", 60, 1_000), Some(1_120));
        assert_eq!(duration_end(&i64::MAX.to_string(), 60, 1_000), None);
        assert_eq!(duration_end(&i64::MIN.to_string(), 60, 1_000), None);
        assert_eq!(duration_end("1", 1, i64::MAX), None);
    }
}

#[cfg(test)]
mod binding_tests {
    use super::{edited_bindings, scheduled_start};
    use mobius_gateway::wire::{
        HookKind, HookSelector, HookSource, Routine, RoutineAction, RoutineBinding,
        RoutineDestination, RoutineSchedule,
    };

    fn event() -> RoutineBinding {
        RoutineBinding {
            id: "outage".into(),
            on: HookSelector::Event {
                source: HookSource::Bot {
                    bot_id: "bot".into(),
                },
                kind: HookKind::CustomReceived,
                routine_outcome: None,
                session_outcome: None,
                custom_name: Some("outage".into()),
            },
            action: RoutineAction::Pause,
        }
    }

    #[test]
    fn editing_schedule_preserves_identity_and_other_actions() {
        let original = vec![
            event(),
            RoutineBinding {
                id: "monitor".into(),
                on: HookSelector::Schedule {
                    schedule: RoutineSchedule::interval(60),
                    ends_at: Some(123),
                },
                action: RoutineAction::Start,
            },
            RoutineBinding {
                id: "stop-later".into(),
                on: HookSelector::Schedule {
                    schedule: RoutineSchedule::interval(120),
                    ends_at: None,
                },
                action: RoutineAction::Stop {
                    run_id: "active-run".into(),
                },
            },
        ];
        let routine = Routine {
            last_delivery: None,
            id: "r".into(),
            bot_id: "bot".into(),
            workspace: "/tmp".into(),
            instructions: "Check".into(),
            answer_in: RoutineDestination::Bot,
            bindings: original.clone(),
            enabled: true,
            finished: false,
            next_run_at: None,
        };
        let edited = edited_bindings(
            Some(&routine),
            Some(HookSelector::Schedule {
                schedule: RoutineSchedule::interval(300),
                ends_at: None,
            }),
        );
        assert_eq!(edited[0], original[0]);
        assert_eq!(edited[2], original[2]);
        assert_eq!(&*edited[1].id, "monitor");
        assert_eq!(edited[1].action, RoutineAction::Start);
        assert_eq!(scheduled_start(&edited).unwrap().1.every_seconds, Some(300));
    }
}
