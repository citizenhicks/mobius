//! A message’s first three file faces form the cover of its attachment gallery.

use super::disclosure::row_files;
use crate::ui::chat;
use crate::ui::panel::GalleryFile;
use crate::ui::primitives::{Typography as _, space};
use crate::ui::{TabContent, Workspace};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, IntoElement as _, ParentElement as _, SharedString, Styled as _,
    Transformation, div, radians, svg,
};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use mobius::SessionId;
use mobius::protocol::SessionFileReference;
use mobius_gateway::wire::TranscriptItemContent;

pub(super) fn distinct_files<'a>(
    files: impl IntoIterator<Item = &'a SessionFileReference>,
) -> impl Iterator<Item = &'a SessionFileReference> {
    let mut seen = std::collections::BTreeSet::new();
    files
        .into_iter()
        .filter(move |file| seen.insert(file.id.as_str()))
}

#[derive(Clone, Copy)]
pub(super) enum FileRow {
    Entry,
    Group,
    Pending,
}

impl Workspace {
    pub(super) fn file_row<'a>(
        &self,
        files: impl IntoIterator<Item = &'a SessionFileReference>,
        session: Option<&SessionId>,
        trailing: bool,
        (scope, row, source): (&str, &str, FileRow),
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let mut files = files.into_iter();
        let first = files.next()?;
        let content = if let Some(second) = files.find(|file| file.id != first.id) {
            let files: Vec<_> = distinct_files([first, second].into_iter().chain(files)).collect();
            let session = session.map(SessionId::share);
            let scope = scope.to_owned();
            let cover = self.stack_cover(row, &files, session.as_ref(), cx);
            let row = row.to_owned();
            #[cfg(feature = "snapshot")]
            let cover = cover.child(crate::ui::snapshot::probe(format!("stack:{row}")));
            cover
                .disabled(session.is_none())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(session) = &session {
                        let id = format!("attachments:{session}:{scope}:{row}").into();
                        let files = this.gallery_files(session, &scope, &row, source);
                        if !files.is_empty() {
                            this.open_attachment_gallery(id, session.share(), files, cx);
                        }
                    }
                }))
                .into_any_element()
        } else {
            self.file_button(first, session, None, cx)
        };
        Some(
            div()
                .w_full()
                .flex()
                .when(trailing, gpui::Styled::justify_end)
                .child(content)
                .into_any_element(),
        )
    }

    /// Resolve the clicked row in its own chat or document. Redraws only borrow file metadata.
    fn gallery_files(
        &self,
        session: &SessionId,
        scope: &str,
        row: &str,
        source: FileRow,
    ) -> Vec<GalleryFile> {
        let selected = self.client.state.selected_session_id.as_ref() == Some(session);
        if let FileRow::Pending = source {
            if !selected {
                return Vec::new();
            }
            return self
                .pending_messages()
                .into_iter()
                .find(|(id, _)| *id == row)
                .map_or_else(Vec::new, |(_, message)| gallery_files(&message.files));
        }
        let transcript = match self.content.tabs.get(scope).map(|tab| &tab.content) {
            Some(TabContent::Preview { preview, .. }) => &preview.transcript,
            Some(TabContent::Routine(doc)) => &doc.transcript,
            _ if selected && scope.strip_prefix("chat:") == Some(session.as_str()) => {
                &self.client.state.transcript
            }
            _ => return Vec::new(),
        };
        if let FileRow::Group = source {
            return transcript
                .row(row)
                .map_or_else(Vec::new, |row| gallery_files(row_files(transcript, row)));
        }
        match transcript.item(row).map(|entry| &entry.content) {
            Some(TranscriptItemContent::Message { message }) => gallery_files(&message.attachments),
            Some(TranscriptItemContent::Block { block, .. }) => {
                gallery_files(block.files.iter().chain(block.content.files()))
            }
            _ => Vec::new(),
        }
    }

    fn stack_cover(
        &self,
        row: &str,
        files: &[&SessionFileReference],
        session: Option<&SessionId>,
        cx: &Context<Self>,
    ) -> Button {
        let size = chat::tile_size(None);
        let label = format!("{} attachments", files.len());
        let back = |angle, offset, color| {
            svg()
                .absolute()
                .left(offset)
                .top(space::S)
                .w(size.width)
                .h(size.height)
                .path("icons/attachment.sheet.svg")
                .text_color(color)
                .with_transformation(Transformation::rotate(radians(angle)))
        };
        let fan = div()
            .relative()
            .w(size.width + space::L * 3.)
            .h(size.height + space::L * 2.)
            .children(files.iter().take(3).enumerate().rev().map(|(depth, file)| {
                let (x, y, angle, color) = match depth {
                    0 => (space::L * 2., space::L, 0., self.palette.control),
                    1 => (space::L, space::S, -0.09, self.palette.muted),
                    _ => (space::S, space::XS, -0.18, self.palette.separator),
                };
                let removed = session.is_some_and(|session| self.file_removed(session, &file.id));
                div()
                    .absolute()
                    .inset_0()
                    .when(depth > 0, |layer| layer.child(back(angle, x, color)))
                    .child(
                        div().absolute().left(x).top(y).child(
                            self.file_face(file, session, removed, Some(size), cx)
                                .bg(self.palette.canvas),
                        ),
                    )
            }));
        Button::new(SharedString::from(format!("browse-attachments:{row}")))
            .ghost()
            .p_0()
            .h_auto()
            .accessibility_label(&label)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(fan)
                    .child(div().transcript_caption(&self.palette).child(label)),
            )
    }
}

fn gallery_files<'a>(
    files: impl IntoIterator<Item = &'a SessionFileReference>,
) -> Vec<GalleryFile> {
    distinct_files(files).map(GalleryFile::from).collect()
}
