use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) use mobius::backend::sandbox::is_running_commands_widget as is_background_jobs;
use mobius::protocol::{
    FrontendActionListItem, FrontendContribution, FrontendWidget, FrontendWidgetContent, Op,
    SessionFileReference,
};
use mobius::{Error, Result};
use mobius_gateway::wire::GitDiffScope;

use super::setup::SetupMode;
use super::terminal::{CONTRIBUTED_WIDGET_BYTES, bounded_widget};

const COMMAND_PREFIX: char = '/';
const WORKSPACE_REFERENCE_TRIGGER: char = '@';
const MAX_MATCHES: usize = 8;

pub(super) type KeyedWidgets = Vec<(Arc<str>, Arc<FrontendWidget>)>;

/// The active count and ordered command rows from one session widget update.
#[derive(Default)]
pub(super) struct BackgroundJobs<'a> {
    pub(super) running: usize,
    pub(super) items: &'a [FrontendActionListItem],
}

pub(super) fn background_jobs(widgets: &[(Arc<str>, Arc<FrontendWidget>)]) -> BackgroundJobs<'_> {
    widgets
        .iter()
        .find_map(|(owner, widget)| {
            if !is_background_jobs(owner, widget) {
                return None;
            }
            let FrontendWidgetContent::ActionList { items, .. } = widget.content.as_ref()?;
            Some(BackgroundJobs {
                running: widget.count?,
                items,
            })
        })
        .unwrap_or_default()
}

pub(crate) struct UiCatalog {
    commands: Vec<UiCommand>,
    references: Vec<UiReference>,
    reference_triggers: Vec<char>,
    widgets: KeyedWidgets,
    workspace: Option<PathBuf>,
    workspace_references: Vec<UiReference>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuItem {
    pub value: String,
    pub label: String,
    pub description: Arc<str>,
    pub requires_arguments: bool,
}

#[derive(Clone)]
struct UiCommand {
    name: Arc<str>,
    arguments: Arc<str>,
    description: Arc<str>,
    requires_idle: bool,
    handler: CommandHandler,
}

#[derive(Clone)]
enum CommandHandler {
    Help,
    GatewaySettings,
    Extensions,
    Bot,
    Conversation,
    Workspace,
    Login,
    Pair,
    Profile,
    Events,
    New,
    Clear,
    Rename,
    Pin,
    Unpin,
    Reassign,
    Attach,
    Delete,
    Files,
    Diff,
    Branch,
    Queued,
    Attention,
    TasksCentre,
    Status,
    Interrupt,
    Exit,
    Capability { capability: Arc<str> },
}

struct UiReference {
    trigger: char,
    value: Arc<str>,
    description: Arc<str>,
    replacement: String,
}

#[derive(Clone, Copy)]
pub(crate) struct CommandContext<'a> {
    pub active_turn: Option<&'a Arc<str>>,
    pub status: &'a str,
}

/// What a slash command asks of the terminal.
#[derive(Debug, PartialEq)]
pub(crate) enum CommandAction {
    /// An action the terminal runtime performs as is.
    Ui(UiAction),
    ShowMenu,
    Print(String),
    Attention,
}

/// One thing the terminal runtime does in response to input.
#[derive(Debug, PartialEq)]
pub(crate) enum UiAction {
    None,
    PasteClipboard,
    CopyTranscript(String),
    OpenLink(Arc<str>),
    CloseEditor,
    Submit(Box<Op>),
    Resume(mobius::SessionId),
    ResumePicker,
    TasksCentre,
    SetSessionPinned {
        session_id: mobius::SessionId,
        pinned: bool,
    },
    Gateway(GatewayAction),
    Download(SessionFileReference),
    GatewaySettings,
    Extensions,
    Bots,
    Conversation,
    Setup {
        mode: SetupMode,
        provider: Option<String>,
    },
    Exit,
    ChooseBot {
        workspace: Option<PathBuf>,
        explicit_workspace: bool,
        clear: bool,
    },
    CreateSession {
        workspace: Arc<std::path::Path>,
        bot_id: Arc<str>,
        clear: bool,
    },
    Events,
    ReassignBot,
    Branches,
    ConfirmDelete,
    ConfirmDeleteFile(SessionFileReference),
    Queued,
    LoadEarlierHistory,
}

