use super::backdrop::Background;
use super::primitives::FontSet;
use super::theme::{Accent, Appearance, Colors, Palette, TintPalette};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Which per-gateway catalog detail slot a remembered route updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DetailKind {
    Bot,
    Provider,
    Extension,
}

/// Only catalog identifiers survive a gateway switch, never editor contents.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct GatewayDetails {
    pub bot: Option<String>,
    pub provider: Option<String>,
    pub extension: Option<String>,
}

impl GatewayDetails {
    pub fn selection(page: &super::PageTab) -> Option<(DetailKind, &str)> {
        use super::PageTab;
        match page {
            PageTab::Bot(id) => Some((DetailKind::Bot, id.as_ref())),
            PageTab::Provider(id) => Some((DetailKind::Provider, id.as_str())),
            PageTab::Extension(id) => Some((DetailKind::Extension, id.as_str())),
            _ => None,
        }
    }

    pub fn remember(&mut self, kind: DetailKind, id: &str) -> bool {
        let slot = match kind {
            DetailKind::Bot => &mut self.bot,
            DetailKind::Provider => &mut self.provider,
            DetailKind::Extension => &mut self.extension,
        };
        if slot.as_deref() == Some(id) {
            return false;
        }
        *slot = Some(id.to_owned());
        true
    }
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Preferences {
    /// Fresh installs default to Dark; older files without the key keep following macOS.
    #[serde(default = "Appearance::legacy_default")]
    pub appearance: Appearance,
    pub accent: Accent,
    /// The hues the tints take everywhere.
    pub tint_palette: TintPalette,
    pub font_set: FontSet,
    /// How the transcript moves for a message the reader sends.
    pub turn_motion: super::transcript::TurnMotion,
    pub dark_colors: Colors,
    pub light_colors: Colors,
    /// The window background of each appearance.
    pub dark_background: Background,
    pub light_background: Background,
    pub sidebar_visible: bool,
    pub sidebar_width: Option<f32>,
    pub last_details: BTreeMap<String, GatewayDetails>,
    /// The chat last open on each gateway endpoint.
    pub last_sessions: BTreeMap<String, String>,
    /// Unsent composer text by draft key.
    pub drafts: BTreeMap<String, String>,
    /// Names the user gave gateways, by gateway label.
    pub gateway_names: BTreeMap<String, String>,
    /// Keystrokes the user chose, by shortcut id; defaults are not stored.
    pub shortcuts: BTreeMap<String, String>,
    /// One Bot pinned above Chats for each gateway endpoint.
    pub pinned_bots: BTreeMap<String, String>,
    /// Projects pinned in the Chats sidebar, by gateway endpoint.
    pub pinned_projects: BTreeMap<String, BTreeSet<String>>,
    /// Gateways whose Full Access reminder has already been shown.
    pub full_access_notices: BTreeSet<String>,
    /// The session card's section ids, top to bottom, for every chat.
    pub session_card_order: Vec<String>,
    /// Whether the first-run welcome was shown. A file written before the welcome existed
    /// belongs to someone who already knows the app, so a missing key reads as shown.
    #[serde(default = "shown")]
    pub welcome_completed: bool,
}

const fn shown() -> bool {
    true
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            appearance: Appearance::initial_default(),
            accent: Accent::default(),
            tint_palette: TintPalette::default(),
            font_set: FontSet::default(),
            turn_motion: Default::default(),
            dark_colors: Colors::default(),
            light_colors: Colors::default(),
            dark_background: Background::default(),
            light_background: Background::default(),
            sidebar_visible: true,
            sidebar_width: None,
            last_details: BTreeMap::new(),
            last_sessions: BTreeMap::new(),
            drafts: BTreeMap::new(),
            gateway_names: BTreeMap::new(),
            shortcuts: BTreeMap::new(),
            pinned_projects: BTreeMap::new(),
            pinned_bots: BTreeMap::new(),
            full_access_notices: BTreeSet::new(),
            session_card_order: Vec::new(),
            welcome_completed: false,
        }
    }
}

impl Preferences {
    /// The non-empty unsent drafts, as kept across launches.
    pub fn kept_drafts(drafts: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        drafts
            .iter()
            .filter(|(_, text)| !text.trim().is_empty())
            .map(|(key, text)| (key.clone(), text.clone())) // rules-allow: preferences persist their own copy while the workspace keeps editing its drafts
            .collect()
    }

    /// The palette of the appearance on screen, with the chosen fonts installed.
    pub fn palette(&self, cx: &gpui::App) -> Palette {
        let is_dark = self.appearance.is_dark(matches!(
            cx.window_appearance(),
            gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
        ));
        let colors = if is_dark {
            self.dark_colors
        } else {
            self.light_colors
        };
        self.font_set.install();
        self.tint_palette.install();
        Palette::new(is_dark, self.accent, colors)
    }

