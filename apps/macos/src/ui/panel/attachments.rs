//! One companion tab for the message, with a native file preview for each visited page.

use super::native::NativeView;
use super::toolbar::{document, path_label, spacer, toolbar};
use super::{ContentTab, FileDoc, PageTab, TabContent, TabOwner, Workspace};
use crate::gateway::{PreviewData, PreviewRequest};
use crate::ui::primitives::{EmptyState, Typography as _, palette, toolbar_button};
use gpui::{AnyElement, Context, IntoElement as _, ParentElement as _, SharedString, div};
use gpui_component::Disableable as _;
use mobius::SessionId;
use mobius::protocol::SessionFileReference;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

#[derive(PartialEq, Eq)]
pub(in crate::ui) struct GalleryFile {
    id: Arc<str>,
    name: SharedString,
    size: u64,
    glyph: &'static str,
}

impl From<&SessionFileReference> for GalleryFile {
    fn from(file: &SessionFileReference) -> Self {
        Self {
            id: file.id.as_str().into(),
            name: file.name.as_str().into(),
            size: file.size,
            glyph: crate::ui::chat::file_glyph(&file.media_type),
        }
    }
}

#[derive(Clone)]
enum Page {
    Loading(Arc<str>),
    Ready(FileDoc),
    Failed(String),
}

#[derive(Clone)]
pub(in crate::ui) struct AttachmentGallery {
    session: SessionId,
    files: Arc<[GalleryFile]>,
    directory: Arc<crate::gateway::local::PrivateDir>,
    index: usize,
    pages: BTreeMap<usize, Page>,
}

impl AttachmentGallery {
    pub(super) fn has_preview(&self) -> bool {
        matches!(self.pages.get(&self.index), Some(Page::Ready(_)))
    }

    #[cfg(feature = "snapshot")]
    pub(in crate::ui) fn index(&self) -> usize {
        self.index
    }
}

impl Workspace {
    pub(in crate::ui) fn open_attachment_gallery(
        &mut self,
        id: Arc<str>,
        session: SessionId,
        files: Vec<GalleryFile>,
        cx: &mut Context<Self>,
    ) {
        if self.content.tabs.get(&id).is_some_and(|tab| {
            matches!(&tab.content, TabContent::Attachments(gallery) if gallery.files.as_ref() == files)
        }) {
            self.activate_tab(PageTab::Content(id));
            cx.notify();
            return;
        }
        let Some(directory) = crate::gateway::local::private_dir() else {
            self.report("Unable to create a private preview directory.");
            cx.notify();
            return;
        };
        self.open_content_for(
            TabOwner::of(&self.page_tabs),
            ContentTab {
                id: Arc::clone(&id),
                title: format!("{} attachments", files.len()).into(),
                content: TabContent::Attachments(AttachmentGallery {
                    files: files.into(),
                    session,
                    directory: Arc::new(directory),
                    index: 0,
                    pages: BTreeMap::new(),
                }),
            },
            cx,
        );
        self.select_gallery_page(&id, 0, cx);
    }

    fn gallery_mut(&mut self, id: &str) -> Option<&mut AttachmentGallery> {
        match &mut Rc::make_mut(self.content.tabs.get_mut(id)?).content {
            TabContent::Attachments(gallery) => Some(gallery),
            _ => None,
        }
    }

    fn select_gallery_page(&mut self, id: &str, index: usize, cx: &mut Context<Self>) {
        let Some(gallery) = self.gallery_mut(id) else {
            return;
        };
        let Some(file) = gallery.files.get(index) else {
            return;
        };
        gallery.index = index;
        if !matches!(gallery.pages.get(&index), None | Some(Page::Failed(_))) {
            cx.notify();
            return;
        }
        let request = crate::gateway::request_id();
        let page = PreviewRequest::SessionFile {
            destination: crate::ui::runtime::private_path(gallery.directory.path(), &file.name),
            file_id: Arc::clone(&file.id),
            size: file.size,
        };
        let session = gallery.session.share();
        gallery
            .pages
            .insert(index, Page::Loading(Arc::clone(&request)));
        if let Err(error) = self.send_preview(request, session, page) {
            self.finish_gallery_page(id, index, Err(error), cx);
        }
        cx.notify();
    }

    pub(super) fn pending_gallery_page(
        &self,
        request: &str,
        session: &SessionId,
    ) -> Option<(Arc<str>, usize)> {
        self.content.tabs.iter().find_map(|(id, tab)| {
            let TabContent::Attachments(gallery) = &tab.content else {
                return None;
            };
            if &gallery.session != session {
                return None;
            }
            gallery.pages.iter().find_map(|(index, page)| {
                matches!(page, Page::Loading(pending) if **pending == *request)
                    .then(|| (Arc::clone(id), *index))
            })
        })
    }

    pub(super) fn finish_gallery_page(
        &mut self,
        id: &str,
        index: usize,
        result: Result<PreviewData, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(gallery) = self.gallery_mut(id) else {
            return;
        };
        let Some(file) = gallery.files.get(index) else {
            return;
        };
        let page = match result {
            Ok(PreviewData::SessionFile(path)) => {
                Page::Ready(FileDoc::new(path, SharedString::clone(&file.name)))
            }
            Ok(_) => Page::Failed("Unexpected file preview response.".into()),
            Err(error) => Page::Failed(error),
        };
        gallery.pages.insert(index, page);
        cx.notify();
    }

    pub(super) fn gallery_document(
        id: &Arc<str>,
        gallery: &AttachmentGallery,
        cx: &Context<Self>,
    ) -> AnyElement {
        let index = gallery.index;
        let count = gallery.files.len();
        let Some(file) = gallery.files.get(index) else {
            return div().into_any_element();
        };
        let navigation = |key: &'static str, label, glyph, page: Option<usize>| {
            let button = toolbar_button(key, label, glyph, cx);
            #[cfg(feature = "snapshot")]
            let button = button.child(crate::ui::snapshot::probe(key.into()));
            let id = Arc::clone(id);
            button
                .disabled(page.is_none())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(index) = page {
                        this.select_gallery_page(&id, index, cx);
                    }
                }))
        };
        let mut bar = toolbar()
            .child(path_label(&file.name, file.glyph, cx))
            .child(spacer())
            .child(navigation(
                "previous-file",
                "Previous attachment",
                "hi.arrowLeft",
                index.checked_sub(1),
            ))
            .child(
                div()
                    .transcript_caption(&palette(cx))
                    .child(format!("{} / {count}", index + 1)),
            )
            .child(navigation(
                "next-file",
                "Next attachment",
                "hi.arrowRight",
                (index + 1 < count).then_some(index + 1),
            ));
        let body = match gallery.pages.get(&index) {
            Some(Page::Ready(preview)) => {
                bar = bar.child(Self::file_actions(preview, &file.name, cx));
                Self::native_content(
                    id,
                    NativeView::File(preview.path.to_string_lossy().into_owned()),
                    cx,
                )
            }
            Some(Page::Failed(error)) => {
                bar = bar.child(navigation(
                    "retry-file",
                    "Retry",
                    "hi.refresh03",
                    Some(index),
                ));
                EmptyState::new("hi.fileText", "File unavailable")
                    .detail(SharedString::from(error.as_str()))
                    .into_any_element()
            }
            _ => EmptyState::new("hi.fileText", "Opening file")
                .loading()
                .into_any_element(),
        };
        document(bar, body, cx)
    }
}
