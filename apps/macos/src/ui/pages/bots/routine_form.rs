//! The routine editor's state: its choices, its inputs and the schedule they describe.

use super::schedule::{
    CronDay, SimpleCron, format_local, local_zone, now, parse_clock, parse_local, scheduled_start,
    watched_start,
};
use crate::ui::Workspace;
use crate::ui::primitives::live_field;
use gpui::{App, AppContext as _, Context, Entity, FocusHandle, Result, SharedString, Window};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use gpui_component::searchable_list::SearchableVec;
use gpui_component::select::SelectState;
use mobius_gateway::wire::{
    AutomationRecipe, AutomationRecipeTrigger, HookKind, HookSelector, HookSource, ReceiverPreset,
    Routine, RoutineAction, RoutineBinding, RoutineCompletionPolicy, RoutineDestination,
    RoutineSchedule, RoutineScheduleKind,
};
use std::sync::Arc;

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

/// Which page of the automation dialog is up.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Stage {
    /// The watch sources, as cards.
    Sources,
    /// One source: what it is and what it sends.
    Source,
    /// Pairing (0), testing (1), then what to do with each event (2).
    Connect(usize),
    /// A schedule, or a watch that exists.
    Edit,
}

/// One event of a watch and what the bot does when it arrives; no event is any event.
pub(super) struct EventRule {
    pub(super) event: Option<String>,
    pub(super) instruction: Entity<TextareaState>,
}

/// The filter `rules` ask for: their events, or every event as soon as one rule takes any.
pub(super) fn selected_events<'a>(rules: impl IntoIterator<Item = Option<&'a str>>) -> Vec<String> {
    let mut events: Vec<String> = Vec::new();
    for event in rules {
        match event {
            None => return Vec::new(),
            Some(event) if events.iter().any(|held| held == event) => {}
            Some(event) => events.push(event.to_owned()),
        }
    }
    events
}

const RULE_PREFIX: &str = "When the event is ";
const ANY_EVENT: &str = "anything else";