    pub fn load() -> anyhow::Result<Self> {
        crate::gateway::preferences::load()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selections_are_per_gateway_and_exclude_unsaved_setups() {
        use crate::ui::PageTab;
        let remember = |details: &mut GatewayDetails, page: &PageTab| {
            GatewayDetails::selection(page).is_some_and(|(kind, id)| details.remember(kind, id))
        };
        let mut prefs: Preferences = serde_json::from_str("{}").unwrap();
        let last = prefs.last_details.entry("local".into()).or_default();
        assert!(remember(last, &PageTab::Bot("bot-b".into())));
        assert!(remember(last, &PageTab::Provider("provider-b".into())));
        assert!(remember(last, &PageTab::Extension("ext-b".into())));
        assert!(!remember(last, &PageTab::ProviderDraft("draft".into())));
        assert!(!remember(last, &PageTab::Bot("bot-b".into())));
        let remote = prefs.last_details.entry("remote".into()).or_default();
        assert!(remember(remote, &PageTab::Bot("bot-c".into())));
        let prefs: Preferences =
            serde_json::from_slice(&serde_json::to_vec(&prefs).unwrap()).unwrap();
        let local = &prefs.last_details["local"];
        assert_eq!(local.bot.as_deref(), Some("bot-b"));
        assert_eq!(local.provider.as_deref(), Some("provider-b"));
        assert_eq!(local.extension.as_deref(), Some("ext-b"));
        assert_eq!(prefs.last_details["remote"].bot.as_deref(), Some("bot-c"));
    }

    #[test]
    fn selected_font_pair_persists_without_changing_the_colour_profiles() {
        let value = Preferences {
            font_set: FontSet::Space,
            drafts: BTreeMap::from([("chat".into(), "Unsent draft".into())]),
            dark_colors: Colors {
                background: Some(0x18_18_18),
                ..Default::default()
            },
            light_colors: Colors {
                background: Some(0xfa_fa_fa),
                ..Default::default()
            },
            ..Default::default()
        };
        let decoded: Preferences =
            serde_json::from_slice(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(decoded.font_set, FontSet::Space);
        assert_eq!(decoded.dark_colors, value.dark_colors);
        assert_eq!(decoded.light_colors, value.light_colors);
        let mut unknown = serde_json::to_value(&value).unwrap();
        unknown["font_set"] = "future_font".into();
        let decoded: Preferences = serde_json::from_value(unknown).unwrap();
        assert_eq!(decoded.font_set, FontSet::System);
        assert_eq!(decoded.dark_colors, value.dark_colors);
        assert_eq!(decoded.light_colors, value.light_colors);
        assert_eq!(decoded.drafts, value.drafts);
    }

    #[test]
    fn tint_palette_persists_and_older_files_get_the_default() {
        let value = Preferences {
            tint_palette: TintPalette::Vivid,
            ..Default::default()
        };
        let mut json = serde_json::to_value(&value).unwrap();
        assert_eq!(json["tint_palette"], "vivid");
        let decoded: Preferences = serde_json::from_value(json.clone()).unwrap(); // rules-allow: the value is decoded again below without the key
        assert_eq!(decoded.tint_palette, TintPalette::Vivid);
        json.as_object_mut().unwrap().remove("tint_palette");
        let decoded: Preferences = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.tint_palette, TintPalette::Nord);
    }

    #[test]
    fn only_a_first_launch_owes_the_welcome() {
        assert!(!Preferences::default().welcome_completed);
        let mut json = serde_json::to_value(Preferences::default()).unwrap();
        let fresh: Preferences = serde_json::from_value(json.clone()).unwrap(); // rules-allow: the value is decoded again below without the key
        assert!(!fresh.welcome_completed);
        json.as_object_mut().unwrap().remove("welcome_completed");
        let older: Preferences = serde_json::from_value(json).unwrap();
        assert!(older.welcome_completed);
    }

    #[test]
    fn fresh_installs_default_to_dark_while_older_files_keep_system() {
        assert_eq!(Preferences::default().appearance, Appearance::Dark);
        let mut json = serde_json::to_value(Preferences::default()).unwrap();
        let fresh: Preferences = serde_json::from_value(json.clone()).unwrap(); // rules-allow: the value is decoded again below without the key
        assert_eq!(fresh.appearance, Appearance::Dark);
        json.as_object_mut().unwrap().remove("appearance");
        let older: Preferences = serde_json::from_value(json).unwrap();
        assert_eq!(older.appearance, Appearance::System);
    }

    #[test]
    fn all_non_empty_drafts_survive_a_preferences_roundtrip() {
        let mut preferences = Preferences::default();
        let drafts = (0..60)
            .map(|n| {
                (
                    format!("{n:02}"),
                    if n == 0 {
                        " ".into()
                    } else {
                        format!("draft {n}")
                    },
                )
            })
            .collect();
        preferences.drafts = Preferences::kept_drafts(&drafts);
        let restored: Preferences =
            serde_json::from_slice(&serde_json::to_vec(&preferences).unwrap()).unwrap();
        assert_eq!(restored.drafts.len(), 59);
        assert!(!restored.drafts.contains_key("00"));
        for (key, text) in drafts.iter().filter(|(_, text)| !text.trim().is_empty()) {
            assert_eq!(restored.drafts.get(key), Some(text));
        }
    }
}