impl UiAction {
    pub(crate) fn submit(op: Op) -> Self {
        Self::Submit(Box::new(op))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GatewayAction {
    Pair,
    Profile,
    Rename(String),
    SetPinned(bool),
    Reassign(Arc<str>),
    AttachFolder(PathBuf),
    DeleteCurrent,
    ListSessionFiles,
    DeleteStoredFile(String),
    GitDiff(GitDiffScope),
    SwitchBranch(String),
}

impl UiCatalog {
    pub(crate) fn build(
        contributions: &[FrontendContribution],
        workspace: Option<&Path>,
    ) -> Result<Self> {
        let mut commands = cli_commands();
        if workspace.is_none() {
            commands.retain(|command| {
                !matches!(
                    command.handler,
                    CommandHandler::Clear
                        | CommandHandler::Rename
                        | CommandHandler::Reassign
                        | CommandHandler::Attach
                        | CommandHandler::Delete
                        | CommandHandler::Diff
                        | CommandHandler::Branch
                )
            });
        }
        let mut references = Vec::new();
        let mut widgets = Vec::new();

        for contribution in contributions {
            commands.extend(contribution.commands.iter().map(|command| UiCommand {
                name: Arc::clone(&command.name),
                arguments: Arc::clone(&command.arguments),
                description: Arc::clone(&command.description),
                requires_idle: command.requires_idle,
                handler: CommandHandler::Capability {
                    capability: Arc::clone(&contribution.capability),
                },
            }));
            references.extend(contribution.references.iter().map(|reference| UiReference {
                trigger: reference.trigger,
                value: Arc::clone(&reference.value),
                description: Arc::clone(&reference.description),
                replacement: format!("{}{}", reference.trigger, reference.value),
            }));
            widgets.extend(
                contribution
                    .widgets
                    .iter()
                    .map(|widget| (Arc::clone(&contribution.capability), Arc::clone(widget))),
            );
        }

        validate(&commands, &references)?;
        let mut reference_triggers = vec![WORKSPACE_REFERENCE_TRIGGER];
        for reference in &references {
            if !reference_triggers.contains(&reference.trigger) {
                reference_triggers.push(reference.trigger);
            }
        }
        Ok(Self {
            commands,
            references,
            reference_triggers,
            widgets,
            workspace: workspace.map(Path::to_path_buf),
            workspace_references: Vec::new(),
        })
    }

    pub(crate) fn for_new_chat(workspace: &Path) -> Result<Self> {
        let mut catalog = Self::build(&[], Some(workspace))?;
        catalog.commands.retain(|c| {
            matches!(
                c.handler,
                CommandHandler::Help
                    | CommandHandler::Bot
                    | CommandHandler::Workspace
                    | CommandHandler::GatewaySettings
                    | CommandHandler::Exit
            )
        });
        Ok(catalog)
    }

    pub(crate) fn set_workspace_paths(&mut self, paths: impl IntoIterator<Item = String>) {
        self.workspace_references = paths
            .into_iter()
            .map(|path| UiReference {
                trigger: WORKSPACE_REFERENCE_TRIGGER,
                replacement: workspace_replacement(&path),
                value: path.into(),
                description: "file".into(),
            })
            .collect();
    }

    pub(super) fn initial_widgets(&self) -> KeyedWidgets {
        self.widgets
            .iter()
            .map(|(owner, item)| {
                (
                    Arc::clone(owner),
                    bounded_widget(Arc::clone(item), CONTRIBUTED_WIDGET_BYTES),
                )
            })
            .collect()
    }

    pub(crate) fn workspace(&self) -> Option<&Path> {
        self.workspace.as_deref()
    }

    pub(crate) fn command_suggestions(&self, input: &str, cursor: usize) -> Option<Vec<MenuItem>> {
        let query = input.strip_prefix(COMMAND_PREFIX)?;
        let (token, _) = query.split_once(char::is_whitespace).unwrap_or((query, ""));
        if cursor > COMMAND_PREFIX.len_utf8() + token.len() {
            return None;
        }
        let query = token.to_lowercase();
        let (exact, prefix): (Vec<_>, Vec<_>) = self
            .commands
            .iter()
            .filter(|command| command.name.starts_with(&query))
            .map(|command| (*command.name == *query, command.menu_item()))
            .partition(|(is_exact, _)| *is_exact);
        Some(
            exact
                .into_iter()
                .chain(prefix)
                .map(|(_, item)| item)
                .collect(),
        )
    }

    pub(crate) fn reference_triggers(&self) -> impl Iterator<Item = char> + '_ {
        self.reference_triggers.iter().copied()
    }

    pub(crate) fn reference_suggestions(&self, trigger: char, query: &str) -> Vec<MenuItem> {
        let workspace: &[UiReference] = if trigger == WORKSPACE_REFERENCE_TRIGGER {
            &self.workspace_references
        } else {
            &[]
        };
        let references = || {
            self.references
                .iter()
                .filter(move |reference| reference.trigger == trigger)
                .chain(workspace.iter())
        };
        let query = query.to_lowercase();
        if query.is_empty() {
            return references()
                .take(MAX_MATCHES)
                .map(UiReference::menu_item)
                .collect();
        }
        // Keep only the visible matches while searching large workspace catalogs.
        let mut matches = Vec::with_capacity(MAX_MATCHES);
        for reference in references() {
            let Some(score) = score(&reference.value, &query) else {
                continue;
            };
            let position = matches
                .iter()
                .position(|(current_score, current): &(_, &UiReference)| {
                    (score, &reference.value) < (*current_score, &current.value)
                })
                .unwrap_or(matches.len());
            if position < MAX_MATCHES {
                matches.insert(position, (score, reference));
                matches.truncate(MAX_MATCHES);
            }
        }
        matches
            .into_iter()
            .map(|(_, reference)| reference.menu_item())
            .collect()
    }

    pub(crate) const KEY_HINTS: &'static [(&'static str, &'static str)] = &[
        ("Enter", "send message or run slash command"),
        ("Ctrl-J", "insert newline"),
        ("Alt+Enter", "alternate delivery while working"),
        ("Esc", "toggle Tasks Centre (idle) / stop turn (working)"),
        ("Ctrl-B", "toggle Tasks Centre anytime"),
        ("Ctrl-] / F6", "switch focus between chat and editor pane"),
        ("Ctrl-P / Ctrl-N", "previous / next input history"),
        ("Ctrl-R", "recover previous draft"),
    ];

