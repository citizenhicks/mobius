pub(super) use crate::frontend::terminal::masked_credential;
use mobius::Result;
use mobius::protocol::{FrontendSetting, FrontendSettingKind, FrontendSettingValue};
use mobius_gateway::wire::{MiddlewareConfig, ProviderAuthKind};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use std::borrow::Cow;

use super::state::{AuthField, MiddlewareRow, Page, Progress, SaveTarget, SetupState};
use super::{
    MIN_INLINE_DESCRIPTION_WIDTH, SAVE_DEFAULT_DESCRIPTION, SAVE_DEFAULT_LABEL, SetupMode,
    UPDATE_BOT_DESCRIPTION, UPDATE_BOT_LABEL,
};
use crate::frontend::layout::{self, VerticalBudget};
use crate::frontend::terminal::{Screen, terminal_text};
use crate::frontend::theme::{
    CHEVRON, PAGE_WIDTH_COMPACT, Role, brand_header, current, key_legend_indented,
};

#[derive(Clone, Copy)]
pub(super) struct AgentLayout {
    pub(super) width: usize,
    pub(super) value_column: usize,
    pub(super) description_column: Option<usize>,
}

pub(super) fn draw(terminal: &mut Screen, state: &SetupState) -> Result<()> {
    terminal.draw(|frame| render(frame, state))?;
    Ok(())
}

