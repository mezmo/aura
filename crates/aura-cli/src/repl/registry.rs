//! Slash-command registry. [`commands`] is the list of REPL commands that
//! dispatch (`repl/loop.rs`), Enter-validation (`ui/input_hint.rs`), `/help`
//! (`ui/event_replay.rs`), and autocomplete all read from.
//!
//! Each [`Command`] carries its name, help text, a [`CommandFn`] handler, and
//! an optional submission gate. A handler takes a [`CommandContext`] and the
//! argument string and returns a [`CommandOutcome`] directing the REPL loop.

use rustyline::Editor;
use rustyline::history::DefaultHistory;

use super::commands;
use super::conversations::ConversationStore;
use super::history::ConversationHistory;
use super::input_reader::AuraHelper;
use crate::backend::Backend;
use crate::ui::prompt::InputFrameDrawn;
use crate::ui::state::{
    MODEL_MATCHES, RESUME_MATCHES, STYLE_MATCHES, get_tab_select_index, set_tab_select_index,
};

/// Mutable per-session state passed to each command handler.
pub(crate) struct CommandContext<'a> {
    pub conversation: &'a mut ConversationHistory,
    pub conv_store: &'a mut Option<ConversationStore>,
    pub input_reader: &'a mut Editor<AuraHelper, DefaultHistory>,
    /// Telemetry handle, so `/telemetry status|recent|disable` can read
    /// state and persist an opt-out. Inspection/disable only — dispatch
    /// happens before the consent gate, so a slash command never enables.
    pub telemetry: &'a aura_telemetry::TelemetryHandle,
    pub rt: &'a tokio::runtime::Runtime,
    pub backend: &'a Backend,
}

/// What the REPL loop should do after a command handler returns.
pub(crate) enum CommandOutcome {
    /// Command handled itself (drew its own output and the input frame);
    /// read the next input.
    Handled(InputFrameDrawn),
    /// Pre-fill the next readline with this text (e.g. a resumed
    /// conversation's pending input).
    Reinject(String),
    /// Tear down and leave the REPL loop.
    Exit,
    /// Attach to a session on the server's runtime, in the given mode.
    Attach(aura_events::SessionId, AttachMode),
    /// Resume the conversation kept on the server as the given session.
    ResumeFromServer(aura_events::SessionId),
    /// Send a prompt as a turn whose run keeps going if the CLI quits.
    SendDetached(String),
}

/// How `/attach` attaches to a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttachMode {
    /// Show the session's runs without claiming the session.
    Watch,
    /// Take the session over as this conversation, claiming its live run.
    Control,
}

/// A command resolved against [`commands`], paired with its argument string,
/// ready to run without re-parsing. Used to hand a command typed mid-stream to
/// the main loop, where the full session state needed to run it is available.
pub(crate) struct PendingCommand {
    pub command: &'static Command,
    pub args: String,
}

impl PendingCommand {
    /// Whether running the command quits the REPL.
    pub(crate) fn quits(&self) -> bool {
        matches!(self.command.name, "/quit" | "/exit")
    }

    /// Whether running the command stops the run going on the
    /// conversation's session.
    pub(crate) fn stops_the_run_going(&self) -> bool {
        self.command.name == "/stop"
    }
}

/// Uniform handler signature. `args` is the trimmed remainder after the
/// (resolved) command word.
pub(crate) type CommandFn = fn(&mut CommandContext, &str) -> CommandOutcome;

/// Optional per-command Enter-submission gate. Receives the resolved, trimmed
/// input line. Returns `false` to keep rustyline from submitting (e.g. an
/// ambiguous `/resume` filter). Commands without a gate are always
/// submittable.
pub(crate) type ValidateFn = fn(&str) -> bool;

/// How a command behaves when typed while a response is streaming.
pub(crate) enum MidStream {
    /// Run immediately without interrupting the stream. The handler receives
    /// the post-command argument string and touches only global display state.
    Live(fn(&str)),
    /// Live when invoked bare; deferred without cancelling when given arguments.
    LiveWithoutArgs(fn(&str)),
    /// Cancel the stream and re-run the command line in the main loop, where
    /// the full session state (and `handler`) is available.
    Defer,
    /// Queue the command line like text typed while a response streams, and
    /// run it in the main loop once the response is done.
    Queue,
}

