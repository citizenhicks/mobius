//! The new-tab launcher: tools, this chat's transcripts and its files.

use super::{
    AnyElement, Card, CardDetail, CardGrid, ContentTab, Context, Div, FluentBuilder,
    InteractiveElement, IntoElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, TabContent, TerminalDoc, Workspace, desktop, div, document, heading, preview_glyph,
    space,
};
use mobius_gateway::wire::GitDiffScope;
use std::rc::Rc;

impl Workspace {
    /// A new tab: the tools and this chat's transcripts, to open one in its place.
    pub(in crate::ui) fn open_launcher(&mut self, cx: &mut Context<Self>) {
        self.load_chat_sources();
        self.open_content(
            ContentTab {
                id: format!("launcher:{}", crate::gateway::request_id()).into(),
                title: "New tab".into(),
                content: TabContent::Launcher,
            },
            cx,
        );
    }

    pub(super) fn launcher_document(&self, cx: &Context<Self>) -> AnyElement {
        document(None, self.launcher(cx), cx)
    }

    /// The New tab body (Codex img 7): tools, then this chat's transcripts.
    fn launcher(&self, cx: &Context<Self>) -> AnyElement {
        let files = self.chat_files_section(cx);
        let tools = self.launcher_tools(cx);
        let session = self.client.state.selected_session_id.as_ref();
        let transcripts = self.client.state.previews.values().filter_map(|preview| {
            let (session, preview) = (session?.share(), Rc::clone(preview));
            let glyph = preview_glyph(preview.source.symbol.as_ref());
            Some(
                Card::new(
                    SharedString::from(format!("launch-preview:{}", preview.source.id)),
                    preview.source.title.to_string(),
                    glyph,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_preview_tab(&session, Rc::clone(&preview), cx);
                })),
            )
        });
        let transcripts: Vec<_> = transcripts.collect();
        div()
            .id("launcher")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(space::L)
            .flex()
            .flex_col()
            .gap(space::S)
            .child(heading("Tools"))
            .child(CardGrid::paired(tools))
            .when(!transcripts.is_empty(), |body| {
                body.child(div().pt(space::L).child(heading("Transcripts")))
                    .child(CardGrid::paired(transcripts))
            })
            .children(files)
            .into_any_element()
    }

    fn launcher_tools(&self, cx: &Context<Self>) -> Vec<Card> {
        let workspace =
            self.active_session_ready() && self.client.state.workspace_session_id().is_some();
        let unavailable = (!workspace).then_some("This conversation has no project workspace");
        let tool = |id, title, glyph, reason: Option<&'static str>| {
            Card::new(id, title, glyph)
                .disabled(reason.is_some())
                .when_some(reason, |card, why| {
                    card.detail(CardDetail::Subtext(why.into()))
                })
        };
        vec![
            tool("launch-files", "Files", "hi.folder", unavailable)
                .on_click(cx.listener(|this, _, _, cx| this.open_workspace_files(cx))),
            tool("launch-changes", "Changes", "hi.plusMinus02", unavailable).on_click(
                cx.listener(|this, _, _, cx| this.open_git_diff(GitDiffScope::Unstaged, cx)),
            ),
            tool(
                "launch-terminal",
                "Terminal",
                TerminalDoc::GLYPH,
                self.terminal_availability().err(),
            )
            .on_click(cx.listener(|this, _, window, cx| this.open_terminal(window, cx))),
            Card::new("launch-open", "Open local file…", "hi.folderOpen")
                .on_click(cx.listener(|this, _, window, cx| this.choose_file(window, cx))),
            Card::new("launch-computer", self.computer_title(), desktop::GLYPH)
                .disabled(!self.computer_available())
                .on_click(cx.listener(|this, _, window, cx| this.open_computer(window, cx))),
        ]
    }

    /// What was sent to the Bot and what it sent back: a click opens one, a right click
    /// adds it to the message.
    fn chat_files_section(&self, cx: &Context<Self>) -> Option<Div> {
        let session = self.client.state.selected_session_id.as_ref()?;
        let chat_files = self.chat_files();
        let files = self.file_buttons(
            chat_files.into_iter().map(|(file, _)| file),
            Some(session),
            cx,
        );
        (!files.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(space::S)
                .pt(space::L)
                .child(heading("Chat files"))
                .child(div().flex().flex_wrap().gap(space::S).children(files))
        })
    }
}