    pub(crate) const EDIT_HINTS: &'static [(&'static str, &'static str)] = &[
        ("Ctrl-A / Ctrl-E", "jump to start / end of line"),
        ("Ctrl-U", "clear current line"),
        ("Ctrl-W", "delete previous word"),
    ];

    pub(crate) fn command_items(&self) -> Vec<MenuItem> {
        self.commands.iter().map(UiCommand::menu_item).collect()
    }

    pub(crate) const COMPOSER_HINT: &'static str =
        "Enter send · / commands · @ files · Esc tasks · Ctrl-J newline";

    pub(crate) fn dispatch(
        &self,
        line: &str,
        context: CommandContext<'_>,
    ) -> Option<CommandAction> {
        let input = line.strip_prefix(COMMAND_PREFIX)?;
        let (name, arguments) = input
            .split_once(char::is_whitespace)
            .map_or((input, ""), |(name, arguments)| (name, arguments.trim()));
        if name.is_empty() {
            return Some(CommandAction::ShowMenu);
        }
        let Some(command) = self.commands.iter().find(|command| *command.name == *name) else {
            return Some(CommandAction::Print(format!(
                "unknown command `{COMMAND_PREFIX}{name}`"
            )));
        };
        if command.requires_idle && context.active_turn.is_some() {
            return Some(CommandAction::Print(format!(
                "`{COMMAND_PREFIX}{}` is available when the agent is idle",
                command.name
            )));
        }
        Some(match &command.handler {
            CommandHandler::Help => CommandAction::ShowMenu,
            CommandHandler::GatewaySettings if arguments.is_empty() => {
                CommandAction::Ui(UiAction::GatewaySettings)
            }
            CommandHandler::Extensions if arguments.is_empty() => {
                CommandAction::Ui(UiAction::Extensions)
            }
            CommandHandler::Bot if arguments.is_empty() => CommandAction::Ui(UiAction::Bots),
            CommandHandler::Conversation if arguments.is_empty() => {
                CommandAction::Ui(UiAction::Conversation)
            }
            CommandHandler::Workspace if !arguments.is_empty() => {
                CommandAction::Ui(UiAction::ChooseBot {
                    workspace: Some(PathBuf::from(arguments)),
                    explicit_workspace: true,
                    clear: false,
                })
            }
            CommandHandler::Login if arguments.split_whitespace().count() <= 1 => {
                CommandAction::Ui(UiAction::Setup {
                    mode: SetupMode::Login,
                    provider: (!arguments.is_empty()).then(|| arguments.into()),
                })
            }
            CommandHandler::Pair => CommandAction::Ui(UiAction::Gateway(GatewayAction::Pair)),
            CommandHandler::Profile => CommandAction::Ui(UiAction::Gateway(GatewayAction::Profile)),
            CommandHandler::Events if arguments.is_empty() => CommandAction::Ui(UiAction::Events),
            CommandHandler::New => CommandAction::Ui(UiAction::ChooseBot {
                explicit_workspace: false,
                workspace: self.workspace.clone(), // rules-allow: the action owns the workspace while the catalog keeps it for later commands
                clear: false,
            }),
            CommandHandler::Clear => CommandAction::Ui(UiAction::ChooseBot {
                explicit_workspace: false,
                workspace: self.workspace.clone(), // rules-allow: the action owns the workspace while the catalog keeps it for later commands
                clear: true,
            }),
            CommandHandler::Rename if !arguments.is_empty() => {
                CommandAction::Ui(UiAction::Gateway(GatewayAction::Rename(arguments.into())))
            }
            CommandHandler::Pin if arguments.is_empty() => {
                CommandAction::Ui(UiAction::Gateway(GatewayAction::SetPinned(true)))
            }
            CommandHandler::Unpin if arguments.is_empty() => {
                CommandAction::Ui(UiAction::Gateway(GatewayAction::SetPinned(false)))
            }
            CommandHandler::Reassign if arguments.is_empty() => {
                CommandAction::Ui(UiAction::ReassignBot)
            }
            CommandHandler::Attach if !arguments.is_empty() => CommandAction::Ui(
                UiAction::Gateway(GatewayAction::AttachFolder(PathBuf::from(arguments))),
            ),
            CommandHandler::Delete if arguments.is_empty() => {
                CommandAction::Ui(UiAction::ConfirmDelete)
            }
            CommandHandler::Files if arguments.is_empty() => {
                CommandAction::Ui(UiAction::Gateway(GatewayAction::ListSessionFiles))
            }
            CommandHandler::Diff => match arguments {
                "" | "unstaged" => CommandAction::Ui(UiAction::Gateway(GatewayAction::GitDiff(
                    GitDiffScope::Unstaged,
                ))),
                "staged" => CommandAction::Ui(UiAction::Gateway(GatewayAction::GitDiff(
                    GitDiffScope::Staged,
                ))),
                "committed" => CommandAction::Ui(UiAction::Gateway(GatewayAction::GitDiff(
                    GitDiffScope::Committed,
                ))),
                _ => command.usage(),
            },
            CommandHandler::Branch if arguments.is_empty() => CommandAction::Ui(UiAction::Branches),
            CommandHandler::Attention if arguments.is_empty() => CommandAction::Attention,
            CommandHandler::TasksCentre if arguments.is_empty() => {
                CommandAction::Ui(UiAction::TasksCentre)
            }
            CommandHandler::Queued if arguments.is_empty() => CommandAction::Ui(UiAction::Queued),
            CommandHandler::Status => CommandAction::Print(context.status.to_owned()),
            CommandHandler::Interrupt => context.active_turn.map_or_else(
                || CommandAction::Print("no active turn to interrupt".into()),
                |turn_id| {
                    CommandAction::Ui(UiAction::submit(Op::Interrupt {
                        turn_id: Arc::clone(turn_id),
                    }))
                },
            ),
            CommandHandler::Exit => CommandAction::Ui(UiAction::Exit),
            CommandHandler::Capability { .. }
                if command.name.as_ref() == "resume" && arguments.is_empty() =>
            {
                CommandAction::Ui(UiAction::ResumePicker)
            }
            CommandHandler::Capability { capability } => {
                CommandAction::Ui(UiAction::submit(Op::command(
                    Arc::clone(capability),
                    Arc::clone(&command.name),
                    arguments.to_owned(),
                )))
            }
            CommandHandler::GatewaySettings
            | CommandHandler::Extensions
            | CommandHandler::Bot
            | CommandHandler::Conversation
            | CommandHandler::Workspace
            | CommandHandler::Login
            | CommandHandler::Events
            | CommandHandler::Rename
            | CommandHandler::Pin
            | CommandHandler::Unpin
            | CommandHandler::Reassign
            | CommandHandler::Attach
            | CommandHandler::Delete
            | CommandHandler::Files
            | CommandHandler::Branch
            | CommandHandler::Attention
            | CommandHandler::TasksCentre
            | CommandHandler::Queued => command.usage(),
        })
    }
}