/// A single REPL slash command.
pub(crate) struct Command {
    pub name: &'static str,
    pub description: &'static str,
    /// Argument placeholder for `/help` (e.g. `"<filter>"`); `None` for
    /// commands that take no argument.
    pub usage_hint: Option<&'static str>,
    pub handler: CommandFn,
    pub validate: Option<ValidateFn>,
    pub mid_stream: MidStream,
}

/// The command an interrupt (Ctrl-C / SIGINT) defers to tear down the REPL.
/// Named so those sites can take a direct `&'static` reference to it (via
/// const promotion) instead of a fallible name lookup.
pub(crate) const QUIT_COMMAND: Command = Command {
    name: "/quit",
    description: "Exit the REPL",
    usage_hint: None,
    handler: cmd_exit,
    validate: None,
    mid_stream: MidStream::Defer,
};

/// The `/model` command queued mid-stream with an already-resolved argument.
/// Uses `cmd_queued_model` so it neither reads nor clears `TAB_SELECT_INDEX`,
/// avoiding stale Tab picks and preserving the index for any later queued command.
pub(crate) const QUEUED_MODEL_COMMAND: Command = Command {
    name: "/model",
    description: "Switch or view model",
    usage_hint: Some("<filter>"),
    handler: cmd_queued_model,
    validate: Some(validate_model),
    mid_stream: MidStream::LiveWithoutArgs(crate::ui::mid_stream::live_model),
};

pub(crate) const COMMANDS: &[Command] = &[
    QUIT_COMMAND,
    Command {
        name: "/exit",
        description: "Exit the REPL",
        usage_hint: None,
        handler: cmd_exit,
        validate: None,
        mid_stream: MidStream::Defer,
    },
    Command {
        name: "/clear",
        description: "Start a new conversation",
        usage_hint: None,
        handler: cmd_clear,
        validate: None,
        mid_stream: MidStream::Defer,
    },
    Command {
        name: "/help",
        description: "Show this help message",
        usage_hint: None,
        handler: cmd_help,
        validate: None,
        mid_stream: MidStream::Live(crate::ui::mid_stream::live_help),
    },
    Command {
        name: "/expand",
        description: "Toggle expanded/compact tool call view",
        usage_hint: None,
        handler: cmd_expand,
        validate: None,
        mid_stream: MidStream::Live(crate::ui::mid_stream::live_expand),
    },
    Command {
        name: "/stream",
        description: "Toggle SSE event stream panel",
        usage_hint: None,
        handler: cmd_stream,
        validate: None,
        mid_stream: MidStream::Live(crate::ui::mid_stream::live_stream),
    },
    Command {
        name: "/conversations",
        description: "List saved conversations",
        usage_hint: None,
        handler: cmd_conversations,
        validate: None,
        mid_stream: MidStream::Live(crate::ui::mid_stream::live_conversations),
    },
    Command {
        name: "/resume",
        description: "Resume a saved conversation (by ID or name)",
        usage_hint: Some("<filter>"),
        handler: cmd_resume,
        validate: Some(validate_resume),
        mid_stream: MidStream::Defer,
    },
    Command {
        name: "/rename",
        description: "Rename the current conversation",
        usage_hint: Some("<name>"),
        handler: cmd_rename,
        validate: None,
        mid_stream: MidStream::Defer,
    },
    Command {
        name: "/model",
        description: "Select a model for LLM requests",
        usage_hint: Some("<filter>"),
        handler: cmd_model,
        validate: Some(validate_model),
        mid_stream: MidStream::LiveWithoutArgs(crate::ui::mid_stream::live_model),
    },
    Command {
        name: "/style",
        description: "Switch the visual style",
        usage_hint: Some("<name>"),
        handler: cmd_style,
        validate: Some(validate_style),
        mid_stream: MidStream::Live(crate::ui::mid_stream::live_style),
    },
    Command {
        name: "/mcp",
        description: "List MCP servers, or set one up with `add`",
        usage_hint: Some("[add]"),
        handler: cmd_mcp,
        validate: None,
        mid_stream: MidStream::Defer,
    },
    Command {
        name: "/telemetry",
        description: "Inspect or disable anonymous usage telemetry",
        usage_hint: Some("status|recent|disable"),
        handler: cmd_telemetry,
        validate: None,
        mid_stream: MidStream::Defer,
    },
    #[cfg(feature = "standalone-cli")]
    Command {
        name: "/governance",
        description: "Governance commands (standalone mode only)",
        usage_hint: Some("sync"),
        handler: cmd_governance,
        validate: None,
        mid_stream: MidStream::Defer,
    },
];

