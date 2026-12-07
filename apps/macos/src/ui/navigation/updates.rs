//! Manual installation from the promoted, notarized disk image.
use super::*;

const DESKTOP_DMG: &str = if option_env!("MOBIUS_NIGHTLY_DESKTOP").is_some() {
    "https://github.com/citizenhicks/mobius/releases?q=prerelease%3Atrue+%22Nightly+macOS%22"
} else {
    "https://github.com/citizenhicks/mobius/releases/download/mobius-desktop-appcast/mobius-desktop-macos.dmg"
};

actions!(
    mobius_desktop,
    [
        #[derive(Eq)]
        DownloadLatestDesktop
    ]
);

impl Workspace {
    pub(in crate::ui) fn update_actions(root: Div, cx: &Context<Self>) -> Div {
        root.on_action(cx.listener(|_, _: &DownloadLatestDesktop, _, cx| cx.open_url(DESKTOP_DMG)))
    }

    pub(super) fn whats_new_button(&self, cx: &Context<Self>) -> AnyElement {
        let open = self.primary_page() == Some(&PageTab::Settings(SettingsPage::WhatsNew));
        rail_button(
            "whats-new",
            "What’s new",
            icon("hi.info", &palette(cx)),
            open,
            cx,
        )
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_page(PageTab::Settings(SettingsPage::WhatsNew), window, cx);
        }))
        .into_any_element()
    }

    pub(in crate::ui) fn version_row(cx: &Context<Self>) -> Row {
        Row::new("version", "Version")
            .subtitle(format!("v{}", env!("CARGO_PKG_VERSION")))
            .control(
                settings_button("download-latest", "Download Latest Version")
                    .on_click(cx.listener(|_, _, _, cx| cx.open_url(DESKTOP_DMG))),
            )
    }
}
