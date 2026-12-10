//! Guided automation recipes: a private check that tells the user only what is worth telling.
//!
//! A recipe is an ordinary routine (`answer_in = run`) with a completion policy. Its run
//! reports at most one message through its `report_to_user` tool; a message rides the routine's `RunFinished` event into
//! the hook outbox as a report to the Bot's persistent conversation.

use std::sync::Arc;

use crate::wire::{
    AutomationRecipe, AutomationRecipeTrigger, RoutineCompletionPolicy, RoutineDestination,
};
use crate::{Error, Result};

/// Opens the report a check's message makes to the Bot's persistent conversation.
pub(super) const NOTICE_INSTRUCTION: &str = "One of your private checks finished with the message below. Tell the user what it found in your own words, briefly, unless you already told them the same thing.";

/// The guided recipes this connection can offer.
pub(crate) fn automation_recipes(watch_https: bool) -> Vec<AutomationRecipe> {
    vec![
        AutomationRecipe {
            id: "proactive_agent".into(),
            label: "Proactive agent".into(),
            description: "Runs a private check every six hours and reaches out in Bot chat only when it finds something worth sharing or needs a decision.".into(),
            default_instruction: "Watch for useful updates, open questions, or items that need a decision. Review recent context and permitted memories, avoid repeating anything already shared unless something materially changed, and stay silent when nothing new warrants attention.".into(),
            trigger: AutomationRecipeTrigger::Interval {
                every_seconds: 6 * 3600,
            },
            available: true,
            unavailable_reason: None,
        },
        AutomationRecipe {
            id: "bot_email".into(),
            label: "Bot email".into(),
            description: "Checks incoming mail in a private session via a signed AgentMail watch and reaches out in Bot chat only when an email needs attention or a decision.".into(),
            default_instruction: "Triage incoming email. Reach out only when a message needs attention or a decision, including the sender, subject, and message reference. Stay silent on receipts, newsletters, automated notices, and duplicates, and never claim to send replies.".into(),
            trigger: AutomationRecipeTrigger::Watch {
                preset_id: "agentmail".into(),
                event_name: "message.received".into(),
            },
            available: watch_https,
            unavailable_reason: (!watch_https)
                .then(|| "HTTPS webhook ingress is not enabled on this gateway".into()),
        },
    ]
}

/// The recipe a policy binds its routine to.
pub(super) fn recipe_id(policy: Option<&RoutineCompletionPolicy>) -> Option<&str> {
    let RoutineCompletionPolicy::NotifyPersistentChat { recipe } = policy?;
    recipe.as_deref()
}

/// A policy only makes sense on a private run of a known recipe.
pub(super) fn validate_policy(
    answer_in: &RoutineDestination,
    policy: Option<&RoutineCompletionPolicy>,
) -> Result<()> {
    if policy.is_some() && *answer_in != RoutineDestination::Run {
        return Err(Error::Invalid(
            "a completion policy requires answer_in = run".into(),
        ));
    }
    match recipe_id(policy) {
        Some(id)
            if !automation_recipes(true)
                .iter()
                .any(|recipe| &*recipe.id == id) =>
        {
            Err(Error::Invalid(format!("unknown automation recipe `{id}`")))
        }
        _ => Ok(()),
    }
}

/// What a check's transcript ends with when it reported nothing.
const NO_RESPONSE: &str = "Turn ended with no user-facing response";

/// Ends the newest page of a check that reported nothing with a notice saying so.
pub(crate) fn note_no_report(page: &mut crate::wire::TranscriptPage) {
    use crate::wire::{
        TranscriptChild, TranscriptItem, TranscriptItemContent, TranscriptPosition, TranscriptRow,
        TranscriptRowKind,
    };
    let (Some(last), Some(row)) = (page.items.last(), page.rows.last()) else {
        return;
    };
    let id: Arc<str> = "no-report".into();
    let position = TranscriptPosition {
        depth: 0,
        sequence: row.position.sequence + 1,
        index: 0,
    };
    let item = TranscriptItem {
        id: Arc::clone(&id),
        turn_id: last.turn_id.as_ref().map(Arc::clone),
        recorded_at_ms: last.recorded_at_ms,
        state: crate::wire::TranscriptItemState::Complete,
        terminal: false,
        starts_turn: false,
        resumed: false,
        inherited: false,
        target: None,
        content: TranscriptItemContent::Notice {
            tone: mobius::protocol::FrontendTone::Neutral,
            text: NO_RESPONSE.into(),
            failure: None,
            reply_retry: None,
        },
    };
    page.items.push(Arc::new(item));
    page.rows.push(Arc::new(TranscriptRow {
        id: Arc::clone(&id),
        position,
        items: vec![TranscriptChild::Item(id)],
        kind: TranscriptRowKind::Notice,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_that_reported_nothing_ends_with_a_notice() {
        let mut page: crate::wire::TranscriptPage = serde_json::from_value(serde_json::json!({
            "items": [{"id": "a", "turn_id": "t", "recorded_at_ms": 0, "state": "complete",
                "target": null, "kind": "assistant", "phase": "final_answer", "text": "Nothing new."}],
            "rows": [{"id": "r", "position": {"depth": 0, "sequence": 1, "index": 0},
                "items": [{"item": "a"}], "kind": "entry"}],
        }))
        .unwrap();
        note_no_report(&mut page);
        let shown = serde_json::to_value(&page).unwrap();
        assert_eq!(shown["items"][0]["text"], "Nothing new.");
        assert_eq!(shown["items"][1]["kind"], "notice");
        assert_eq!(shown["items"][1]["text"], NO_RESPONSE);
        assert_eq!(shown["rows"][1]["kind"], "notice");
        assert_eq!(shown["rows"][1]["position"]["sequence"], 2);
    }

    #[test]
    fn a_policy_needs_a_private_run_of_a_known_recipe() {
        let policy = |recipe: &str| RoutineCompletionPolicy::NotifyPersistentChat {
            recipe: Some(recipe.into()),
        };
        assert!(validate_policy(&RoutineDestination::Run, Some(&policy("bot_email"))).is_ok());
        assert!(validate_policy(&RoutineDestination::Run, Some(&policy("nope"))).is_err());
        assert!(validate_policy(&RoutineDestination::Bot, Some(&policy("bot_email"))).is_err());
    }
}