/// The commands that use the server's runtime API. They are offered only
/// when the CLI renders turns from that API.
pub(crate) const RUNTIME_COMMANDS: &[Command] = &[
    Command {
        name: "/sessions",
        description: "List the server's runtime sessions",
        usage_hint: None,
        handler: cmd_sessions,
        validate: None,
        mid_stream: MidStream::Defer,
    },
    Command {
        name: "/attach",
        description: "Watch a runtime session, or take control of it",
        usage_hint: Some("<session id>"),
        handler: cmd_attach,
        validate: Some(validate_attach),
        mid_stream: MidStream::Defer,
    },
    Command {
        name: "/detach",
        description: "Leave this session for a new conversation, as /clear does",
        usage_hint: None,
        handler: cmd_clear,
        validate: None,
        mid_stream: MidStream::Defer,
    },
    Command {
        name: "/send-detached",
        description: "Send a prompt whose run goes on if the CLI quits",
        usage_hint: Some("<prompt>"),
        handler: cmd_send_detached,
        validate: None,
        mid_stream: MidStream::Queue,
    },
    Command {
        name: "/stop",
        description: "Cancel the run going on this conversation's session, a detached one included",
        usage_hint: None,
        handler: cmd_stop,
        validate: None,
        mid_stream: MidStream::Defer,
    },
];

/// Every command the REPL offers: [`COMMANDS`], plus [`RUNTIME_COMMANDS`]
/// when the CLI has a runtime client.
pub(crate) fn commands() -> impl Iterator<Item = &'static Command> {
    commands_with_runtime(crate::ui::session_list::is_enabled())
}

fn commands_with_runtime(has_runtime: bool) -> impl Iterator<Item = &'static Command> {
    let runtime_commands: &'static [Command] = if has_runtime { RUNTIME_COMMANDS } else { &[] };
    COMMANDS.iter().chain(runtime_commands)
}

/// Look up a command by its exact, fully-resolved name.
pub(crate) fn lookup(name: &str) -> Option<&'static Command> {
    commands().find(|c| c.name == name)
}

/// Return commands whose names start with a slash-command prefix.
pub(crate) fn matching_commands(prefix: &str) -> Vec<&'static Command> {
    if !prefix.starts_with('/') || prefix.chars().any(char::is_whitespace) {
        return Vec::new();
    }

    commands()
        .filter(|command| command.name.starts_with(prefix))
        .collect()
}

/// Split a resolved command line into its command word (the leading
/// whitespace-delimited token) and the trimmed argument remainder.
pub(crate) fn split_command(resolved: &str) -> (&str, &str) {
    let word = resolved.split_whitespace().next().unwrap_or(resolved);
    let args = resolved.strip_prefix(word).map(str::trim).unwrap_or("");
    (word, args)
}

/// Run a command line through its handler, returning the outcome. `None` means
/// the line names no known command.
pub(crate) fn dispatch(line: &str, ctx: &mut CommandContext) -> Option<CommandOutcome> {
    let (word, args) = split_command(line);
    let command = lookup(word).or_else(|| {
        let command = matching_commands(word)
            .get(get_tab_select_index()?)
            .copied();
        set_tab_select_index(None);
        command
    })?;
    Some((command.handler)(ctx, args))
}

