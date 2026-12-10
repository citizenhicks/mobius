//! A Bot's automations as cards on its overview, and the commands they send.

use super::Pending;
use super::menu::MenuAction;
use super::recipes::{automation_owner, routine_recipe_id, source_glyph, watch_source};
use super::schedule::{now, routine_summary, watched_start};
use crate::ui::Workspace;
use crate::ui::primitives::{
    Card, CardDetail, CardGrid, CardMark, CardSwitch, Group, Section, compact_duration, single_line,
};
use crate::ui::runtime::Link;
use gpui::{Context, ParentElement as _, SharedString, Window};
use mobius_gateway::wire::{
    AutomationRecipeTrigger, BotRecord, ClientMessage, Routine, RoutineAction, RoutineCommand,
    RoutineDeliveryStatus, RoutineDestination,
};
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

/// Placeholder cards while a Bot's page loads, per section: its final layout, so nothing
/// moves when the cards arrive.
pub(super) const LOADING_SETTINGS: usize = 4;
const LOADING_AUTOMATIONS: usize = 2;
pub(super) const LOADING_CAPABILITIES: usize = 6;

impl Workspace {
    /// Reloads every routine and run; the one builder of these requests.
    pub(in crate::ui) fn refresh_routines(&mut self, cx: &mut Context<Self>) {
        for message in [
            ClientMessage::ListRoutines {
                request_id: crate::gateway::request_id(),
                bot_id: None,
            },
            ClientMessage::ListRoutineHistory {
                request_id: crate::gateway::request_id(),
                id: None,
            },
        ] {
            self.send(message, cx);
        }
    }

    /// Distinct chat workspaces, the places a routine can run.
    pub(super) fn routine_workspaces(&self) -> Vec<SharedString> {
        let mut workspaces: Vec<SharedString> = self
            .client
            .state
            .sessions
            .iter()
            .filter_map(|session| session.session_context.workspace_label.as_deref())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(SharedString::from)
            .collect();
        workspaces.sort_by_key(|path| crate::ui::navigation::workspace_name(path).to_lowercase());
        workspaces
    }