impl UiCommand {
    fn label(&self, prefix: &str) -> String {
        let space = if self.arguments.is_empty() { "" } else { " " };
        format!(
            "{prefix}{COMMAND_PREFIX}{}{space}{}",
            self.name, self.arguments
        )
    }

    fn usage(&self) -> CommandAction {
        CommandAction::Print(self.label("usage: "))
    }

    fn menu_item(&self) -> MenuItem {
        MenuItem {
            value: format!("{COMMAND_PREFIX}{}", self.name),
            label: self.label(""),
            description: Arc::clone(&self.description),
            requires_arguments: self.arguments.starts_with('<'),
        }
    }
}

impl UiReference {
    fn menu_item(&self) -> MenuItem {
        MenuItem {
            value: self.replacement.clone(), // rules-allow: menu items own their text while the catalog keeps the reference
            label: format!("{}{}", self.trigger, self.value),
            description: Arc::clone(&self.description),
            requires_arguments: false,
        }
    }
}

fn cli_commands() -> Vec<UiCommand> {
    [
        ("help", "", "show commands", false, CommandHandler::Help),
        ("new", "", "start a new chat", true, CommandHandler::New),
        (
            "files",
            "",
            "download chat files",
            false,
            CommandHandler::Files,
        ),
        (
            "diff",
            "[unstaged|staged|committed]",
            "show workspace changes",
            false,
            CommandHandler::Diff,
        ),
        (
            "status",
            "",
            "show turn, token, and capability status",
            false,
            CommandHandler::Status,
        ),
        (
            "interrupt",
            "",
            "stop the active turn",
            false,
            CommandHandler::Interrupt,
        ),
        (
            "attention",
            "",
            "answer pending questions",
            false,
            CommandHandler::Attention,
        ),
        (
            "centre",
            "",
            "open or close the tasks centre",
            false,
            CommandHandler::TasksCentre,
        ),
        (
            "queued",
            "",
            "inspect or edit queued messages",
            false,
            CommandHandler::Queued,
        ),
        (
            "gateway",
            "",
            "view, pair, or reconnect gateways",
            true,
            CommandHandler::GatewaySettings,
        ),
        (
            "extensions",
            "",
            "install, update, trust, or remove extensions",
            true,
            CommandHandler::Extensions,
        ),
        (
            "conversation",
            "",
            "open this Bot conversation",
            false,
            CommandHandler::Conversation,
        ),
        ("bot", "", "configure this Bot", true, CommandHandler::Bot),
        (
            "workspace",
            "<gateway-path>",
            "start a chat in another workspace",
            true,
            CommandHandler::Workspace,
        ),
        (
            "login",
            "[provider]",
            "authenticate a provider and configure Bot defaults",
            true,
            CommandHandler::Login,
        ),
        (
            "profile",
            "",
            "show gateway usage statistics",
            false,
            CommandHandler::Profile,
        ),
        (
            "events",
            "",
            "open background approvals",
            false,
            CommandHandler::Events,
        ),
        (
            "pair",
            "",
            "create a one-time code for another client",
            false,
            CommandHandler::Pair,
        ),
        (
            "clear",
            "",
            "clear the terminal and start a new chat",
            true,
            CommandHandler::Clear,
        ),
        (
            "rename",
            "<title>",
            "rename this chat",
            true,
            CommandHandler::Rename,
        ),
        ("pin", "", "pin this chat", true, CommandHandler::Pin),
        ("unpin", "", "unpin this chat", true, CommandHandler::Unpin),
        (
            "reassign",
            "",
            "move this chat to another Bot",
            true,
            CommandHandler::Reassign,
        ),
        (
            "attach",
            "<gateway-path>",
            "attach a folder to this chat",
            true,
            CommandHandler::Attach,
        ),
        (
            "delete",
            "",
            "delete this chat",
            true,
            CommandHandler::Delete,
        ),
        (
            "branch",
            "",
            "switch the workspace Git branch",
            true,
            CommandHandler::Branch,
        ),
        ("exit", "", "exit möbius", false, CommandHandler::Exit),
    ]
    .into_iter()
    .map(
        |(name, arguments, description, requires_idle, handler)| UiCommand {
            name: name.into(),
            arguments: arguments.into(),
            description: description.into(),
            requires_idle,
            handler,
        },
    )
    .collect()
}