fn cmd_exit(ctx: &mut CommandContext, _args: &str) -> CommandOutcome {
    // Save before exiting, or delete if the conversation was never started.
    if let Some(store) = ctx.conv_store.as_ref() {
        store.save_or_delete(ctx.conversation);
    }
    CommandOutcome::Exit
}

fn cmd_clear(ctx: &mut CommandContext, _args: &str) -> CommandOutcome {
    CommandOutcome::Handled(commands::handle_clear(
        ctx.backend,
        ctx.conversation,
        ctx.conv_store,
        ctx.input_reader,
    ))
}

fn cmd_help(_ctx: &mut CommandContext, _args: &str) -> CommandOutcome {
    CommandOutcome::Handled(commands::handle_help())
}

fn cmd_expand(ctx: &mut CommandContext, _args: &str) -> CommandOutcome {
    CommandOutcome::Handled(commands::handle_expand(ctx.conversation, ctx.conv_store))
}

fn cmd_stream(_ctx: &mut CommandContext, _args: &str) -> CommandOutcome {
    CommandOutcome::Handled(commands::handle_stream())
}

fn cmd_conversations(ctx: &mut CommandContext, _args: &str) -> CommandOutcome {
    CommandOutcome::Handled(commands::handle_conversations(ctx.rt, ctx.backend))
}

fn cmd_resume(ctx: &mut CommandContext, args: &str) -> CommandOutcome {
    // In-REPL resume ignores CLI --model/--system-prompt and uses whatever the
    // resumed conversation had saved.
    let outcome = commands::handle_resume(
        args,
        ctx.conversation,
        ctx.conv_store,
        ctx.input_reader,
        None,
        ctx.rt,
        ctx.backend,
    );
    match outcome {
        commands::ResumeOutcome::NotResumed(input_frame) => CommandOutcome::Handled(input_frame),
        commands::ResumeOutcome::Resumed {
            pending_input: Some(input),
            ..
        } => CommandOutcome::Reinject(input),
        commands::ResumeOutcome::Resumed {
            pending_input: None,
            input_frame,
        } => CommandOutcome::Handled(input_frame),
        commands::ResumeOutcome::OnServer(session) => CommandOutcome::ResumeFromServer(session),
    }
}

fn cmd_rename(ctx: &mut CommandContext, args: &str) -> CommandOutcome {
    CommandOutcome::Handled(commands::handle_rename(args, ctx.conv_store))
}

fn cmd_model(ctx: &mut CommandContext, args: &str) -> CommandOutcome {
    CommandOutcome::Handled(commands::handle_model(
        args,
        ctx.conv_store,
        ctx.rt,
        ctx.backend,
    ))
}

fn cmd_queued_model(ctx: &mut CommandContext, args: &str) -> CommandOutcome {
    CommandOutcome::Handled(commands::handle_model_by_name(
        args,
        ctx.conv_store,
        ctx.rt,
        ctx.backend,
    ))
}

fn cmd_style(_ctx: &mut CommandContext, args: &str) -> CommandOutcome {
    CommandOutcome::Handled(commands::handle_style(args))
}

fn cmd_mcp(ctx: &mut CommandContext, args: &str) -> CommandOutcome {
    CommandOutcome::Handled(super::mcp::handle_mcp(ctx, args))
}

fn cmd_telemetry(ctx: &mut CommandContext, args: &str) -> CommandOutcome {
    CommandOutcome::Handled(commands::handle_telemetry(args, ctx.telemetry))
}

fn cmd_sessions(ctx: &mut CommandContext, _args: &str) -> CommandOutcome {
    commands::handle_sessions(ctx.rt, ctx.backend);
    CommandOutcome::Handled(crate::ui::prompt::redraw_input_frame())
}