pub(super) fn render(frame: &mut ratatui::Frame<'_>, state: &SetupState) {
    const HEADER: usize = 0;
    const SPACER: usize = 1;
    const BODY: usize = 2;
    const FOOTER: usize = 3;

    let theme = current();
    let area = crate::frontend::terminal::page_canvas(frame, PAGE_WIDTH_COMPACT);
    if area.width == 0 || area.height == 0 {
        return;
    }
    if let Some(progress) = &state.progress {
        let mut lines = header(state);
        lines.push(Line::from(""));
        if let Some(page) = login_page(state) {
            lines.push(Line::styled(
                format!("Page {page} of 3"),
                theme.style(Role::Muted),
            ));
            lines.push(Line::from(""));
        }
        render_progress(&mut lines, progress);
        frame.render_widget(
            Paragraph::new(lines)
                .style(theme.style(Role::Canvas))
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }

    let header_lines = header(state);
    let mut footer_lines = Vec::new();
    if let Some(error) = &state.error {
        footer_lines.push(Line::styled(
            format!("  {}", terminal_text(error)),
            theme.style(Role::Error),
        ));
    }
    footer_lines.push(footer_line(state));

    let mut preamble = Vec::new();
    render_editing_preamble(&mut preamble, state, false);
    let mut page_lines = Vec::new();
    render_page(&mut page_lines, state, area.width);
    let full_body_rows = layout::wrapped_line_count(&preamble, area.width)
        .saturating_add(layout::wrapped_line_count(&page_lines, area.width));
    let header_len = layout::line_count(&header_lines);
    let footer_len = layout::line_count(&footer_lines);

    let mut budget = VerticalBudget::<4>::new(area.height);
    // 1. Body always keeps at least one row so the selected option stays visible.
    budget.grant(BODY, 1);
    // 2. Pin header title and footer (error + key hints).
    budget.grant(HEADER, header_len);
    budget.grant(FOOTER, footer_len);
    // 3. Give body up to its measured wrapped height before spending rows on breathing spacers.
    budget.grant(BODY, full_body_rows.saturating_sub(1));
    budget.grant(SPACER, 1);
    budget.fill(BODY);
    let [header_area, _, body_area, footer_area] = budget.split(area);

    if full_body_rows > body_area.height {
        preamble.clear();
        render_editing_preamble(&mut preamble, state, true);
    }
    preamble.append(&mut page_lines);
    let body_lines = preamble;

    if !header_area.is_empty() {
        frame.render_widget(
            Paragraph::new(header_lines).style(theme.style(Role::Canvas)),
            header_area,
        );
    }
    if !body_area.is_empty() {
        let scroll = selection_scroll(&body_lines, body_area);
        let cursor_line = matches!(state.page, Page::Authentication)
            .then(|| {
                let selection = theme.style(Role::Selection);
                body_lines.iter().position(|line| line.style == selection)
            })
            .flatten();
        if let Some(target_line) = cursor_line {
            layout::set_paragraph_line_end_cursor(
                frame,
                body_area,
                &body_lines,
                target_line,
                scroll,
            );
        }
        frame.render_widget(
            Paragraph::new(body_lines)
                .style(theme.style(Role::Canvas))
                .wrap(Wrap { trim: false })
                .scroll((scroll, 0)),
            body_area,
        );
    }
    if !footer_area.is_empty() {
        frame.render_widget(
            Paragraph::new(footer_lines)
                .style(theme.style(Role::Canvas))
                .wrap(Wrap { trim: false }),
            footer_area,
        );
    }
}

pub(in crate::frontend) fn selection_scroll(lines: &[Line<'_>], area: Rect) -> u16 {
    if area.width == 0 || area.height == 0 {
        return 0;
    }
    let selection = current().style(Role::Selection);
    let Some(start) = lines.iter().position(|line| line.style == selection) else {
        return 0;
    };
    let end = lines
        .iter()
        .skip(start)
        .position(|line| line.style != selection)
        .map_or(lines.len(), |length| start + length);
    let selected_end = Paragraph::new(
        lines
            .iter()
            .take(end)
            .map(crate::frontend::terminal::borrow_line)
            .collect::<Vec<_>>(),
    )
    .wrap(Wrap { trim: false })
    .line_count(area.width);
    u16::try_from(selected_end.saturating_sub(usize::from(area.height))).unwrap_or(u16::MAX)
}

pub(super) fn header(state: &SetupState) -> Vec<Line<'static>> {
    vec![brand_header(match state.mode {
        SetupMode::Login => "provider login",
        SetupMode::Bot | SetupMode::BotModel => "Bot setup",
    })]
}

fn render_editing_preamble(lines: &mut Vec<Line<'static>>, state: &SetupState, compact: bool) {
    let theme = current();
    if let Some(page) = login_page(state) {
        lines.push(Line::styled(
            format!("Page {page} of 3"),
            theme.style(Role::Muted),
        ));
    }
    if !compact {
        lines.push(Line::from(""));
    }
    let (title, context) = page_prompt(state);
    lines.push(Line::styled(format!("  {title}"), theme.heading()));
    if !compact || state.discard_armed {
        lines.push(Line::styled(
            format!("  {context}"),
            theme.style(if state.discard_armed {
                Role::Warning
            } else {
                Role::Muted
            }),
        ));
    }
    if !compact {
        lines.push(Line::from(""));
    }
}

pub(super) fn login_page(state: &SetupState) -> Option<u8> {
    (state.mode == SetupMode::Login).then(|| match state.page {
        Page::Provider => 1,
        Page::Authentication => 2,
        Page::Models => 3,
        Page::Agent => unreachable!("agent page is not part of provider login"),
    })
}

pub(super) fn page_prompt(state: &SetupState) -> (&'static str, String) {
    match state.page {
        Page::Provider => (
            "Choose a model provider",
            "Providers are loaded from the connected gateway.".into(),
        ),
        Page::Authentication => (
            "Set up provider access",
            "Credentials are write-only and sent securely to the gateway.".into(),
        ),
        Page::Models if state.mode == SetupMode::BotModel && state.discard_armed => (
            "Models & reasoning",
            "Unsaved changes · Esc again discards them · Ctrl-S applies them".into(),
        ),
        Page::Models if state.mode == SetupMode::BotModel => (
            "Models & reasoning",
            "Choose from all models available on this gateway.".into(),
        ),
        Page::Models => (
            "Models & reasoning",
            "Open a model group to edit its settings and configured models.".into(),
        ),
        Page::Agent if state.discard_armed => (
            "Bot settings",
            "Unsaved changes · Esc again discards them · Ctrl-S applies them".into(),
        ),
        Page::Agent => (
            "Bot settings",
            "Toggle capabilities, adjust settings, and select installed extensions.".into(),
        ),
    }
}

pub(super) fn render_page(lines: &mut Vec<Line<'static>>, state: &SetupState, width: u16) {
    match state.page {
        Page::Provider => render_provider_page(lines, state),
        Page::Authentication => render_authentication_page(lines, state),
        Page::Models => render_models_page(lines, state),
        Page::Agent => render_agent_page(lines, state, width),
    }
}

fn render_provider_page(lines: &mut Vec<Line<'static>>, state: &SetupState) {
    for (index, entry) in state.providers.iter().enumerate() {
        let configured = match &entry.instance {
            Some(instance) if instance.configured => "configured",
            Some(_) => "login required",
            None => "add setup",
        };
        choice(
            lines,
            entry
                .instance
                .as_ref()
                .map_or(&entry.status.label, |instance| &instance.label),
            &format!("{} · {configured}", entry.status.description),
            index == state.provider,
            if index == state.provider {
                "●"
            } else {
                "○"
            },
        );
    }
}

fn render_authentication_page(lines: &mut Vec<Line<'static>>, state: &SetupState) {
    let theme = current();
    let focused = state.auth_field == AuthField::Label;
    lines.push(Line::styled(
        format!(
            "{} Name (optional)  {}",
            if focused { CHEVRON } else { " " },
            terminal_text(&state.label)
        ),
        theme.style(if focused { Role::Selection } else { Role::Text }),
    ));
    lines.push(Line::styled(
        format!(
            "    Shown in model pickers. Empty uses `{}`.",
            state.definition().label
        ),
        theme.style(Role::Muted),
    ));
    lines.push(Line::from(""));

    match state.definition().auth {
        ProviderAuthKind::ApiKey => {
            let focused = state.auth_field == AuthField::Credential;
            lines.push(Line::styled(
                format!(
                    "{} API key  {}",
                    if focused { CHEVRON } else { " " },
                    masked_credential(&state.credential, 32)
                ),
                theme.style(if focused { Role::Selection } else { Role::Text }),
            ));
            lines.push(Line::styled(
                if state.has_matching_credential() {
                    "    Paste a new key, or leave empty to reuse the gateway credential."
                } else {
                    "    Paste a key configured for this gateway endpoint."
                },
                theme.style(Role::Muted),
            ));
        }
        ProviderAuthKind::DeviceCode => {
            lines.push(Line::styled(
                format!(
                    "  Press Enter to start {} device login.",
                    state.definition().label
                ),
                theme.style(Role::Info),
            ));
        }
    }
    {
        let focused = state.auth_field == AuthField::Endpoint;
        lines.push(Line::from(""));
        lines.push(Line::styled(
            format!(
                "{} Base URL  {}",
                if focused { CHEVRON } else { " " },
                terminal_text(&state.endpoint)
            ),
            theme.style(if focused { Role::Selection } else { Role::Text }),
        ));
        lines.push(Line::styled(
            "    Credential storage is bound to this exact endpoint.",
            theme.style(Role::Muted),
        ));
    }
}

fn render_models_page(lines: &mut Vec<Line<'static>>, state: &SetupState) {
    let theme = current();
    if state.mode == SetupMode::Login {
        for (index, group) in state.model_groups().iter().enumerate() {
            let count = state
                .drafts
                .get(&group.kind)
                .map_or(group.models.len(), |d| d.models.len());
            let detail = if group.supported {
                format!("{count} models")
            } else {
                "Unavailable".into()
            };
            choice(lines, &group.label, &detail, state.row == index, "");
        }
        if let Some(detail) = state
            .active_group()
            .and_then(|g| g.test_description.as_deref())
        {
            lines.push(Line::from(terminal_text(detail)));
        }
        if let Some(result) = &state.test_result {
            lines.push(Line::from(result.to_owned()));
        }
        render_apply_actions(lines, state, state.models_action_start(), None);
        return;
    }
    lines.push(Line::styled("  Available models", theme.style(Role::Muted)));
    for (index, (route, _)) in state.bot_model_routes.iter().enumerate() {
        choice(
            lines,
            &route.group,
            route
                .reasoning_effort
                .as_deref()
                .unwrap_or("Default reasoning"),
            state.row == index,
            if state.model == index { "●" } else { "○" },
        );
    }
    lines.push(Line::from(""));
    lines.push(Line::styled(
        "  Hosted web search",
        theme.style(Role::Muted),
    ));
    if let [search] = state.definition().web_search.as_slice() {
        choice(lines, &search.label, &search.description, false, "[fixed]");
    } else {
        let search_start = state.bot_model_routes.len();
        for (index, search) in state.definition().web_search.iter().enumerate() {
            choice(
                lines,
                &search.label,
                &search.description,
                state.row == search_start + index,
                if state.web_search == index {
                    "●"
                } else {
                    "○"
                },
            );
        }
    }
    render_apply_actions(lines, state, state.models_action_start(), None);
}

fn render_agent_page(lines: &mut Vec<Line<'static>>, state: &SetupState, width: u16) {
    let layout = agent_layout(state, usize::from(width));
    for row in 0..state.middleware_row_count() {
        let Some(middleware_row) = state.middleware_row(row) else {
            break;
        };
        match middleware_row {
            MiddlewareRow::Feature(feature_index) => {
                let Some(feature) = state.features.get(feature_index) else {
                    continue;
                };
                let disabled_by = state.disabled_by(&feature.id);
                let description: Cow<'_, str> = disabled_by.map_or_else(
                    || Cow::Borrowed(feature.description.as_str()),
                    |label| format!("Unavailable while {label} is selected.").into(),
                );
                let disclosure = if !state.feature_has_children(feature_index) {
                    ""
                } else if state.expanded_features.contains(&feature_index) {
                    " ▾"
                } else {
                    " ▸"
                };
                agent_choice(
                    lines,
                    &format!("{}{disclosure}", feature.label),
                    &description,
                    state.row == row,
                    if feature.required || state.middleware.enabled(&feature.id) {
                        "[x]"
                    } else if disabled_by.is_some() {
                        "[-]"
                    } else {
                        "[ ]"
                    },
                    Nesting::Top,
                    layout,
                );
            }
            MiddlewareRow::Setting { feature, setting } => {
                let Some(feature) = state.features.get(feature) else {
                    continue;
                };
                let Some(setting) = feature.settings.get(setting) else {
                    continue;
                };
                let (value, role) =
                    middleware_setting_value(&state.middleware, &feature.id, setting);
                setting_choice(
                    lines,
                    &setting.label,
                    &value,
                    role,
                    &setting.description,
                    state.row == row,
                    layout,
                );
            }
            MiddlewareRow::Extension { extension, .. } => {
                let Some(extension) = state.available_extensions.get(extension) else {
                    continue;
                };
                let version = extension
                    .version
                    .as_deref()
                    .map_or(String::new(), |version| format!(" · {version}"));
                let hooks = if !extension.hooks.is_empty() && !extension.hooks_trusted {
                    " · hooks disabled until trusted"
                } else {
                    ""
                };
                agent_choice(
                    lines,
                    &extension.name,
                    &format!(
                        "{}{}{} · {}",
                        extension.kind.as_str(),
                        version,
                        hooks,
                        extension.description
                    ),
                    state.row == row,
                    if state.selected_extensions.contains(&*extension.id) {
                        "[x]"
                    } else {
                        "[ ]"
                    },
                    Nesting::Nested,
                    layout,
                );
            }
        }
    }
    render_apply_actions(lines, state, state.agent_action_start(), Some(layout));
}

