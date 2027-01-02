//! Hugeicons glyph lookup (R4).

use crate::ui::theme::Palette;
use gpui::{App, Radians, SharedString, Styled};
use gpui_component::Icon;
use mobius::protocol::FrontendSymbol;
use std::f32::consts::FRAC_PI_2;

/// The asset path of the glyph named `name`.
pub(super) fn glyph_path(name: &str) -> String {
    format!("icons/{name}.svg")
}

/// thinkingsand's mark: what a turn shows while the bot thinks.
pub const THINKING: &str = "thinkingsand.mark";

/// thinkingsand's moon colour: Heather Dusk on dark, Heather Paper on light.
pub(super) const fn thinking_rgb(dark: bool) -> u32 {
    if dark { 0xfc_fc_fc } else { 0x50_40_66 }
}

/// An SVG glyph using the appearance's monochrome ink (or thinkingsand's moon colour).
#[must_use]
pub fn icon(name: &str, palette: &Palette) -> Icon {
    let ink = if name == THINKING {
        gpui::rgb(thinking_rgb(palette.is_dark())).into()
    } else {
        palette.icon_ink()
    };
    Icon::empty()
        .path(SharedString::from(glyph_path(name)))
        .text_color(ink)
}

pub fn back_icon(cx: &App) -> Icon {
    icon("hi.arrowUp", cx.global::<Palette>()).rotate(Radians(-FRAC_PI_2))
}

pub fn forward_icon(cx: &App) -> Icon {
    icon("hi.arrowUp", cx.global::<Palette>()).rotate(Radians(FRAC_PI_2))
}

/// A glyph by asset name, or an already transformed icon.
pub trait IntoGlyph {
    fn into_glyph(self, cx: &App) -> Icon;
}

impl IntoGlyph for &str {
    fn into_glyph(self, cx: &App) -> Icon {
        icon(self, cx.global::<Palette>())
    }
}

impl IntoGlyph for Icon {
    fn into_glyph(self, cx: &App) -> Icon {
        self.text_color(cx.global::<Palette>().icon_ink())
    }
}

/// The filled twin a rail shows for a selected glyph, or the glyph itself.
pub fn filled_glyph(glyph: &'static str) -> &'static str {
    const FILLED: &[(&str, &str)] = &[
        ("hi.stickyNote02", "hi.stickyNote02.fill"),
        ("hi.squaresFour", "hi.squaresFour.fill"),
        ("hi.bell", "hi.bell.fill"),
        ("hi.gear", "hi.gear.fill"),
        ("hi.note01", "hi.note01.fill"),
    ];
    FILLED
        .iter()
        .find_map(|&(outline, filled)| (outline == glyph).then_some(filled))
        .unwrap_or(glyph)
}

pub fn symbol_icon_or(symbol: Option<&FrontendSymbol>, fallback: &'static str) -> &'static str {
    known_symbol_icon(symbol).unwrap_or(fallback)
}

/// A transcript preview's glyph: its own symbol, or the Bot face of a subagent's
/// transcript, the only preview the gateway sends without one.
pub fn preview_glyph(symbol: Option<&FrontendSymbol>) -> &'static str {
    symbol_icon_or(symbol, "bot.face")
}

/// The glyph for a known gateway symbol. Beside a label an unknown symbol is dropped
/// rather than drawn as a placeholder (MobiusSymbol.knownGlyph).
pub fn known_symbol_icon(symbol: Option<&FrontendSymbol>) -> Option<&'static str> {
    const SYMBOLS: &[(&str, &str)] = &[
        ("ai_search_lines", "hi.aiSearchLines"),
        ("ai_mic", "hi.aiMic"),
        ("ai_image_01", "hi.aiImage01"),
        ("ai_speech", "hi.aiSpeech"),
        ("split", "hi.split"),
        ("settings_01", "hi.gear"),
        ("a2agent", "provider.a2agent"),
        ("aiapi_network", "provider.aiapiNetwork"),
        ("aimlapi", "provider.aimlapi"),
        ("atlascloud", "provider.atlasCloud"),
        ("grok", "provider.grok"),
        ("infer", "provider.infer"),
        ("litellm", "provider.litellm"),
        ("martllm", "provider.martllm"),
        ("tinker", "provider.tinker"),
        ("trustedrouter", "provider.trustedrouter"),
        ("agent", "bot.face"),
        ("brain", "hi.stickyNote02"),
        ("branch", "hi.gitBranch"),
        ("chat", "hi.chatCircle"),
        ("github", "hi.github"),
        ("mail_02", "hi.mail02"),
        ("webhook", "hi.webhook"),
        ("chat_gpt", "hi.chatGpt"),
        ("claude", "hi.claude"),
        ("deepseek", "hi.deepseek"),
        ("delete", "hi.trash"),
        ("edit", "hi.pencilSimple"),
        ("kimi", "hi.kimiAi"),
        ("mistral", "hi.mistral"),
        ("image", "hi.image01"),
        ("phone", "hi.smartPhone01"),
        ("moon", "hi.moon"),
        ("open_router", "provider.openRouter"),
        ("plus", "hi.plus"),
        ("progress", "hi.arrowClockwise"),
        ("promote", "hi.arrowCircleUp"),
        ("queue", "hi.queue01"),
        ("route", "hi.path"),
        ("settings", "hi.slidersHorizontal"),
        ("search", "hi.magnifyingGlass"),
        ("shield", "hi.shield02"),
        ("shield_alert", "hi.shieldAlert"),
        ("shield_check", "hi.shieldCheck"),
        ("question", "hi.userQuestion01"),
        ("shield_off", "hi.shieldOff"),
        ("sparkle", "hi.sparkle"),
        ("stop", "hi.stopFill"),
        ("storage", "hi.hardDrives"),
        ("steer", "hi.arrowUpRight01"),
        ("task", "hi.checkCircle"),
        ("terminal", "hi.squareTerminal"),
        ("voice", "hi.audioWave01"),
        ("capability", "hi.squaresFour"),
        ("clock", "hi.hangingClock"),
        ("collapse", "hi.collapse"),
        ("dashboard_square_02", "hi.dashboardSquare02"),
        ("document", "hi.doc"),
        ("file_download", "hi.fileDownload"),
        ("file_upload", "hi.fileUpload"),
        ("message_square_text", "hi.messageSquareText"),
        ("microphone", "hi.mic01"),
        ("note", "hi.note01"),
        ("pointer_click", "hi.mousePointerClick"),
        ("repair", "hi.repair"),
        ("user_group", "hi.user-group-02"),
    ];
    let name = symbol?.as_str();
    SYMBOLS
        .iter()
        .find(|(token, _)| *token == name)
        .map(|(_, icon)| *icon)
}