fn cmd_attach(ctx: &mut CommandContext, args: &str) -> CommandOutcome {
    let is_locked_by_headers = ctx.backend.session_name_from_headers().is_some();
    let attach_mode = commands::session_to_attach(args).and_then(|session| {
        let control = commands::control_offer(&session, is_locked_by_headers);
        commands::ask_attach_mode(&session, control).map(|mode| (session, mode))
    });
    match attach_mode {
        Some((session, mode)) => CommandOutcome::Attach(session, mode),
        // Nothing to attach, or Esc at the question: give the input box back.
        None => CommandOutcome::Handled(crate::ui::prompt::redraw_input_frame()),
    }
}

fn cmd_stop(ctx: &mut CommandContext, _args: &str) -> CommandOutcome {
    crate::repl::r#loop::stop_run_of_conversation(ctx.rt, ctx.backend, ctx.conv_store);
    CommandOutcome::Handled(crate::ui::prompt::redraw_input_frame())
}

fn cmd_send_detached(_ctx: &mut CommandContext, args: &str) -> CommandOutcome {
    if args.is_empty() {
        println!("Usage: /send-detached <prompt>");
        return CommandOutcome::Handled(crate::ui::prompt::redraw_input_frame());
    }
    CommandOutcome::SendDetached(args.to_owned())
}

#[cfg(feature = "standalone-cli")]
fn cmd_governance(ctx: &mut CommandContext, args: &str) -> CommandOutcome {
    super::governance::handle_governance(ctx, args)
}

/// Block Enter while a command's argument is still ambiguous against the live
/// autocomplete match state.
fn validate_resume(input: &str) -> bool {
    if get_tab_select_index().is_some() {
        return true;
    }
    let filter = input.trim().strip_prefix("/resume").unwrap_or("").trim();
    let match_count = RESUME_MATCHES.lock().map(|g| g.len()).unwrap_or(0);
    can_resume_be_sent(filter, crate::ui::session_list::is_enabled(), match_count)
}

/// Whether `/resume` with the given filter can be sent, given how many
/// conversations match it. Over the runtime API a whole session id goes
/// even when nothing listed matches it, since `/resume` takes a whole id as
/// it is. Otherwise exactly one conversation must match.
fn can_resume_be_sent(filter: &str, is_on_runtime_api: bool, match_count: usize) -> bool {
    (is_on_runtime_api && commands::whole_session_id(filter).is_some()) || match_count == 1
}

fn validate_model(input: &str) -> bool {
    if get_tab_select_index().is_some() {
        return true;
    }
    let filter = input.trim().strip_prefix("/model").unwrap_or("").trim();
    if filter.is_empty() {
        MODEL_MATCHES.lock().map(|g| g.len()).unwrap_or(0) == 1
    } else {
        true
    }
}

/// `/attach` can be submitted once a session is picked: one chosen with Tab,
/// the only match, or a typed id.
fn validate_attach(input: &str) -> bool {
    if get_tab_select_index().is_some() {
        return true;
    }
    let filter = input.trim().strip_prefix("/attach").unwrap_or("").trim();
    !filter.is_empty() || crate::ui::session_list::session_matches().len() == 1
}