pub(super) fn agent_layout(state: &SetupState, width: usize) -> AgentLayout {
    let value_column = state
        .features
        .iter()
        .flat_map(|feature| &feature.settings)
        .map(|setting| 8 + display_width(&terminal_text(&setting.label)) + 2)
        .max()
        .unwrap_or(8);
    let setting_end = state
        .features
        .iter()
        .flat_map(|feature| {
            feature.settings.iter().map(|setting| {
                let (value, _) = middleware_setting_value(&state.middleware, &feature.id, setting);
                value_column + display_width(&format!("‹ {} ›", terminal_text(&value)))
            })
        })
        .max()
        .unwrap_or(0);
    let feature_end = state
        .features
        .iter()
        .map(|feature| 6 + display_width(&terminal_text(&feature.label)))
        .max()
        .unwrap_or(0);
    let extension_end = state
        .available_extensions
        .iter()
        .map(|extension| 10 + display_width(&terminal_text(&extension.name)))
        .max()
        .unwrap_or(0);
    let action_end = 6 + display_width(if state.save_to == SaveTarget::Template {
        SAVE_DEFAULT_LABEL
    } else {
        UPDATE_BOT_LABEL
    });
    let description_column = setting_end
        .max(feature_end)
        .max(extension_end)
        .max(action_end)
        + 2;

    AgentLayout {
        width,
        value_column,
        description_column: (description_column + MIN_INLINE_DESCRIPTION_WIDTH <= width)
            .then_some(description_column),
    }
}