    /// Every automation as a card: the gateway's recipes, then the Bot's own schedules and
    /// watches. Bindings from before automations keep their rows below.
    pub(super) fn automations_section(&self, bot: &BotRecord, cx: &Context<Self>) -> Section {
        let gateway = self.client.state.gateway.as_ref();
        let recipes = gateway.map_or(&[][..], |gateway| gateway.automation_recipes.as_slice());
        let presets = gateway.map_or(&[][..], |gateway| &gateway.watch_presets[..]);
        let routines = &self.client.state.routines;
        let section = Section::new("Automations");
        if !self.bots.routines_loaded
            && routines.is_empty()
            && !matches!(self.client.link, Link::Failed(_))
        {
            return section.child(CardGrid::new().loading(LOADING_AUTOMATIONS));
        }
        let usable = self.client.link.is_ready() && self.harness_available(bot.harness);
        let mut grid = CardGrid::new();
        // A watch on a recipe's own source is that recipe, however it was set up.
        let owners: Vec<_> = recipes
            .iter()
            .map(|recipe| automation_owner(recipe, routines, &bot.id))
            .collect();
        for (recipe, owner) in recipes.iter().zip(&owners) {
            let glyph = match &recipe.trigger {
                AutomationRecipeTrigger::Interval { .. } => "hi.sparkle",
                AutomationRecipeTrigger::Watch { preset_id, .. } => source_glyph(preset_id),
            };
            let (bot_id, recipe_id) = (Arc::clone(&bot.id), Arc::clone(&recipe.id));
            let card = Card::new(
                SharedString::from(format!("recipe:{}:{}", bot.id, recipe.id)),
                SharedString::from(Arc::clone(&recipe.label)),
                glyph,
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.recipe_dialog(Arc::clone(&bot_id), &recipe_id, window, cx);
            }));
            grid = grid.card(match owner {
                Some(routine) => self.automation_state(card, routine, cx),
                // What a gateway still lacks for a recipe is said in its setup, not on its card.
                None => card
                    .detail(CardDetail::Subtext("Set up".into()))
                    .disabled(!usable),
            });
        }
        let mut own: Vec<_> = routines
            .iter()
            .filter(|routine| routine.bot_id == bot.id)
            // A recipe's automation is its recipe's card.
            .filter(|routine| !owners.iter().flatten().any(|owner| owner.id == routine.id))
            .collect();
        own.sort_by_key(|routine| routine.next_run_at.unwrap_or(i64::MAX));
        for routine in own {
            let id = Arc::clone(&routine.id);
            // A watch of the user's own naming keeps the bell.
            let glyph = watched_start(routine).map_or("hi.clock", |(_, name)| {
                watch_source(name, presets, recipes)
                    .map_or("hi.bellDot", |source| source_glyph(&source.id))
            });
            let card = Card::new(
                SharedString::from(format!("routine:{}", routine.id)),
                single_line(&routine.instructions),
                glyph,
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                let routine = this.client.state.routines.iter().find(|r| r.id == id);
                let routine = routine.cloned(); // rules-allow: the editor owns the routine it opens on
                if let Some(routine) = routine.map(Rc::new) {
                    this.routine_dialog(Arc::clone(&routine.bot_id), Some(routine), window, cx);
                }
            }));
            grid = grid.card(self.automation_state(card, routine, cx));
        }
        let section = section.child(grid);
        match self.client.state.subscriptions.get(&bot.id) {
            Some(subscriptions) if !subscriptions.is_empty() => {
                let mut group = Group::new();
                for subscription in subscriptions {
                    group = group.child(self.subscription_row(subscription, cx));
                }
                section.child(group)
            }
            _ => section,
        }
    }

    /// The toolbar's plus: one list holds both, so adding asks which.
    pub(super) fn new_automation_actions(bot: &BotRecord) -> Vec<MenuAction> {
        let (schedule, watch) = (Arc::clone(&bot.id), Arc::clone(&bot.id));
        vec![
            MenuAction::new("Schedule", "hi.clock", move |this, window, cx| {
                this.routine_dialog(Arc::clone(&schedule), None, window, cx);
            }),
            MenuAction::new("Watch", "hi.bellDot", move |this, window, cx| {
                this.watch_dialog(Arc::clone(&watch), window, cx);
            }),
        ]
    }

    /// The automation's switch, and where it stands as the card's mark: the mark's words
    /// are its trigger and what comes next.
    fn automation_state(&self, card: Card, routine: &Routine, cx: &Context<Self>) -> Card {
        let p = self.palette;
        let (id, enabled) = (Arc::clone(&routine.id), routine.enabled);
        let switch = CardSwitch::new(
            enabled,
            cx.listener(move |this, _: &bool, _, cx| this.toggle_routine(&id, enabled, cx)),
        )
        .locked(routine.finished || !self.routine_runnable(routine));
        let summary = self.routine_header_summary(routine);
        let failed = routine
            .last_delivery
            .as_ref()
            .filter(|delivery| delivery.status == RoutineDeliveryStatus::Failed);
        let (mark, state) = if self.is_pending(&Pending::RunRoutine(Arc::clone(&routine.id))) {
            (CardMark::Running, "Running".to_owned())
        } else if let Some(delivery) = failed {
            let error = delivery.error.as_deref().unwrap_or("Delivery failed");
            (CardMark::Failed, error.to_owned())
        } else if routine.finished {
            (CardMark::Passed, "Finished".to_owned())
        } else if !enabled {
            (CardMark::Dot(p.muted), "Paused".to_owned())
        } else {
            let next = routine.next_run_at.map_or_else(
                || "Watching".to_owned(),
                |at| {
                    let seconds = u64::try_from(at.saturating_sub(now())).unwrap_or(0);
                    format!("Next in {}", compact_duration(seconds.saturating_mul(1000)))
                },
            );
            (CardMark::Dot(p.signal), next)
        };
        card.detail(CardDetail::Switch(switch))
            .status(mark, format!("{summary} · {state}"))
    }

    /// The chat an automation answers in, if it answers in one.
    pub(super) fn routine_chat(&self, routine: &Routine) -> Option<mobius::SessionId> {
        let bot_chat = || {
            let bot = self.client.state.bot(&routine.bot_id)?;
            Some(bot.conversation_session_id.share())
        };
        match &routine.answer_in {
            RoutineDestination::Chat { session_id } => Some(session_id.share()),
            RoutineDestination::Bot => bot_chat(),
            RoutineDestination::Run if routine.completion_policy.is_some() => bot_chat(),
            RoutineDestination::Run => None,
        }
    }

    fn routine_header_summary(&self, routine: &Routine) -> String {
        let schedule = routine_summary(routine);
        let Some(recipe_id) = routine_recipe_id(routine) else {
            return schedule;
        };
        let label = self
            .client
            .state
            .gateway
            .as_ref()
            .and_then(|gateway| {
                gateway
                    .automation_recipes
                    .iter()
                    .find(|recipe| recipe.id.as_ref() == recipe_id)
                    .map(|recipe| recipe.label.as_ref())
            })
            .unwrap_or(recipe_id);
        format!("{label} · {schedule}")
    }

    /// Whether the routine's Bot can run here: connected, and its harness set up on the gateway.
    pub(super) fn routine_runnable(&self, routine: &Routine) -> bool {
        self.client.link.is_ready()
            && self
                .client
                .state
                .bot(&routine.bot_id)
                .is_some_and(|bot| self.harness_available(bot.harness))
    }

    pub(super) fn run_routine(&mut self, id: &Arc<str>, cx: &mut Context<Self>) {
        self.routine_command(
            id,
            RoutineAction::Start,
            Pending::RunRoutine(Arc::clone(id)),
            cx,
        );
    }

    pub(super) fn routine_command(
        &mut self,
        id: &Arc<str>,
        action: RoutineAction,
        pending: Pending,
        cx: &mut Context<Self>,
    ) {
        let request_id = crate::gateway::request_id();
        let message = ClientMessage::RoutineCommand {
            request_id: Arc::clone(&request_id),
            command: RoutineCommand {
                routine_id: Arc::clone(id),
                action,
            },
        };
        self.track_bots_request(request_id, pending, message, cx);
    }

    pub(super) fn toggle_routine(&mut self, id: &Arc<str>, enabled: bool, cx: &mut Context<Self>) {
        self.routine_command(
            id,
            if enabled {
                RoutineAction::Pause
            } else {
                RoutineAction::Resume
            },
            Pending::Routine,
            cx,
        );
    }

    pub(super) fn delete_routine(
        &self,
        id: &Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = Arc::clone(id);
        self.confirm_destructive(
            "Delete this automation?",
            "This removes the automation and its run history.",
            "Delete",
            window,
            cx,
            move |this, _, cx| {
                this.routine_command(&id, RoutineAction::Delete, Pending::Routine, cx);
            },
        );
    }
}
