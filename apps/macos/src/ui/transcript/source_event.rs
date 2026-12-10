//! An event a watch or a schedule handed the bot (SourceEventLine in TranscriptView.swift):
//! one muted line naming what sent it, the instruction and the event's record behind the
//! chevron. The bot's answer is the message that follows.

use super::disclosure::{output_body, summary_row};
use crate::ui::Workspace;
use crate::ui::primitives::{Type, Typography as _, chevron, glyph, icon, space, symbol_icon_or};
use gpui::{AnyElement, Context, IntoElement as _, ParentElement as _, SharedString, Styled, div};
use mobius_gateway::wire::{
    AutomationRecipe, AutomationRecipeTrigger, ReceiverPreset, Routine, RoutineCompletionPolicy,
};

pub(super) struct SourceEvent<'a> {
    /// The event's JSON, as the gateway printed it.
    record: &'a str,
    instruction: String,
    /// The name the watch listens for, or the schedule whose run finished: what sent the event.
    name: Option<String>,
    routine_id: Option<String>,
    /// Set when a schedule's timer sent the event.
    is_schedule: bool,
}

/// The gateway writes the event as a heading, a fenced JSON block and the instruction.
// ponytail: recognised by that heading and parsed on each draw; a block role for source
// events is the sturdier mark.
pub(super) fn parse(text: &str) -> Option<SourceEvent<'_>> {
    let (_, rest) = text
        .strip_prefix("Committed source event")?
        .split_once("```json\n")?;
    let (record, rest) = rest.split_once("\n```")?;
    let json = serde_json::from_str::<serde_json::Value>(record).ok();
    let field = |key: &str| Some(json.as_ref()?.get("data")?.get(key)?.as_str()?.to_owned());
    Some(SourceEvent {
        record,
        // The first line is the instruction's own heading.
        instruction: rest
            .lines()
            .filter(|line| !line.trim().is_empty())
            .skip(1)
            .collect::<Vec<_>>()
            .join(" "),
        name: field("name"),
        routine_id: field("routine_id"),
        is_schedule: field("binding_id").is_some(),
    })
}

/// The glyph and title of what sent the event. A watch's name takes its recipe's title when
/// it is a recipe's service or event, else its service's; a watch of the user's own naming
/// keeps that name under the bell. A schedule's finished run is named by its recipe.
fn source<'a>(
    event: &'a SourceEvent<'_>,
    presets: &'a [ReceiverPreset],
    recipes: &'a [AutomationRecipe],
    routines: &[Routine],
) -> (&'static str, &'a str) {
    if let Some(name) = event.name.as_deref() {
        for preset in presets {
            let glyph = symbol_icon_or(preset.symbol.as_ref(), "hi.plugsConnected");
            let recipe = recipes.iter().find(|recipe| {
                matches!(
                    &recipe.trigger,
                    AutomationRecipeTrigger::Watch { preset_id, event_name }
                        if **preset_id == *preset.id && (name == preset.id || name == &**event_name)
                )
            });
            if let Some(recipe) = recipe {
                return (glyph, &recipe.label);
            }
            if preset.id == name {
                return (glyph, &preset.label);
            }
        }
        return ("hi.bellDot", name);
    }
    let Some(id) = event.routine_id.as_deref() else {
        return if event.is_schedule {
            ("hi.clock", "Schedule")
        } else {
            ("hi.bellDot", "Event")
        };
    };
    let recipe = routines
        .iter()
        .find(|routine| &*routine.id == id)
        .and_then(|routine| match routine.completion_policy.as_ref()? {
            RoutineCompletionPolicy::NotifyPersistentChat { recipe } => recipe.as_deref(),
        })
        .and_then(|id| recipes.iter().find(|recipe| &*recipe.id == id));
    match recipe {
        Some(recipe) => ("hi.sparkle", &recipe.label),
        None => ("hi.clock", "Schedule"),
    }
}

impl Workspace {
    pub(super) fn source_event_line(
        &self,
        entry_id: &str,
        event: &SourceEvent<'_>,
        scope: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = self.palette;
        let id = format!("{scope}:{entry_id}:source");
        let gateway = self.client.state.gateway.as_ref();
        let (glyph, title) = source(
            event,
            gateway.map_or(&[], |gateway| &gateway.watch_presets),
            gateway.map_or(&[], |gateway| &gateway.automation_recipes),
            &self.client.state.routines,
        );
        let heading = summary_row(
            icon(glyph, &p).size(glyph::INLINE),
            SharedString::from(title.to_owned()),
            chevron(self.expanded.contains(&id), &p).into_any_element(),
            &p,
        );
        let header = self.disclosure_button(
            format!("{id}:heading").into(),
            &id,
            scope,
            title,
            heading,
            cx,
        );
        let body = self.disclosure_shows(&id).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(space::S)
                .typography(Type::Body)
                .text_color(p.muted)
                .children(
                    (!event.instruction.is_empty())
                        .then(|| SharedString::from(event.instruction.as_str().to_owned())),
                )
                .child(output_body(&id, event.record.to_owned(), &p))
                .into_any_element()
        });
        self.disclosure(&id, header, body, space::S, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::v1::test;

    fn text(data: &str) -> String {
        format!(
            "Committed source event (advisory evidence):\n\n```json\n{{\n  \"id\": \"e\",\n  \
             \"data\": {data}\n}}\n```\n\nUser's saved reporting instruction:\nSummarize it.\n\nBe brief."
        )
    }

    #[test]
    fn source_events_parse_to_their_sender_and_instruction() {
        let watch = text(r#"{"type":"custom_received","name":"deploy","text":"```"}"#);
        let event = parse(&watch).unwrap();
        assert_eq!(event.instruction, "Summarize it. Be brief.");
        assert!(event.record.starts_with('{') && event.record.ends_with('}'));
        assert_eq!(source(&event, &[], &[], &[]), ("hi.bellDot", "deploy"));

        let run = text(r#"{"type":"run_finished","routine_id":"r1"}"#);
        let event = parse(&run).unwrap();
        assert_eq!(event.routine_id.as_deref(), Some("r1"));
        assert_eq!(source(&event, &[], &[], &[]), ("hi.clock", "Schedule"));

        assert_eq!(
            source(&parse(&text("{}")).unwrap(), &[], &[], &[]),
            ("hi.bellDot", "Event")
        );
        assert!(parse("An ordinary answer with ```json\n{}\n```").is_none());
    }
}
