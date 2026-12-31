//! Projected transcript rows, entries and attachment cards.

use super::attachment_stack::FileRow;
use super::attachment_stack::distinct_files;
use super::attribution::message_meta;
use super::{actions, attribution, collapsible, issue};
use crate::gateway::{TranscriptEntry, TranscriptStore};
use crate::numeric::ToFloat as _;
use crate::ui::TabContent;
use crate::ui::primitives::{
    Notice, Shape as _, Tone, Type, Typography as _, glyph, hairline, height, icon, motion,
    organic, palette, space, width,
};
use crate::ui::router::PageTab;
#[cfg(feature = "snapshot")]
use crate::ui::snapshot;
use crate::ui::theme::{Accent, Palette};
use crate::ui::{Workspace, chat};
use gpui::Hsla;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Div, InteractiveElement as _, IntoElement as _, ParentElement as _,
    Pixels, SharedString, Size, StatefulInteractiveElement as _, Styled, div, px, size,
};

use gpui_component::menu::ContextMenuExt as _;

use mobius::SessionId;
use mobius::protocol::{
    FrontendTone, MessageAuthor, MessageDelivery, MessageEvent, ModelStepContentPhase,
    SessionFileReference,
};
use mobius_gateway::wire::BotShape;
use mobius_gateway::wire::{TranscriptItemContent, TranscriptRow, TranscriptRowKind, TurnChanges};
use std::rc::Rc;
use std::sync::Arc;
/// The longest side of a generated image (TranscriptImageCard's widest card).
const IMAGE_CARD: f32 = 320.;

fn tone(tone: FrontendTone) -> Tone {
    match tone {
        FrontendTone::Error => Tone::Error,
        FrontendTone::Warning => Tone::Warning,
        FrontendTone::Success => Tone::Success,
        FrontendTone::Neutral => Tone::Info,
    }
}

pub(in crate::ui) fn streaming_row(transcript: &TranscriptStore, row: &TranscriptRow) -> bool {
    match row.kind {
        TranscriptRowKind::Entry { .. } => transcript.row_items(row).next().is_some_and(|entry| {
            entry.state == mobius_gateway::wire::TranscriptItemState::Streaming
        }),
        TranscriptRowKind::Worked {
            duration_ms: None, ..
        } => transcript
            .row_items(row)
            .any(|entry| entry.state == mobius_gateway::wire::TranscriptItemState::Streaming),
        _ => false,
    }
}

impl Workspace {
    /// One projected row at the transcript's width, rising in if it just arrived.
    pub(in crate::ui) fn transcript_row_view(
        &self,
        transcript: &TranscriptStore,
        row: &TranscriptRow,
        session_id: Option<&SessionId>,
        scope: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let content = self.transcript_row(transcript, row, session_id, scope, cx);
        let view = div()
            .id(SharedString::from(format!("{scope}:{}", row.id)))
            .mx_auto()
            .w_full()
            .max_w(width::TRANSCRIPT)
            .flex_shrink_0()
            .typography(Type::Prose)
            .text_color(self.palette.ink)
            .child(content);
        #[cfg(feature = "snapshot")]
        let view = view
            .relative()
            .child(crate::ui::snapshot::probe(format!("row:{}", row.id)));
        // A new row fades in while its list item grows, so neighbours slide rather than jump.
        if self.animate_transcript_row(scope, &row.id) {
            let id = SharedString::from(format!("reveal:{scope}:{}", row.id));
            motion::fade_in(view, id, motion::REVEAL, cx)
        } else {
            view.into_any_element()
        }
    }

    /// One transcript list item: `parts` in a column with the gap to the next item, at a
    /// height that follows them. Everything an item holds moves together, so a card or a
    /// gap that arrives late slides its neighbours instead of stepping them. The last item
    /// also carries the slack a removed tail leaves behind, closing on the same spring.
    pub(in crate::ui) fn transcript_list_item(
        &self,
        scope: &str,
        id: &str,
        last: bool,
        streaming: bool,
        parts: impl IntoIterator<Item = AnyElement>,
    ) -> AnyElement {
        let column = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(space::S)
            .children(parts)
            .when(!last, |column| column.pb(space::S));
        let item = motion::smooth(row_motion_id(scope, id), column)
            .grow_in(self.animate_transcript_row(scope, id))
            .streaming(streaming);
        if !last {
            return item.into_any_element();
        }
        // An opening or gliding turn can keep room below its last row.
        let room = self.turn_room(scope);
        div()
            .w_full()
            .child(item)
            .child(motion::smooth(tail_slack_id(scope), div()))
            .when(room > px(0.), |end| end.child(div().h(room)))
            .into_any_element()
    }