/// The core checks each contribution's own names; this checks only what it cannot know:
/// clashes with the terminal's built-in commands and the command prefix.
fn validate(commands: &[UiCommand], references: &[UiReference]) -> Result<()> {
    let mut identifiers = BTreeSet::new();
    for command in commands {
        if command.name.starts_with(COMMAND_PREFIX) {
            return Err(Error::Internal(format!(
                "invalid frontend command `{}`",
                command.name
            )));
        }
        if !identifiers.insert(&command.name) {
            return Err(Error::Duplicate(format!(
                "frontend command `{}`",
                command.name
            )));
        }
    }

    for reference in references {
        if reference.trigger == COMMAND_PREFIX {
            return Err(Error::Internal(format!(
                "invalid frontend reference `{}{}`",
                reference.trigger, reference.value
            )));
        }
    }
    Ok(())
}

fn workspace_replacement(path: &str) -> String {
    if path.chars().any(char::is_whitespace) && !path.contains('"') {
        format!("\"{path}\"")
    } else {
        path.to_owned()
    }
}

fn score(value: &str, query: &str) -> Option<(u8, usize, usize)> {
    let value = value.to_lowercase();
    let name = value.rsplit('/').next().unwrap_or(&value);
    let length = value.chars().count();
    if name == query {
        Some((0, 0, length))
    } else if name.starts_with(query) {
        Some((1, 0, length))
    } else if value.starts_with(query) {
        Some((2, 0, length))
    } else if let Some(index) = name.find(query) {
        Some((3, index, length))
    } else if let Some(index) = value.find(query) {
        Some((4, index, length))
    } else if let Some(gaps) = subsequence_gaps(name, query) {
        Some((5, gaps, length))
    } else {
        subsequence_gaps(&value, query).map(|gaps| (6, gaps, length))
    }
}

fn subsequence_gaps(value: &str, query: &str) -> Option<usize> {
    let mut value = value.chars().enumerate();
    let mut first = None;
    let mut last = 0;
    let mut count = 0;
    for wanted in query.chars() {
        let (index, _) = value.find(|(_, character)| *character == wanted)?;
        first.get_or_insert(index);
        last = index;
        count += 1;
    }
    Some(last + 1 - first.unwrap_or_default() - count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mobius::protocol::FrontendCommand;

    fn contribution(command: &str) -> FrontendContribution {
        FrontendContribution {
            capability: "test".into(),
            count: None,
            count_label: None,
            commands: vec![FrontendCommand {
                name: command.into(),
                arguments: String::new().into(),
                description: "test command".into(),
                requires_idle: true,
            }],
            widgets: Vec::new(),
            references: Vec::new(),
        }
    }

    #[test]
    fn rejects_middleware_command_collisions_with_the_shell() {
        let workspace = tempfile::tempdir().expect("workspace");
        let Err(error) = UiCatalog::build(&[contribution("exit")], Some(workspace.path())) else {
            panic!("duplicate command");
        };

        assert_eq!(
            error.to_string(),
            "duplicate registration: frontend command `exit`"
        );
    }
}
