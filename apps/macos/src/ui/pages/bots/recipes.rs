//! Which automation is whose: a recipe's (`Proactive agent`, `Bot email`), and the source a
//! watch listens to. A recipe has no form of its own; it is the schedule form or the watch
//! connect flow, filled in ahead.

use super::schedule::watched_start;
use mobius_gateway::wire::{
    AutomationRecipe, AutomationRecipeTrigger, ReceiverPreset, Routine, RoutineCompletionPolicy,
};

/// Returns the guided recipe identifier bound to `routine`, if any.
pub(super) fn routine_recipe_id(routine: &Routine) -> Option<&str> {
    match routine.completion_policy.as_ref()? {
        RoutineCompletionPolicy::NotifyPersistentChat { recipe } => recipe.as_deref(),
    }
}

/// The automation of `bot_id` that is `recipe`'s card: the one made from it, or a watch on
/// the recipe's own source however it was set up.
pub(super) fn automation_owner<'a>(
    recipe: &AutomationRecipe,
    routines: &'a [Routine],
    bot_id: &str,
) -> Option<&'a Routine> {
    routines
        .iter()
        .filter(|routine| routine.bot_id.as_ref() == bot_id)
        .find(|routine| {
            if routine_recipe_id(routine) == Some(&*recipe.id) {
                return true;
            }
            let AutomationRecipeTrigger::Watch {
                preset_id,
                event_name,
            } = &recipe.trigger
            else {
                return false;
            };
            watched_start(routine)
                .is_some_and(|(_, name)| name == &**preset_id || name == &**event_name)
        })
}

/// The source a watch named `name` listens to: the preset of that name, or the one a
/// recipe watches for an event of that name. A watch of the user's own naming has none.
pub(super) fn watch_source<'a>(
    name: &str,
    presets: &'a [ReceiverPreset],
    recipes: &[AutomationRecipe],
) -> Option<&'a ReceiverPreset> {
    presets.iter().find(|preset| {
        preset.id == name
            || recipes.iter().any(|recipe| {
                matches!(
                    &recipe.trigger,
                    AutomationRecipeTrigger::Watch { preset_id, event_name }
                        if **preset_id == *preset.id && &**event_name == name
                )
            })
    })
}

/// A watch source's glyph, wherever the source is shown.
pub(super) fn source_glyph(id: &str) -> &'static str {
    match id {
        "github" => "hi.github",
        "agentmail" => "hi.mail02",
        "local" => "hi.fileScript",
        _ => "hi.link",
    }
}

#[cfg(test)]
mod tests {
    use super::{automation_owner, routine_recipe_id, source_glyph, watch_source};
    use mobius_gateway::wire::{
        AutomationRecipe, AutomationRecipeTrigger, HookKind, HookSelector, HookSource,
        ReceiverPreset, Routine, RoutineAction, RoutineBinding, RoutineCompletionPolicy,
        RoutineDestination,
    };

    fn routine(bot_id: &str, recipe: Option<&str>, watch: Option<&str>) -> Routine {
        Routine {
            last_delivery: None,
            answer_in: RoutineDestination::Run,
            id: format!(
                "{bot_id}-{}-{}",
                recipe.unwrap_or("none"),
                watch.unwrap_or("none")
            )
            .into(),
            bot_id: bot_id.into(),
            workspace: "/tmp".into(),
            instructions: "Check for updates".into(),
            bindings: watch
                .map(|name| RoutineBinding {
                    id: "watch".into(),
                    on: HookSelector::Event {
                        source: HookSource::Bot {
                            bot_id: bot_id.into(),
                        },
                        kind: HookKind::CustomReceived,
                        routine_outcome: None,
                        session_outcome: None,
                        custom_name: Some(name.into()),
                    },
                    action: RoutineAction::Start,
                })
                .into_iter()
                .collect(),
            completion_policy: recipe.map(|id| RoutineCompletionPolicy::NotifyPersistentChat {
                recipe: Some(id.into()),
            }),
            enabled: true,
            finished: false,
            next_run_at: None,
        }
    }

    fn recipe(id: &str, trigger: AutomationRecipeTrigger) -> AutomationRecipe {
        AutomationRecipe {
            id: id.into(),
            label: id.into(),
            description: "".into(),
            default_instruction: "".into(),
            trigger,
            available: true,
            unavailable_reason: None,
        }
    }

    fn email() -> AutomationRecipe {
        recipe(
            "bot_email",
            AutomationRecipeTrigger::Watch {
                preset_id: "agentmail".into(),
                event_name: "message.received".into(),
            },
        )
    }

    fn preset(id: &str) -> ReceiverPreset {
        serde_json::from_value(serde_json::json!({"id": id, "label": id, "instructions": ""}))
            .unwrap()
    }

    #[test]
    fn a_recipe_owns_the_automation_made_from_it_for_that_bot() {
        let proactive = recipe(
            "proactive_agent",
            AutomationRecipeTrigger::Interval {
                every_seconds: 21_600,
            },
        );
        let routines = [
            routine("bot-a", None, None),
            routine("bot-b", Some("proactive_agent"), None),
            routine("bot-a", Some("proactive_agent"), None),
        ];
        assert_eq!(routine_recipe_id(&routines[0]), None);
        assert_eq!(
            automation_owner(&proactive, &routines, "bot-a").map(|r| &*r.id),
            Some("bot-a-proactive_agent-none")
        );
        assert!(automation_owner(&email(), &routines, "bot-a").is_none());
    }

    #[test]
    fn a_watch_on_a_recipes_source_is_that_recipes_card() {
        for name in ["agentmail", "message.received"] {
            let routines = [routine("bot-a", None, Some(name))];
            assert!(automation_owner(&email(), &routines, "bot-a").is_some());
            assert!(automation_owner(&email(), &routines, "bot-b").is_none());
        }
        let own = [routine("bot-a", None, Some("deploys"))];
        assert!(automation_owner(&email(), &own, "bot-a").is_none());
    }

    #[test]
    fn a_watch_takes_the_source_of_its_name_or_of_its_recipes_event() {
        let presets = [preset("github"), preset("agentmail"), preset("local")];
        let recipes = [email()];
        let source =
            |name| watch_source(name, &presets, &recipes).map(|source| source_glyph(&source.id));
        assert_eq!(source("github"), Some("hi.github"));
        assert_eq!(source("message.received"), Some("hi.mail02"));
        assert_eq!(source("local"), Some("hi.fileScript"));
        assert_eq!(source("deploys"), None);
        assert_eq!(source_glyph("custom"), "hi.link");
    }
}