/// One instruction for the whole watch: a lone rule's own words, or a block per event.
// ponytail: one automation and one answer destination for every event; an automation per
// event needs the gateway to fan one receiver out to several.
pub(super) fn joined_instruction(rules: &[(Option<&str>, &str)]) -> String {
    match rules {
        [(_, instruction)] => instruction.trim().to_owned(),
        rules => rules
            .iter()
            .map(|(event, instruction)| {
                let event = event.unwrap_or(ANY_EVENT);
                format!("{RULE_PREFIX}{event}: {}", instruction.trim())
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

/// `joined_instruction` undone: a saved watch's instruction split back into its events.
pub(super) fn saved_rules(instructions: &str, filter: &[String]) -> Vec<(Option<String>, String)> {
    let blocks: Vec<&str> = instructions.split("\n\n").collect();
    let parsed: Vec<_> = blocks
        .iter()
        .filter_map(|block| {
            let (name, instruction) = block.strip_prefix(RULE_PREFIX)?.split_once(": ")?;
            let event = (name != ANY_EVENT).then(|| name.to_owned());
            Some((event, instruction.to_owned()))
        })
        .collect();
    if parsed.len() == blocks.len() && parsed.len() > 1 {
        return parsed;
    }
    let event = match filter {
        [event] => Some(String::clone(event)), // rules-allow: the card owns its event name while the filter keeps its own
        _ => None,
    };
    vec![(event, instructions.to_owned())]
}

/// The dialog's choices; its text lives in `Inputs`.
pub(in crate::ui) struct RoutineForm {
    pub(super) inputs: Inputs,
    pub(super) focus: Option<FocusHandle>,
    pub(super) save: SaveState,
    /// The automation being edited.
    pub(super) routine_id: Option<Arc<str>>,
    pub(super) stage: Stage,
    /// Whether the connect flow came from a source's page it can go back to.
    pub(super) from_sources: bool,
    pub(super) rules: Vec<EventRule>,
    /// The events of the cards as a saved watch opened with them.
    pub(super) loaded_events: Option<Vec<Option<String>>>,
    pub(super) events_open: bool,
    pub(super) replaces_secret: bool,
    pub(super) workspace: SharedString,
    pub(super) answer_in: RoutineDestination,
    pub(super) completion_policy: Option<RoutineCompletionPolicy>,
    pub(super) watch: bool,
    pub(super) watch_setup: Option<super::watch_setup::WatchSetup>,
    pub(super) preparing_watch: bool,
    pub(super) watch_source: Option<usize>,
    pub(super) watch_origin: Option<String>,
    pub(super) watch_presets: Arc<[ReceiverPreset]>,
    pub(super) connected_connectors: std::collections::BTreeSet<Arc<str>>,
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
    /// A signing secret pasted from the sender; masked, and cleared once sent.
    pub(super) secret: Entity<InputState>,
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

fn share_policy(policy: &RoutineCompletionPolicy) -> RoutineCompletionPolicy {
    match policy {
        RoutineCompletionPolicy::NotifyPersistentChat { recipe } => {
            RoutineCompletionPolicy::NotifyPersistentChat {
                recipe: recipe.as_ref().map(Arc::clone),
            }
        }
    }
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

    /// A recipe's automation answers through its report, so it has no destination to choose.
    pub(super) fn reports(&self) -> bool {
        matches!(
            &self.completion_policy,
            Some(RoutineCompletionPolicy::NotifyPersistentChat { recipe: Some(_) })
        )
    }

    /// The source being connected.
    pub(super) fn source(&self) -> Option<&ReceiverPreset> {
        self.watch_presets.get(self.watch_source?)
    }

    /// Whether the chosen watch source already has an active shared Connector webhook.
    pub(super) fn uses_connected_connector(&self) -> bool {
        self.source()
            .is_some_and(|source| self.connected_connectors.contains(source.id.as_str()))
    }

    /// The event filter the cards ask for.
    pub(super) fn selected_events(&self) -> Vec<String> {
        selected_events(self.rules.iter().map(|rule| rule.event.as_deref()))
    }

    /// What the bot is told: the cards' instructions when the watch has them, else the one field.
    pub(super) fn instructions(&self, cx: &App) -> String {
        if self.rules.is_empty() {
            return self.inputs.instructions.read(cx).value().trim().to_owned();
        }
        let texts: Vec<_> = self
            .rules
            .iter()
            .map(|rule| rule.instruction.read(cx).value())
            .collect();
        let rules: Vec<_> = self
            .rules
            .iter()
            .zip(&texts)
            .map(|(rule, text)| (rule.event.as_deref(), text.as_str()))
            .collect();
        if rules.iter().any(|(_, text)| text.trim().is_empty()) {
            return String::new();
        }
        joined_instruction(&rules)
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
            completion_policy: routine
                .and_then(|r| r.completion_policy.as_ref())
                .map(share_policy),
            routine_id: routine.map(|routine| Arc::clone(&routine.id)),
            stage: Stage::Edit,
            from_sources: false,
            rules: Vec::new(),
            loaded_events: None,
            events_open: false,
            replaces_secret: false,
            watch: timer.is_none() && routine.and_then(watched_start).is_some(),
            focus: None,
            watch_setup: None,
            preparing_watch: false,
            watch_source: None,
            watch_origin: None,
            watch_presets: Default::default(),
            connected_connectors: std::collections::BTreeSet::new(),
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

    /// A guided recipe draft: private run with conditional persistent-chat completion.
    pub(super) fn for_recipe(
        recipe: &AutomationRecipe,
        routine: Option<&Routine>,
        watch_presets: &Arc<[ReceiverPreset]>,
        inputs: Inputs,
        min_interval_seconds: u64,
    ) -> Self {
        let mut form = Self::new(routine, &[], inputs, min_interval_seconds);
        form.answer_in = RoutineDestination::Run;
        form.workspace = routine.map_or_else(SharedString::default, |r| {
            r.workspace.to_string_lossy().into_owned().into()
        });
        form.completion_policy = Some(RoutineCompletionPolicy::NotifyPersistentChat {
            recipe: Some(Arc::clone(&recipe.id)),
        });
        match &recipe.trigger {
            AutomationRecipeTrigger::Interval { every_seconds } => {
                form.watch = false;
                form.mode = Mode::Every;
                form.unit = interval_unit(*every_seconds);
            }
            AutomationRecipeTrigger::Watch { preset_id, .. } => {
                form.watch = true;
                form.stage = Stage::Connect(0);
                form.watch_source = watch_presets
                    .iter()
                    .position(|preset| preset.id.as_str() == preset_id.as_ref());
            }
        }
        form
    }
}

/// A rule card's instruction field; typing in it redraws the dialog.
pub(super) fn rule_field(
    text: &str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<TextareaState> {
    let field = cx.new(|cx| {
        TextareaState::new(window, cx)
            .placeholder("What should this bot do?")
            .auto_grow(2, 8)
    });
    field.update(cx, |input, cx| input.set_value(text, window, cx));
    cx.subscribe(&field, |_, _, _: &InputEvent, cx| cx.notify())
        .detach();
    field
}

fn interval(routine: Option<&Routine>) -> u64 {
    routine
        .and_then(|routine| scheduled_start(&routine.bindings))
        .and_then(|(_, schedule, _)| schedule.every_seconds)
        .unwrap_or(600)
}

/// The largest unit that divides `seconds`.
pub(super) fn interval_unit(seconds: u64) -> usize {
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
                .placeholder("Instructions")
                .auto_grow(5, 10)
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
        let secret = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Paste signing secret")
        });
        cx.subscribe(&secret, |_, _, _: &InputEvent, cx| cx.notify())
            .detach();
        Self {
            instructions,
            secret,
            event: live_field(
                routine.and_then(watched_start).map_or("", |(_, name)| name),
                "Event name",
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

    /// Guided recipe inputs prefilled from an existing routine or the recipe's defaults.
    pub(super) fn for_recipe(
        recipe: &AutomationRecipe,
        routine: Option<&Routine>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        let inputs = Self::new(routine, window, cx);
        if routine.is_none() {
            inputs.instructions.update(cx, |input, cx| {
                input.set_value(recipe.default_instruction.as_ref(), window, cx);
            });
        }
        match &recipe.trigger {
            AutomationRecipeTrigger::Interval { every_seconds } => {
                let unit = interval_unit(*every_seconds);
                let value = UNITS
                    .get(unit)
                    .map_or(*every_seconds, |(_, size)| every_seconds / size)
                    .to_string();
                inputs
                    .every
                    .update(cx, |input, cx| input.set_value(&value, window, cx));
            }
            AutomationRecipeTrigger::Watch { event_name, .. } => {
                if routine.and_then(watched_start).is_none() {
                    inputs.event.update(cx, |input, cx| {
                        input.set_value(event_name.as_ref(), window, cx);
                    });
                }
            }
        }
        inputs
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
    pub(super) fn selector(&self, bot_id: &Arc<str>, cx: &App) -> Option<HookSelector> {
        if self.watch {
            let name = text(&self.inputs.event, cx);
            return (!name.is_empty() && name.len() <= 128).then(|| HookSelector::Event {
                source: HookSource::Bot {
                    bot_id: Arc::clone(bot_id),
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
mod rule_tests {
    use super::{joined_instruction, saved_rules, selected_events};

    #[test]
    fn several_events_save_as_one_instruction_and_open_as_their_cards() {
        let rules = [
            (Some("message.received"), "Triage it. "),
            (None, "Note it."),
        ];
        let joined = joined_instruction(&rules);
        assert_eq!(
            joined,
            "When the event is message.received: Triage it.\n\nWhen the event is anything else: Note it."
        );
        assert_eq!(
            saved_rules(&joined, &[]),
            [
                (Some("message.received".to_owned()), "Triage it.".to_owned()),
                (None, "Note it.".to_owned()),
            ]
        );
    }

    #[test]
    fn one_rule_saves_just_its_instruction() {
        assert_eq!(
            joined_instruction(&[(Some("push"), " Review. ")]),
            "Review."
        );
        assert_eq!(
            saved_rules("Review.", &["push".to_owned()]),
            [(Some("push".to_owned()), "Review.".to_owned())]
        );
        // A lone block that only looks like a rule stays one instruction.
        let lone = "When the event is push: Review.";
        assert_eq!(saved_rules(lone, &[]), [(None, lone.to_owned())]);
    }

    #[test]
    fn the_filter_is_the_named_events_unless_one_card_takes_any() {
        assert_eq!(
            selected_events([Some("push"), Some("issues"), Some("push")]),
            ["push", "issues"]
        );
        assert!(selected_events([Some("push"), None]).is_empty());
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
            completion_policy: None,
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