pub(super) fn middleware_setting_value<'a>(
    config: &'a MiddlewareConfig,
    middleware: &str,
    setting: &'a FrontendSetting,
) -> (Cow<'a, str>, Role) {
    setting_value(setting, config.setting(middleware, &setting.id))
}

pub(in crate::frontend) fn setting_value<'a>(
    setting: &'a FrontendSetting,
    current_value: Option<&'a FrontendSettingValue>,
) -> (Cow<'a, str>, Role) {
    match (&setting.kind, current_value) {
        (FrontendSettingKind::Integer { .. }, Some(FrontendSettingValue::Integer(value))) => {
            (value.to_string().into(), Role::Accent)
        }
        (
            FrontendSettingKind::Select { options, .. },
            Some(FrontendSettingValue::String(value)),
        ) => (
            options
                .iter()
                .find(|option| *option.value == **value)
                .map_or(value.as_str(), |option| option.label.as_ref())
                .into(),
            Role::Accent,
        ),
        (FrontendSettingKind::Text { .. }, Some(FrontendSettingValue::String(value))) => {
            (value.as_str().into(), Role::Accent)
        }
        (FrontendSettingKind::Select { unset_label, .. }, None) => (
            unset_label.as_deref().unwrap_or("Not selected").into(),
            Role::Info,
        ),
        _ => ("Invalid value".into(), Role::Error),
    }
}