    /// One row: an entry, a notice, an event group or a turn's work.
    pub(super) fn transcript_row(
        &self,
        transcript: &TranscriptStore,
        row: &TranscriptRow,
        session_id: Option<&SessionId>,
        scope: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let first = transcript.row_items(row).next();
        match &row.kind {
            TranscriptRowKind::Entry { turn_changes } => {
                let Some(entry) = first else {
                    return div().into_any_element();
                };
                let changes = turn_changes.as_ref().map(|changes| (transcript, changes));
                self.transcript_entry(entry, changes, session_id, scope, cx)
            }
            TranscriptRowKind::Notice => match first {
                Some(entry) => match issue::provider_issue(entry) {
                    Some((issue, message)) => {
                        self.provider_issue_row(entry, issue, message, scope, cx)
                    }
                    None if entry.block().is_some() => self.notice_row(entry),
                    None => self.transcript_entry(entry, None, session_id, scope, cx),
                },
                None => div().into_any_element(),
            },
            TranscriptRowKind::Activity { counts } => {
                self.event_group(transcript, row, *counts, session_id, scope, cx)
            }
            TranscriptRowKind::Worked {
                counts,
                started_at_ms,
                duration_ms,
            } => self.worked_row(
                transcript,
                row,
                (*counts, *started_at_ms, *duration_ms),
                session_id,
                scope,
                cx,
            ),
        }
    }

    /// One entry; `turn_diff` is what the turn changed, for its last answer.
    pub(super) fn transcript_entry(
        &self,
        entry: &TranscriptEntry,
        turn_changes: Option<(&TranscriptStore, &TurnChanges)>,
        session_id: Option<&SessionId>,
        scope: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let content = match &entry.content {
            TranscriptItemContent::Message { message } if message.author == MessageAuthor::User => {
                self.user_bubble(entry, message, session_id, scope, cx)
            }
            TranscriptItemContent::Message { message } if entry.session_sender().is_some() => {
                self.session_message(entry, message, session_id, scope, cx)
            }
            TranscriptItemContent::Message { message } => {
                match super::source_event::parse(&message.text) {
                    Some(event) => self.source_event_line(&entry.id, &event, scope, cx),
                    None => self.assistant_prose(entry, &message.text, None, session_id, scope, cx),
                }
            }
            TranscriptItemContent::Assistant {
                phase: ModelStepContentPhase::Reasoning,
                text,
                ..
            } => self.reasoning_line(&entry.id, text, session_id, scope, cx),
            TranscriptItemContent::Assistant { text, .. } => {
                self.assistant_prose(entry, text, turn_changes, session_id, scope, cx)
            }
            TranscriptItemContent::Block { block, .. }
                if block.format == mobius::protocol::FrontendBlockFormat::Image
                    && distinct_files(block.files.iter().chain(block.content.files()))
                        .nth(1)
                        .is_none() =>
            {
                self.image_card(entry, block, session_id, cx)
            }
            TranscriptItemContent::Block { block, .. }
                if block.format == mobius::protocol::FrontendBlockFormat::Ui =>
            {
                self.ui_document(entry, block, session_id, cx)
            }
            // A watch's event arrives as a report block: the event line, not a report row.
            TranscriptItemContent::Block { block, .. } => {
                match super::source_event::parse(&block.text) {
                    Some(event) => self.source_event_line(&entry.id, &event, scope, cx),
                    None => div()
                        .flex()
                        .flex_col()
                        .gap(space::S)
                        .children(self.file_row(
                            block.files.iter().chain(block.content.files()),
                            session_id,
                            false,
                            (scope, &entry.id, FileRow::Entry),
                            cx,
                        ))
                        .child(self.event_line(entry, session_id, scope, cx))
                        .into_any_element(),
                }
            }
            TranscriptItemContent::Notice {
                tone: level, text, ..
            } if *level == FrontendTone::Error => {
                Notice::new(tone(*level), &**text).into_any_element()
            }
            TranscriptItemContent::Notice { text, .. } => div()
                .flex()
                .items_center()
                .typography(Type::Caption)
                .text_color(self.palette.muted)
                .child(SharedString::from(text))
                .into_any_element(),
            TranscriptItemContent::ForkPoint { parent } => self.fork_point(parent, cx),
        };
        self.with_rail_reveal(content, scope, &entry.id, cx)
    }

