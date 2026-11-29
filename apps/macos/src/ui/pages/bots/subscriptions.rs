//! Existing Bot event bindings retain their selectors, destinations and control actions.
use super::Pending;
use crate::ui::Workspace;
use crate::ui::primitives::{EditKind, Row, TextEdit, inline_button};
use gpui::{Context, SharedString, Window};
use mobius_gateway::wire::{
    BotAction, BotSubscription, ClientMessage, HookSelector, RoutineAction,
};
use std::sync::Arc;

impl Workspace {
    pub(super) fn subscription_row(&self, sub: &BotSubscription, cx: &Context<Self>) -> Row {
        let (title, target) = self.subscription_action(&sub.binding.action);
        let trigger = match &sub.binding.on {
            HookSelector::Event {
                custom_name: Some(name),
                ..
            } => format!("When {name} arrives"),
            HookSelector::Event { kind, .. } => format!(
                "On {}",
                serde_json::to_value(kind)
                    .ok()
                    .and_then(|v| v.as_str().map(|s| s.replace('_', " ")))
                    .unwrap_or_default()
            ),
            HookSelector::Schedule { schedule, .. } => super::schedule::schedule_summary(schedule),
        };
        let bot = Arc::clone(&sub.bot_id);
        let binding = Arc::clone(&sub.binding.id);
        let mut row = Row::new(
            SharedString::from(format!("subscription:{bot}:{binding}")),
            title,
        )
        .subtitle(format!("{trigger} · {target}"));
        if !sub.enabled {
            row = row.status(self.palette.muted, "Paused");
        }
        if matches!(&sub.binding.action, BotAction::Report { .. }) {
            let (bot, binding) = (Arc::clone(&bot), Arc::clone(&binding));
            row = row.control(
                inline_button(
                    SharedString::from(format!("edit-sub:{binding}")),
                    "Edit prompt",
                    "hi.pencilSimple",
                    cx,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.edit_subscription_prompt(&bot, &binding, window, cx);
                })),
            );
        }
        let (toggle_bot, toggle_id) = (Arc::clone(&bot), Arc::clone(&binding));
        row.control(
            inline_button(
                SharedString::from(format!("toggle-sub:{binding}")),
                if sub.enabled { "Pause" } else { "Resume" },
                if sub.enabled {
                    "hi.stopFill"
                } else {
                    "hi.playFill"
                },
                cx,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.update_subscription(
                    &toggle_bot,
                    &toggle_id,
                    |sub| sub.enabled = !sub.enabled,
                    cx,
                );
            })),
        )
        .control(
            inline_button(
                SharedString::from(format!("delete-sub:{binding}")),
                "Delete automation",
                "hi.trash",
                cx,
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                let bot = Arc::clone(&bot);
                let binding = Arc::clone(&binding);
                this.confirm_destructive(
                    "Delete this automation?",
                    "Future events will no longer be delivered.",
                    "Delete",
                    window,
                    cx,
                    move |this, _, cx| {
                        let request_id = crate::gateway::request_id();
                        this.track_bots_request(
                            Arc::clone(&request_id),
                            Pending::Routine,
                            ClientMessage::DeleteSubscription {
                                request_id,
                                bot_id: Arc::clone(&bot),
                                binding_id: Arc::clone(&binding),
                            },
                            cx,
                        );
                    },
                );
            })),
        )
    }

    fn subscription_action(&self, action: &BotAction) -> (String, String) {
        let chat_name = |id: &mobius::SessionId| {
            self.client
                .state
                .session_record(id)
                .map_or_else(|| id.to_string(), crate::ui::navigation::session_title)
        };
        match action {
            BotAction::Report {
                instruction,
                session_id,
                ..
            } => (
                String::clone(instruction), // rules-allow: GPUI owns the title after this binding borrow ends
                session_id
                    .as_ref()
                    .map_or_else(|| "Bot conversation".to_owned(), chat_name),
            ),
            BotAction::Routine { command } => (
                match command.action {
                    RoutineAction::Start => "Start run",
                    RoutineAction::Stop { .. } => "Stop run",
                    RoutineAction::Pause => "Pause automation",
                    RoutineAction::Resume => "Resume automation",
                    RoutineAction::Delete => "Delete automation",
                    RoutineAction::Update { .. } => "Update automation",
                }
                .into(),
                command.routine_id.to_string(),
            ),
            BotAction::Session { op, session_id } => (
                match **op {
                    mobius::protocol::Op::Message { .. } => "Send message",
                    mobius::protocol::Op::Interrupt { .. } => "Interrupt turn",
                    _ => "Control chat",
                }
                .into(),
                chat_name(session_id),
            ),
        }
    }

    fn binding(&self, bot: &str, id: &str) -> Option<&BotSubscription> {
        self.client
            .state
            .subscriptions
            .get(bot)?
            .iter()
            .find(|s| &*s.binding.id == id)
    }

    fn update_subscription(
        &mut self,
        bot: &str,
        id: &str,
        edit: impl FnOnce(&mut BotSubscription),
        cx: &mut Context<Self>,
    ) -> bool {
        let snapshot = self.binding(bot, id).cloned(); // rules-allow: the outbound update owns the binding, the catalog stays authoritative until acknowledged
        let Some(mut sub) = snapshot else {
            return false;
        };
        edit(&mut sub);
        let request_id = crate::gateway::request_id();
        self.track_bots_request(
            Arc::clone(&request_id),
            Pending::Routine,
            ClientMessage::SetSubscription {
                request_id,
                bot_id: sub.bot_id,
                binding: sub.binding,
                enabled: sub.enabled,
            },
            cx,
        )
    }

    fn edit_subscription_prompt(
        &self,
        bot: &Arc<str>,
        id: &Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(BotSubscription { binding, .. }) = self.binding(bot, id) else {
            return;
        };
        let BotAction::Report { instruction, .. } = &binding.action else {
            return;
        };
        let (bot, id) = (Arc::clone(bot), Arc::clone(id));
        self.edit_text(
            TextEdit::new("Edit prompt", instruction).kind(EditKind::Multiline { min: 2, max: 8 }),
            window,
            cx,
            move |this, text, _, cx| {
                this.update_subscription(
                    &bot,
                    &id,
                    |sub| {
                        if let BotAction::Report { instruction, .. } = &mut sub.binding.action {
                            instruction.clone_from(&text);
                        }
                    },
                    cx,
                )
            },
        );
    }
}