pub(super) fn setting_choice(
    lines: &mut Vec<Line<'static>>,
    label: &str,
    value: &str,
    value_role: Role,
    description: &str,
    focused: bool,
    layout: AgentLayout,
) {
    let theme = current();
    let row_role = if focused { Role::Selection } else { Role::Text };
    let value_role = if focused { Role::Selection } else { value_role };
    let mut label = format!(
        "{} {:3}   {}",
        if focused { CHEVRON } else { " " },
        "",
        terminal_text(label)
    );
    label.push_str(&" ".repeat(layout.value_column.saturating_sub(display_width(&label))));
    push_described_row(
        lines,
        vec![
            Span::styled(label, theme.style(row_role)),
            Span::styled(
                format!("‹ {} ›", terminal_text(value)),
                theme.style(value_role),
            ),
        ],
        description,
        focused,
        layout,
    );
}

/// A checkbox or action row; a nested row is an extension under its feature.
pub(super) fn agent_choice(
    lines: &mut Vec<Line<'static>>,
    label: &str,
    description: &str,
    focused: bool,
    marker: &str,
    nesting: Nesting,
    layout: AgentLayout,
) {
    let role = if focused { Role::Selection } else { Role::Text };
    let indent = match nesting {
        Nesting::Top => "",
        Nesting::Nested => "    ",
    };
    push_described_row(
        lines,
        vec![Span::styled(
            format!(
                "{}{indent} {:3} {}",
                if focused { CHEVRON } else { " " },
                marker,
                terminal_text(label)
            ),
            current().style(role),
        )],
        description,
        focused,
        layout,
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Nesting {
    Top,
    Nested,
}

pub(super) fn push_described_row(
    lines: &mut Vec<Line<'static>>,
    mut content: Vec<Span<'static>>,
    description: &str,
    focused: bool,
    layout: AgentLayout,
) {
    let theme = current();
    let row_style = theme.style(if focused { Role::Selection } else { Role::Text });
    let description_style = if focused {
        theme.selection_bar_muted()
    } else {
        theme.style(Role::Muted)
    };
    let content_width = content.iter().map(Span::width).sum::<usize>();

    if let Some(column) = layout
        .description_column
        .filter(|column| *column >= content_width)
    {
        let mut wrapped = wrap_description(description, layout.width - column).into_iter();
        content.push(Span::styled(
            format!(
                "{}{}",
                " ".repeat(column - content_width),
                wrapped.next().unwrap_or_default()
            ),
            description_style,
        ));
        lines.push(Line::from(content).style(row_style));
        lines.extend(wrapped.map(|line| {
            Line::from(Span::styled(
                format!("{}{}", " ".repeat(column), line),
                description_style,
            ))
            .style(row_style)
        }));
        return;
    }

    lines.push(Line::from(content).style(row_style));
    let column = 6.min(layout.width.saturating_sub(1));
    lines.extend(
        wrap_description(description, layout.width.saturating_sub(column))
            .into_iter()
            .map(|line| {
                Line::from(Span::styled(
                    format!("{}{}", " ".repeat(column), line),
                    description_style,
                ))
                .style(row_style)
            }),
    );
}

pub(super) fn wrap_description(value: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![terminal_text(value)];
    }
    let value = terminal_text(value);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;

    for word in value.split_whitespace() {
        let word_width = display_width(word);
        if current_width > 0 && current_width + 1 + word_width <= width {
            current.push(' ');
            current.push_str(word);
            current_width += 1 + word_width;
            continue;
        }
        if current_width > 0 {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
        for character in word.chars() {
            let character_width = display_width(&character.to_string());
            if current_width > 0 && current_width + character_width > width {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            current.push(character);
            current_width += character_width;
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

pub(super) fn display_width(value: &str) -> usize {
    Span::raw(value).width()
}

pub(super) fn render_apply_actions(
    lines: &mut Vec<Line<'static>>,
    state: &SetupState,
    start: usize,
    layout: Option<AgentLayout>,
) {
    lines.push(Line::from(""));
    if state.save_to == SaveTarget::Template {
        apply_choice(
            lines,
            if state.start_chat {
                "Save and start chatting"
            } else {
                SAVE_DEFAULT_LABEL
            },
            if state.start_chat {
                "Use these settings for your first chat"
            } else {
                SAVE_DEFAULT_DESCRIPTION
            },
            state.row == start,
            layout,
        );
        return;
    }
    apply_choice(
        lines,
        UPDATE_BOT_LABEL,
        UPDATE_BOT_DESCRIPTION,
        state.row == start,
        layout,
    );
}

pub(super) fn apply_choice(
    lines: &mut Vec<Line<'static>>,
    label: &str,
    description: &str,
    focused: bool,
    layout: Option<AgentLayout>,
) {
    if let Some(layout) = layout {
        agent_choice(
            lines,
            label,
            description,
            focused,
            "→",
            Nesting::Top,
            layout,
        );
    } else {
        choice(lines, label, description, focused, "→");
    }
}

pub(in crate::frontend) fn choice(
    lines: &mut Vec<Line<'static>>,
    label: &str,
    description: &str,
    focused: bool,
    marker: &str,
) {
    let theme = current();
    let role = if focused { Role::Selection } else { Role::Text };
    lines.push(
        Line::from(vec![
            Span::styled(
                format!(
                    "{} {:3} {}  ",
                    if focused { CHEVRON } else { " " },
                    marker,
                    terminal_text(label)
                ),
                theme.style(role),
            ),
            Span::styled(
                terminal_text(description),
                if focused {
                    theme.selection_bar_muted()
                } else {
                    theme.style(Role::Muted)
                },
            ),
        ])
        .style(theme.style(role)),
    );
}

pub(super) fn footer_line(state: &SetupState) -> Line<'static> {
    if state.remove_confirmation.is_some() {
        return Line::styled(
            "  Remove selected provider? · y confirm · n cancel",
            current().style(Role::Warning),
        );
    }
    match state.page {
        Page::Provider if state.instance().is_some() => key_legend_indented(&[
            ("↑↓", "select"),
            ("enter", "edit"),
            ("x", "remove"),
            ("esc", "cancel"),
        ]),
        Page::Provider => {
            key_legend_indented(&[("↑↓", "select"), ("enter", "add"), ("esc", "cancel")])
        }
        Page::Authentication => key_legend_indented(&[
            ("type/paste", "edit"),
            ("tab", "switch field"),
            ("enter", "continue"),
            ("esc", "back"),
        ]),
        Page::Models if state.mode == SetupMode::BotModel => key_legend_indented(&[
            ("↑↓", "move"),
            ("space", "select"),
            ("enter", "activate"),
            ("ctrl+s", "apply"),
            ("esc", "cancel"),
        ]),
        Page::Models => key_legend_indented(&[
            ("↑↓", "move"),
            ("enter", "open/apply"),
            ("t", "test group"),
            ("esc", "back"),
        ]),
        Page::Agent => key_legend_indented(&[
            ("↑↓", "move"),
            ("space", "change"),
            ("←→", "adjust"),
            ("enter", "open/apply"),
            ("ctrl+s", "apply"),
            ("esc", "cancel"),
        ]),
    }
}

pub(super) fn render_progress(lines: &mut Vec<Line<'static>>, progress: &Progress) {
    let theme = current();
    lines.push(Line::styled(
        format!("  {}", progress.title),
        theme.heading(),
    ));
    lines.push(Line::styled(
        format!("  {}", terminal_text(&progress.detail)),
        theme.style(Role::Muted),
    ));
    if let Some((verification_url, user_code)) = &progress.verification {
        lines.push(Line::from(""));
        lines.push(Line::styled(
            format!("  {}", terminal_text(verification_url)),
            theme.style(Role::Info),
        ));
        lines.push(Line::styled(
            format!("  Code: {}", terminal_text(user_code)),
            theme.subheading(),
        ));
    }
    lines.push(Line::from(""));
    lines.push(Line::styled(
        if progress.verification.is_some() {
            "  waiting for the gateway… · esc leave setup; code may remain active"
        } else {
            "  waiting for the gateway…"
        },
        theme.style(Role::Muted),
    ));
}