    /// The divider between what a fork inherited and its own conversation: "Forked from"
    /// and the parent chat, which it opens.
    pub(super) fn fork_point(&self, parent: &SessionId, cx: &Context<Self>) -> AnyElement {
        let p = self.palette;
        let parent = parent.share();
        let title = self.page_title(&PageTab::Chat(parent.share()));
        let known = self
            .client
            .state
            .sessions
            .iter()
            .any(|s| s.session_id == parent);
        let rule = || hairline(&p).flex_1();
        let name = div()
            .id("fork-point-parent")
            .min_w_0()
            .truncate()
            .text_color(if known { p.accent } else { p.muted })
            .child(if known {
                SharedString::clone(&title)
            } else {
                "another chat".into()
            })
            .when(known, |name| {
                name.cursor_pointer()
                    .hover(gpui::Styled::underline)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_page(PageTab::Chat(parent.share()), window, cx);
                    }))
            });
        div()
            .id("fork-point")
            .role(gpui::accesskit::Role::Group)
            .aria_label(format!("Forked from {title}"))
            .min_h(height::REGULAR)
            .flex()
            .items_center()
            .gap(space::S)
            .typography(Type::Label)
            .text_color(p.muted)
            .child(rule())
            .child(
                div()
                    .min_w_0()
                    .max_w(width::QUOTE)
                    .flex()
                    .items_center()
                    .gap(space::S)
                    .child(
                        icon("hi.gitBranch", &palette(cx))
                            .size(glyph::INLINE)
                            .flex_shrink_0(),
                    )
                    .child(div().flex_shrink_0().child("Forked from"))
                    .child(name),
            )
            .child(rule())
            .into_any_element()
    }

    /// TranscriptRow for the reader: files, a clamped accent bubble and "you".
    pub(super) fn user_bubble(
        &self,
        entry: &TranscriptEntry,
        message: &MessageEvent,
        session_id: Option<&SessionId>,
        scope: &str,
        cx: &Context<Self>,
    ) -> AnyElement {
        let p = self.palette;
        let text = SharedString::from(message.text.clone()); // rules-allow: the bubble owns its text while the transcript keeps the message
        let bubble = div()
            .px(space::L)
            .py(space::S)
            .tile_corners()
            .bg(p.accent_soft)
            .flex()
            .flex_col()
            .gap(space::S)
            .child(self.collapsible_text(
                scope,
                format!("{scope}:{}:more", entry.id),
                SharedString::clone(&text),
                None,
                cx,
            ));
        let (glyph, delivery) = match message.delivery {
            MessageDelivery::Turn => ("hi.userFocus", None),
            MessageDelivery::Steer => ("hi.arrowUpRight01", Some("steer")),
            MessageDelivery::Queue => ("hi.queue01", Some("queued")),
        };
        let row = div()
            .id(SharedString::from(format!("message-{}", entry.id)))
            .role(gpui::accesskit::Role::Article)
            .aria_label(format!("You: {}", message.text))
            .pl(width::BUBBLE_INDENT)
            .flex()
            .flex_col()
            .items_end()
            .gap(space::S)
            .children(
                entry
                    .resumed
                    .then(|| {
                        attribution::divider_timestamp(entry.recorded_at_ms, &chrono::Local::now())
                    })
                    .flatten()
                    .map(|heading| {
                        div()
                            .w_full()
                            .pb(space::L)
                            .flex()
                            .justify_center()
                            .typography(Type::Caption)
                            .text_color(p.muted)
                            .child(heading)
                    }),
            )
            .children(
                message
                    .reply
                    .as_ref()
                    .map(|reply| chat::reply_quote(&p, &reply.text).max_w(width::QUOTE)),
            )
            .children(self.file_row(
                &message.attachments,
                session_id,
                true,
                (scope, &entry.id, FileRow::Entry),
                cx,
            ))
            .when(!message.text.is_empty(), |row| row.child(bubble))
            .child(message_meta(&p, glyph, delivery, entry.recorded_at_ms));
        let reply_text = if message.text.is_empty() {
            let names = message.attachments.iter().map(|file| file.name.as_str());
            names.collect::<Vec<_>>().join(", ").into()
        } else {
            text
        };
        let actions = actions::Message {
            key: format!("{scope}:{}", entry.id).into(),
            text: reply_text,
            target: message.message_target,
            edit: None,
            author: Some(message.author.clone()), // rules-allow: the 'static message menu owns its author
            recorded_at_ms: entry.recorded_at_ms,
            bot: None,
            preview_author: None,
        };
        self.with_message_menu(row, actions, scope.starts_with("chat:"), cx)
    }

    /// Human and peer messages share the measured five-line preview.
    pub(super) fn collapsible_text(
        &self,
        scope: &str,
        key: String,
        text: SharedString,
        expanded_content: Option<AnyElement>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = SharedString::from(key);
        let toggle = SharedString::clone(&id);
        let toggle_scope = scope.to_owned();
        collapsible::CollapsibleText {
            expanded: self.expanded.contains(id.as_ref()),
            id,
            text,
            expanded_content,
            toggle: Rc::new(cx.listener(move |this, _, _, cx| {
                this.stop_following_transcript(&toggle_scope);
                if !this.expanded.remove(toggle.as_ref()) {
                    this.expanded.insert(toggle.to_string()); // rules-allow: the toggle is Fn and the expanded set owns its keys
                }
                cx.notify();
            })),
        }
        .into_any_element()
    }

    /// A session's incoming message: trailing, right ruled, with its own sender below.
    pub(super) fn session_message(
        &self,
        entry: &TranscriptEntry,
        message: &MessageEvent,
        session_id: Option<&SessionId>,
        scope: &str,
        cx: &Context<Self>,
    ) -> AnyElement {
        let p = self.palette;
        let actions = actions::Message {
            key: format!("{scope}:{}", entry.id).into(),
            text: message.text.clone().into(), // rules-allow: the 'static message menu owns its text
            target: entry.message_target().copied(),
            edit: None,
            author: Some(message.author.clone()), // rules-allow: the 'static message menu owns its author
            recorded_at_ms: entry.recorded_at_ms,
            bot: self.entry_bot(entry),
            preview_author: None,
        };
        let row = div()
            .id(SharedString::from(format!("source-{}", entry.id)))
            .role(gpui::accesskit::Role::Article)
            .aria_label(format!("Message from {}", actions.author_name()))
            .ml(width::BUBBLE_INDENT)
            .border_r_2()
            .border_color(p.accent)
            .pr(space::L)
            .flex()
            .flex_col()
            .items_end()
            .gap(space::S)
            .children(
                message
                    .reply
                    .as_ref()
                    .map(|reply| chat::reply_quote(&p, &reply.text)),
            )
            .children(self.file_row(
                &message.attachments,
                session_id,
                true,
                (scope, &entry.id, FileRow::Entry),
                cx,
            ))
            .when(!message.text.is_empty(), |row| {
                row.child(
                    self.collapsible_text(
                        scope,
                        format!("{scope}:{}:more", entry.id),
                        SharedString::clone(&actions.text),
                        Some(
                            self.transcript_markdown(
                                SharedString::clone(&actions.key),
                                SharedString::clone(&actions.text),
                                session_id,
                                cx,
                            )
                            .into_any_element(),
                        ),
                        cx,
                    ),
                )
            })
            .child(self.message_actions(&actions, scope.starts_with("chat:"), cx));
        self.with_message_menu(row, actions, scope.starts_with("chat:"), cx)
    }

    /// Unboxed markdown prose; a finished answer carries its actions and Bot below it.
    pub(super) fn assistant_prose(
        &self,
        entry: &TranscriptEntry,
        text: &str,
        turn_changes: Option<(&TranscriptStore, &TurnChanges)>,
        session_id: Option<&SessionId>,
        scope: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let live = entry.state == mobius_gateway::wire::TranscriptItemState::Streaming;
        let finished = !entry.is_pending() && !text.trim().is_empty();
        let is_commentary = is_commentary_entry(entry);
        let commentary_ts = (is_commentary && finished)
            .then(|| attribution::compact_timestamp_local(entry.recorded_at_ms))
            .flatten();
        let (markdown, text, inline_attached) = self.streaming_transcript_markdown(
            SharedString::from(format!("{scope}:{}", entry.id)),
            entry.generation(),
            text,
            (live, finished, commentary_ts.as_deref()),
            session_id,
            cx,
        );
        let markdown = if live || cx.reduce_motion() {
            markdown.stream_fade(live && !cx.reduce_motion())
        } else {
            markdown
        };
        let preview_author = match self.content.tabs.get(scope).map(|tab| &tab.content) {
            Some(TabContent::Preview { preview, .. }) => Some(Arc::clone(&preview.source.title)),
            _ => None,
        };
        let message = text.map(|text| actions::Message {
            key: format!("{scope}:{}", entry.id).into(),
            text,
            target: entry.message_target().copied(),
            edit: None,
            author: match &entry.content {
                TranscriptItemContent::Message { message } => Some(message.author.clone()), // rules-allow: the 'static message menu owns its author
                _ => None,
            },
            recorded_at_ms: entry.recorded_at_ms,
            bot: preview_author
                .is_none()
                .then(|| self.entry_bot(entry))
                .flatten(),
            preview_author,
        });
        let chat = scope.starts_with("chat:");
        let fallback_ts = commentary_ts.filter(|_| !inline_attached);
        let tertiary = self.palette.muted.opacity(0.72);
        let prose = div()
            .id(SharedString::from(format!("assistant-{}", entry.id)))
            .role(gpui::accesskit::Role::Article)
            .aria_label("Assistant message")
            .w_full()
            .flex()
            .flex_col()
            .gap(space::XS)
            .when(inline_attached, capture_clean_commentary_copy)
            .children(match &entry.content {
                TranscriptItemContent::Message { message } => self.file_row(
                    &message.attachments,
                    session_id,
                    false,
                    (scope, &entry.id, FileRow::Entry),
                    cx,
                ),
                _ => None,
            })
            .child(markdown)
            .children(fallback_ts.map(|ts| {
                div()
                    .typography(Type::Caption)
                    .text_color(tertiary)
                    .child(ts)
            }))
            .children(turn_changes.and_then(|(transcript, changes)| {
                self.turn_diff_card(
                    &format!("{scope}:{}", entry.id),
                    transcript,
                    changes,
                    scope,
                    cx,
                )
            }))
            .children(
                (!is_commentary)
                    .then_some(message.as_ref())
                    .flatten()
                    .map(|message| self.message_actions(message, chat, cx)),
            );
        #[cfg(feature = "snapshot")]
        let prose = prose
            .relative()
            .child(snapshot::probe(format!("selection:{}", entry.id)));
        match message {
            Some(message) => self.with_message_menu(prose, message, chat, cx),
            None => prose.into_any_element(),
        }
    }

    /// The known sender's Bot by exact session ownership; ordinary answers use this chat.
    pub(super) fn entry_bot(&self, entry: &TranscriptEntry) -> Option<(Arc<str>, Hsla, BotShape)> {
        if matches!(
            &entry.content,
            TranscriptItemContent::Message {
                message: MessageEvent {
                    author: MessageAuthor::Source {
                        source: mobius::protocol::MessageSource::Call { .. },
                        ..
                    },
                    ..
                }
            }
        ) {
            return None;
        }
        if let Some((_, session_id)) = entry.session_sender() {
            let bot = self.conversation_bot(session_id).or_else(|| {
                let owner = &self
                    .client
                    .state
                    .session_record(session_id)?
                    .session_context;
                self.client.state.bot(&owner.owner_id)
            })?;
            return Some((
                Arc::clone(&bot.name),
                Accent::from(bot.tint).color(),
                bot.shape,
            ));
        }
        let bot = match &entry.content {
            TranscriptItemContent::Message {
                message:
                    MessageEvent {
                        author: MessageAuthor::Source { .. },
                        ..
                    },
            } => return None,
            _ => self.composer_bot()?,
        };
        Some((
            Arc::clone(&bot.name),
            Accent::from(bot.tint).color(),
            bot.shape,
        ))
    }

    /// TranscriptImageCard: a generated image at up to 320 points on its long side, in its
    /// own shape, with no event line; while it generates, a square placeholder.
    pub(super) fn image_card(
        &self,
        entry: &TranscriptEntry,
        block: &mobius::protocol::FrontendBlock,
        session_id: Option<&SessionId>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let p = self.palette;
        let file = block.files.iter().chain(block.content.files()).next();
        let thumbnail = session_id.and_then(|session_id| {
            file.filter(|file| !self.file_removed(session_id, &file.id))
                .and_then(|file| self.file_thumbnail(session_id, file))
        });
        let image = block.content.0.iter().find_map(|part| match part {
            mobius::protocol::ContentPart::Image { image } => Some((image.width, image.height)),
            _ => None,
        });
        let (width, height) = match (&thumbnail, image) {
            (Some(t), _) if t.width > 0 && t.height > 0 => (t.width.to_f32(), t.height.to_f32()),
            (_, Some((width, height))) if width > 0 && height > 0 => {
                (width.to_f32(), height.to_f32())
            }
            _ => (1., 1.),
        };
        let scale = IMAGE_CARD / width.max(height);
        let size = size(px(width * scale), px(height * scale));
        // The picture once it is here; until then the pulsing field at the picture's size,
        // whether it is still being made or only its thumbnail is on its way.
        let pending = entry.is_pending();
        let card = match file {
            Some(file)
                if session_id.is_some_and(|session| self.file_removed(session, &file.id)) =>
            {
                self.purged_image_card(size)
            }
            Some(file) if thumbnail.is_some() => self.file_button(file, session_id, Some(size), cx),
            Some(_) | None
                if (pending && file.is_none())
                    || session_id.is_some_and(|session| {
                        file.is_some_and(|file| self.thumbnail_pending(session, file))
                    }) =>
            {
                div()
                    .w(size.width)
                    .h(size.height)
                    .relative()
                    .overflow_hidden()
                    .tile_corners()
                    .bg(p.raised)
                    .child(organic::pulse(p.accent, false))
                    .when(pending, |card| {
                        card.child(image_badge("Creating image…", &p))
                    })
                    .into_any_element()
            }
            _ => {
                let label = if block.title.is_empty() {
                    "Image unavailable".to_owned()
                } else {
                    block.title.clone() // rules-allow: the card owns its label while the block keeps its title
                };
                div()
                    .w(size.width)
                    .h(size.height)
                    .tile_corners()
                    .bg(p.control)
                    .border_1()
                    .border_color(p.separator)
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(space::S)
                    .text_color(p.muted)
                    .child(icon("hi.image01", &palette(cx)).size(glyph::ICON))
                    .child(div().typography(Type::Label).child(label))
                    .into_any_element()
            }
        };
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap(space::S)
            .child(card)
            .when(!entry.is_pending() && !block.text.is_empty(), |column| {
                column.child(div().text_color(p.danger_text).child(block.text.clone())) // rules-allow: the element owns its text while the block keeps it
            })
            .into_any_element()
    }

    pub(super) fn purged_image_card(&self, size: Size<Pixels>) -> AnyElement {
        let p = self.palette;
        div()
            .w(size.width)
            .h(size.height)
            .relative()
            .overflow_hidden()
            .tile_corners()
            .bg(p.raised)
            .child(organic::pulse(p.accent, true))
            .child(image_badge("Image purged", &p))
            .into_any_element()
    }

    /// One file card per distinct file; clicking downloads and previews it.
    pub(in crate::ui) fn file_buttons<'a>(
        &self,
        files: impl IntoIterator<Item = &'a SessionFileReference>,
        session_id: Option<&SessionId>,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        distinct_files(files)
            .map(|file| self.file_button(file, session_id, None, cx))
            .collect()
    }

    /// A file's card, `size` or a row tile's, that downloads and previews it on click.
    pub(super) fn file_button(
        &self,
        file: &SessionFileReference,
        session_id: Option<&SessionId>,
        size: Option<Size<Pixels>>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let p = self.palette;
        let removed = session_id.is_some_and(|session| self.file_removed(session, &file.id));
        let enabled = self.client.link.is_ready() && !removed;
        let mention = chat::Mention::ChatFile(file.to_owned());
        let download = file.clone(); // rules-allow: the 'static click handler keeps its own file
        let card = self
            .file_face(file, session_id, removed, size, cx)
            .aria_label(if removed {
                "File purged".into()
            } else {
                format!("Open file {}", file.name)
            })
            .when_some(session_id.filter(|_| enabled), |card, session_id| {
                let session_id = session_id.share();
                card.cursor_pointer()
                    .hover(move |card| card.bg(p.control.blend(p.hover)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.download_file(session_id.share(), download.clone(), cx); // rules-allow: the click handler is Fn and each download owns its file
                    }))
            });
        if removed || session_id.is_none() {
            card.into_any_element()
        } else {
            card.context_menu(Self::file_menu(mention, cx))
                .into_any_element()
        }
    }

    pub(super) fn file_face(
        &self,
        file: &SessionFileReference,
        session_id: Option<&SessionId>,
        removed: bool,
        size: Option<Size<Pixels>>,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let p = self.palette;
        let thumbnail = session_id
            .filter(|_| !removed)
            .and_then(|session| self.file_thumbnail(session, file));
        let size = size.unwrap_or_else(|| chat::tile_size(thumbnail.as_ref()));
        chat::file_card(
            SharedString::from(format!("file-{}", file.id)),
            chat::file_glyph(&file.media_type),
            &file.name,
            || {
                if removed {
                    "File purged".into()
                } else {
                    chat::file_detail(&file.name, file.size).into()
                }
            },
            p.muted,
            thumbnail.as_ref(),
            cx,
        )
        .opacity(if removed { 0.5 } else { 1.0 })
        .w(size.width)
        .h(size.height)
    }
}
/// The id a transcript row's height follows under, for handing it on when rows change.
pub(in crate::ui) fn row_motion_id(scope: &str, row: &str) -> String {
    format!("row:{scope}:{row}")
}