fn validate_style(input: &str) -> bool {
    if get_tab_select_index().is_some() {
        return true;
    }
    let filter = input.trim().strip_prefix("/style").unwrap_or("").trim();
    let count = STYLE_MATCHES.lock().map(|g| g.len()).unwrap_or(0);
    !filter.is_empty() && count == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_session_id_can_resume_with_nothing_listed() {
        let whole = "cs_4687a6a039fb57c4bb29818011c25f6c";
        assert!(can_resume_be_sent(whole, true, 0));
        assert!(can_resume_be_sent(&whole[3..], true, 0));
        assert!(!can_resume_be_sent(whole, false, 0));
        assert!(!can_resume_be_sent("4687a6", true, 0));
        assert!(!can_resume_be_sent("4687a6", true, 2));
        assert!(can_resume_be_sent("4687a6", true, 1));
    }

    #[test]
    fn names_look_up() {
        for cmd in COMMANDS {
            assert!(lookup(cmd.name).is_some(), "{} not found", cmd.name);
        }
    }

    #[test]
    fn runtime_commands_are_offered_only_with_a_runtime() {
        let names = |has_runtime| {
            commands_with_runtime(has_runtime)
                .map(|command| command.name)
                .collect::<Vec<_>>()
        };
        assert!(!names(false).contains(&"/attach"));
        assert!(!names(false).contains(&"/send-detached"));
        assert!(!names(false).contains(&"/stop"));
        assert!(names(true).contains(&"/attach"));
        assert!(names(true).contains(&"/sessions"));
        assert!(names(true).contains(&"/send-detached"));
        assert!(names(true).contains(&"/stop"));
        let mut all = names(true);
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), names(true).len(), "command names repeat");
    }

    #[test]
    fn a_detached_send_typed_mid_stream_is_queued_like_a_message() {
        let send_detached = RUNTIME_COMMANDS
            .iter()
            .find(|command| command.name == "/send-detached")
            .expect("the runtime commands offer /send-detached");
        assert!(matches!(send_detached.mid_stream, MidStream::Queue));
    }

    #[test]
    fn ungated_commands_submit() {
        for cmd in COMMANDS.iter().filter(|c| c.validate.is_none()) {
            assert!(
                crate::ui::input_hint::validate_command_input(cmd.name),
                "{} is not submittable",
                cmd.name
            );
        }
    }

    #[test]
    fn detach_is_offered_only_with_the_runtime_api() {
        assert!(commands_with_runtime(true).any(|command| command.name == "/detach"));
        assert!(!commands_with_runtime(false).any(|command| command.name == "/detach"));
    }

    #[test]
    fn lookup_is_exact() {
        assert!(lookup("/he").is_none());
        assert!(lookup("/nope").is_none());
    }

    #[test]
    fn command_completion_matches_prefixes_and_rejects_arguments() {
        let matches: Vec<&str> = matching_commands("/m")
            .iter()
            .map(|command| command.name)
            .collect();
        assert_eq!(matches, vec!["/model", "/mcp"]);
        assert_eq!(matching_commands("/mc")[0].name, "/mcp");
        assert!(matching_commands("m").is_empty());
        assert!(matching_commands("/model gpt").is_empty());
    }

    #[test]
    fn resume_gate() {
        crate::ui::state::set_tab_select_index(None);
        RESUME_MATCHES.lock().unwrap().clear();
        assert!(!validate_resume("/resume foo"));
        *RESUME_MATCHES.lock().unwrap() = vec![("id".into(), "name".into())];
        assert!(validate_resume("/resume foo"));
        RESUME_MATCHES.lock().unwrap().clear();
    }

    #[test]
    fn style_gate() {
        crate::ui::state::set_tab_select_index(None);
        *STYLE_MATCHES.lock().unwrap() = vec!["dark".into()];
        assert!(validate_style("/style dark"));
        assert!(!validate_style("/style")); // no filter
        STYLE_MATCHES.lock().unwrap().clear();
        assert!(!validate_style("/style dark")); // no match
    }

    #[test]
    fn model_gate() {
        use crate::ui::input_hint::validate_command_input;
        crate::ui::state::set_tab_select_index(None);
        // Empty filter requires exactly one match.
        MODEL_MATCHES.lock().unwrap().clear();
        assert!(!validate_model("/model"));
        *MODEL_MATCHES.lock().unwrap() = vec!["gpt-4".into()];
        assert!(validate_model("/model"));
        // The gate is reached through validate_command_input by exact name.
        assert!(validate_command_input("/model"));
        MODEL_MATCHES.lock().unwrap().clear();
        assert!(!validate_command_input("/model"));
        // A non-empty filter always submits.
        assert!(validate_model("/model gpt-4"));
    }

    #[test]
    fn splits_word_and_args() {
        assert_eq!(split_command("/clear"), ("/clear", ""));
        assert_eq!(split_command("/resume foo"), ("/resume", "foo"));
        assert_eq!(split_command("/model   gpt-4"), ("/model", "gpt-4"));
        assert_eq!(split_command("/rename my chat"), ("/rename", "my chat"));
    }
}