/// The id of the space a removed last row leaves at the list's end while it closes.
pub(in crate::ui) fn tail_slack_id(scope: &str) -> String {
    format!("row:{scope}:\u{0}slack")
}

fn is_commentary_entry(entry: &TranscriptEntry) -> bool {
    match &entry.content {
        TranscriptItemContent::Assistant {
            phase: ModelStepContentPhase::Commentary,
            ..
        } => true,
        TranscriptItemContent::Assistant {
            phase: ModelStepContentPhase::FinalAnswer,
            ..
        } => !entry.terminal,
        _ => false,
    }
}

fn capture_clean_commentary_copy(this: gpui::Stateful<Div>) -> gpui::Stateful<Div> {
    this.capture_action(|_: &gpui_base::input::Copy, window, cx| {
        let selected = gpui_base::TextSelection::selected_text(window, cx);
        if let Some(clean) = super::links::strip_inline_timestamp(selected.trim()) {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(clean.to_owned()));
            cx.stop_propagation();
        }
    })
}

fn image_badge(label: &'static str, p: &Palette) -> Div {
    div()
        .absolute()
        .bottom(space::S)
        .left_0()
        .right_0()
        .flex()
        .justify_center()
        .child(
            div()
                .px(space::S)
                .py(space::XS)
                .pill_corners()
                .bg(p.card)
                .typography(Type::Label)
                .text_color(p.muted)
                .child(label),
        )
}
