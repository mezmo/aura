use crate::theme::{AuraStyle, Themed};
use rustyline::Editor;
use rustyline::history::DefaultHistory;
use std::io::{self, Write};
use std::sync::atomic::Ordering;

use crate::api::types::DisplayEvent;
use crate::backend::Backend;
use crate::repl::conversations::{ConversationStore, short_conversation_id};
use crate::repl::history::ConversationHistory;
use crate::repl::input_reader::{AuraHelper, HISTORY_COUNT, HISTORY_DEPTH};
use crate::ui::prompt::{
    InputFrameDrawn, clear_display_events, clear_stream_events, clear_stream_panel_in_place,
    extend_display_events, get_model_cache, get_model_matches, is_expanded_output,
    list_conversations, load_and_restore_sse_events, print_help, print_welcome_state,
    redraw_input_frame, replay_event_log_global, reset_session_status, reset_status_bar_tokens,
    seed_model_cache, set_expanded_output, set_mid_stream_history, set_selected_model,
    set_stream_conv_dir, set_stream_show_all, set_welcome_state, toggle_stream_panel,
    with_event_log,
};
use crate::ui::state::{RESUME_MATCHES, get_tab_select_index, set_tab_select_index};
use crate::ui::status_bar::{ConversationReadings, take_up_conversation};
use crate::ui::welcome::WelcomeState;

fn set_model_and_print_overview(
    model_id: String,
    conv_store: &Option<ConversationStore>,
    rt: &tokio::runtime::Runtime,
    backend: &Backend,
) {
    set_selected_model(Some(model_id.clone()));
    // The pick may change the agent of a session that already has runs, so
    // its first start goes unchecked. A new session's first start has
    // nothing to check against, so it stays checked, which catches a run
    // another client starts there first.
    if let Some(http) = backend.as_http()
        && matches!(
            crate::ui::state::shown_session(),
            Some(crate::ui::state::ShownSession::MaybeOnServer(_))
        )
    {
        http.skip_agent_check_on_next_start();
    }
    if let Some(store) = conv_store {
        store.save_model(&model_id);
    }
    // The overview already names the agent and model, so print it alone;
    // fall back to a plain confirmation when no overview is available
    // (e.g. HTTP mode against a non-AURA server).
    match rt.block_on(backend.startup_agent_overview()) {
        Some(agent) => crate::ui::agent_overview::print_agent_overview(&agent),
        None => println!("Model set to: {model_id}"),
    }
}

fn model_matches_for_command(filter: &str) -> Vec<String> {
    let cached = get_model_cache();
    if cached.is_empty() {
        return get_model_matches();
    }

    let lower = filter.to_lowercase();
    cached
        .into_iter()
        .map(|model| model.id)
        .filter(|id| lower.is_empty() || id.to_lowercase().contains(&lower))
        .collect()
}

/// Handle the `/clear` command: save/delete the current conversation, reset state,
/// and redisplay the welcome screen.
pub(crate) fn handle_clear(
    backend: &Backend,
    conversation: &mut ConversationHistory,
    conv_store: &mut Option<ConversationStore>,
    input_reader: &mut Editor<AuraHelper, DefaultHistory>,
) -> InputFrameDrawn {
    // Save current conversation if it has content, or delete if never started
    if let Some(store) = conv_store {
        store.save_or_delete(conversation);
    }
    conversation.clear();
    crate::ui::session_watch::stop();
    if let Some(http) = backend.as_http() {
        http.check_agent_on_every_start();
    }
    clear_display_events();
    clear_stream_events();
    // A new conversation starts with the starting model again.
    set_selected_model(crate::ui::state::starting_model());
    crate::ui::prompt::reset_orch_tools();
    crate::ui::prompt::reset_task_colors();
    *conv_store = backend.new_conversation().ok();
    set_stream_conv_dir(
        conv_store
            .as_ref()
            .and_then(|s| s.dir().map(std::path::Path::to_path_buf)),
    );
    // Reset history for the new conversation
    input_reader.clear_history().ok();
    HISTORY_COUNT.store(0, Ordering::Relaxed);
    HISTORY_DEPTH.store(0, Ordering::Relaxed);
    set_mid_stream_history(Vec::new());
    // Pick fresh welcome for the new conversation
    crate::repl::r#loop::show_session_of_conversation(backend, conversation, conv_store);
    set_welcome_state(WelcomeState::pick());

    // Clear the screen and reprint the welcome
    let mut stdout = io::stdout();
    let _ = crossterm::execute!(
        stdout,
        crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
        crossterm::cursor::MoveTo(0, 0),
    );
    reset_status_bar_tokens();
    reset_session_status();
    print_welcome_state();

    redraw_input_frame()
}

/// Handle the `/help` command.
pub(crate) fn handle_help() -> InputFrameDrawn {
    print_help();
    redraw_input_frame()
}

/// Handle the `/expand` command: toggle expanded output and replay the event log.
pub(crate) fn handle_expand(
    conversation: &ConversationHistory,
    conv_store: &Option<ConversationStore>,
) -> InputFrameDrawn {
    let expanded = !is_expanded_output();
    set_expanded_output(expanded);
    set_stream_show_all(expanded);
    crate::ui::prompt::erase_input_frame();
    replay_event_log_global();
    if let Some(store) = conv_store {
        with_event_log(|log| store.save_all(conversation.messages(), log, expanded));
    }
    redraw_input_frame()
}

/// Handle the `/stream` command: toggle the stream panel.
///
/// Called after the main loop has already erased the input frame and
/// reset geometry, so we only need to clear old panel content, toggle,
/// and redraw.
pub(crate) fn handle_stream() -> InputFrameDrawn {
    // Clear the panel area BEFORE toggling so we erase the old content
    // when hiding, or clear stale content when showing.
    clear_stream_panel_in_place();
    toggle_stream_panel();
    redraw_input_frame()
}

/// Handle the `/conversations` command.
/// Handle the `/conversations` command. Over the runtime API the
/// conversations are the server's sessions a prompt can run on; otherwise
/// they are the ones kept on disk.
pub(crate) fn handle_conversations(
    rt: &tokio::runtime::Runtime,
    backend: &Backend,
) -> InputFrameDrawn {
    match backend
        .as_http()
        .filter(|http| http.runtime_client().is_some())
    {
        Some(http) => list_conversations_on_server(rt, http),
        None => list_conversations(),
    }
    redraw_input_frame()
}

/// Lists the conversations kept on the server, newest first as the server
/// lists them, with each one's agent and state.
fn list_conversations_on_server(
    rt: &tokio::runtime::Runtime,
    http: &crate::backend::http::HttpBackend,
) {
    let sessions = match rt.block_on(http.list_sessions()) {
        Ok(sessions) => sessions,
        Err(error) => {
            println!(
                "{}",
                format!("error: could not list the server's sessions: {error}")
                    .themed(AuraStyle::Error)
            );
            return;
        }
    };
    let conversations: Vec<_> = sessions
        .into_iter()
        .filter(|session| crate::api::runtime::starts_run_on(&session.session_id))
        .collect();
    if conversations.is_empty() {
        println!("No conversations on the server.");
        return;
    }
    println!("Conversations on the server:");
    println!();
    for session in &conversations {
        println!(
            "  {} {} {}",
            short_conversation_id(session.session_id.as_str()).themed(AuraStyle::Identifier),
            session.agent.as_str().themed(AuraStyle::Primary),
            session.state.as_str().themed(AuraStyle::Muted),
        );
    }
    println!();
    println!(
        "{}",
        "Use /resume <id> to continue a conversation.".themed(AuraStyle::Muted),
    );
}

/// The session the given text names when it is a whole session id: 32 hex
/// digits, with or without `cs_`.
pub(crate) fn whole_session_id(text: &str) -> Option<aura_events::SessionId> {
    let digits = text.strip_prefix("cs_").unwrap_or(text);
    let is_whole = digits.len() == 32
        && digits
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    is_whole
        .then(|| aura_events::SessionId::new(format!("cs_{digits}")).ok())
        .flatten()
}

/// The conversation kept on the server that the given id or start of an id
/// names, with or without `cs_`.
///
/// A whole id is taken as it is, so a session the server does not list can
/// still be named. A start of an id is matched against the server's list
/// and the sessions saved on this machine.
/// While `AURA_EXTRA_HEADERS` locks the CLI to a session, only that session
/// can be resumed.
///
/// Returns why none can be resumed otherwise, for the caller to show.
pub(crate) fn find_conversation_on_server(
    rt: &tokio::runtime::Runtime,
    http: &crate::backend::http::HttpBackend,
    id_or_start: &str,
) -> Result<aura_events::SessionId, String> {
    let session = match whole_session_id(id_or_start) {
        Some(session) => session,
        None => {
            // The sessions saved on this machine count too, so a session
            // the server no longer lists, or a server that cannot list
            // them, can still be resumed from its saved copy.
            let listed = rt.block_on(http.list_sessions());
            let mut sessions = crate::api::session_history::saved_session_ids();
            if let Ok(listed) = &listed {
                sessions.extend(listed.iter().map(|session| session.session_id.clone()));
            }
            let mut matches = conversations_starting_with(sessions, id_or_start);
            if let (true, Err(error)) = (matches.is_empty(), &listed) {
                return Err(format!("could not list the server's sessions: {error}"));
            }
            match matches.len() {
                1 => matches.remove(0),
                0 => {
                    return Err(format!(
                        "No conversation found matching '{id_or_start}' on the server or saved on this machine."
                    ));
                }
                _ => {
                    let listed: Vec<&str> = matches
                        .iter()
                        .map(|session| short_conversation_id(session.as_str()))
                        .collect();
                    return Err(format!(
                        "Ambiguous id '{id_or_start}'. Matching conversations: {}",
                        listed.join(", ")
                    ));
                }
            }
        }
    };
    if let Some(conflict) = http.session_name_from_headers().and_then(|name| {
        ConversationStore::kept_on_server(&session).conflict_with_session_name_from_headers(name)
    }) {
        return Err(conflict);
    }
    Ok(session)
}

/// The given sessions that are conversations whose id starts with the given
/// start, with or without `cs_`, sorted with no repeats.
fn conversations_starting_with(
    sessions: Vec<aura_events::SessionId>,
    id_or_start: &str,
) -> Vec<aura_events::SessionId> {
    let mut matches: Vec<aura_events::SessionId> = sessions
        .into_iter()
        .filter(crate::api::runtime::starts_run_on)
        .filter(|session| {
            crate::repl::conversations::conversation_id_starts_with(session.as_str(), id_or_start)
        })
        .collect();
    matches.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    matches.dedup();
    matches
}

/// Puts the prompts of a conversation read back from the server in the
/// input history, oldest first.
pub(crate) fn load_input_history_from_conversation(
    conversation: &ConversationHistory,
    input_reader: &mut Editor<AuraHelper, DefaultHistory>,
) {
    let mut entries: Vec<String> = conversation
        .messages()
        .iter()
        .filter(|message| message.role == "user")
        .filter_map(|message| message.content.clone())
        .collect();
    // Collapse contiguous duplicate entries so up/down navigation skips them.
    entries.dedup();
    input_reader.clear_history().ok();
    HISTORY_COUNT.store(entries.len(), Ordering::Relaxed);
    for entry in &entries {
        let _ = input_reader.add_history_entry(entry);
    }
    set_mid_stream_history(entries);
    HISTORY_DEPTH.store(0, Ordering::Relaxed);
}

/// Repaint everything after a theme switch — erases the input frame,
/// replays every recorded `DisplayEvent` under the new theme, redraws the
/// frame, and signals rustyline to do a full refresh on its next event so
/// the input cursor lands at the right column.
///
/// Call this after `set_theme(...)` (or after `restore_style_preview_original`)
/// to make the change visible.
pub(crate) fn repaint_after_style_change() -> InputFrameDrawn {
    crate::ui::prompt::erase_input_frame();
    replay_event_log_global();
    let input_frame = redraw_input_frame();
    crate::ui::state::FORCE_REPAINT.store(true, std::sync::atomic::Ordering::Relaxed);
    input_frame
}

/// Apply a style by name and live-repaint the visible scrollback. Used by
/// `handle_style` (Enter path) and the Tab preview handler. Returns `None`
/// if the name is not a known theme.
pub(crate) fn apply_style_live(name: &str) -> Option<InputFrameDrawn> {
    let t = crate::theme::theme_by_name(name)?;
    crate::theme::set_theme(t);
    Some(repaint_after_style_change())
}

/// Persist the active theme to `~/.aura/cli.toml` after a `/style` commit.
/// On failure (no home dir, read-only fs, parse error, …), prints a
/// warning to stderr — the warning is intentionally NOT pushed to the
/// `EVENT_LOG` so it doesn't end up in saved chat transcripts.
fn save_active_style() {
    let public_name = crate::theme::theme_public_name(crate::theme::theme());
    if let Err(e) = crate::config::save_style_to_global_cli_toml(public_name) {
        eprintln!(
            "{}",
            format!("warning: could not persist style to ~/.aura/cli.toml: {e}")
                .themed(AuraStyle::Warning)
        );
    }
}

/// Handle the `/style [name]` command.
///
/// With no argument: prints the current style and the available options.
/// With an argument: switches to the named style. Tab-completion populates
/// `STYLE_MATCHES`; if the user pressed Tab and then Enter, the selected
/// match wins over the literal arg text.
pub(crate) fn handle_style(arg: &str) -> InputFrameDrawn {
    use crate::theme::{STYLE_NAMES, theme};
    use crate::ui::state::STYLE_MATCHES;

    let arg = arg.trim();

    // Tab-selected name takes precedence over the typed arg.
    let tab_pick = get_tab_select_index()
        .and_then(|i| STYLE_MATCHES.lock().ok().and_then(|g| g.get(i).cloned()));
    set_tab_select_index(None);

    let chosen: Option<String> = tab_pick.or_else(|| {
        if arg.is_empty() {
            None
        } else {
            // Accept a unique prefix (so "/style high" works).
            let lower = arg.to_ascii_lowercase();
            let matches: Vec<&&str> = STYLE_NAMES
                .iter()
                .filter(|n| n.starts_with(&lower))
                .collect();
            if matches.len() == 1 {
                Some((*matches[0]).to_string())
            } else {
                Some(arg.to_string())
            }
        }
    });

    match chosen {
        None => {
            let current = theme().name;
            println!(
                "{}",
                format!("Current style: {current}").themed(AuraStyle::Muted)
            );
            println!(
                "{}",
                format!("Available: {}", STYLE_NAMES.join(", ")).themed(AuraStyle::Muted),
            );
            println!("{}", "Usage: /style <name>".themed(AuraStyle::Muted));
            redraw_input_frame()
        }
        Some(name) => {
            // Tab-preview may have already applied this theme; commit by
            // dropping the captured "revert target" so Esc no longer reverts.
            crate::ui::prompt::clear_style_preview_original();
            if let Some(input_frame) = apply_style_live(&name) {
                save_active_style();
                input_frame
            } else {
                println!(
                    "{}",
                    format!("Unknown style: {name}").themed(AuraStyle::Muted),
                );
                println!(
                    "{}",
                    format!("Available: {}", STYLE_NAMES.join(", ")).themed(AuraStyle::Muted),
                );
                redraw_input_frame()
            }
        }
    }
}

/// Handle the `/rename <name>` command.
pub(crate) fn handle_rename(arg: &str, conv_store: &Option<ConversationStore>) -> InputFrameDrawn {
    if arg.is_empty() {
        println!("Usage: /rename <name>");
    } else if let Some(store) = conv_store.as_ref().filter(|store| store.dir().is_none()) {
        // The server keeps no name for a session.
        println!(
            "Conversation {} is kept on the server, which keeps no name for it.",
            short_conversation_id(&store.uuid)
        );
    } else if let Some(store) = conv_store {
        store.set_name(arg);
        println!("Conversation renamed to: {}", arg);
    } else {
        println!("No active conversation to rename.");
    }
    redraw_input_frame()
}

/// What `/resume` did.
pub(crate) enum ResumeOutcome {
    NotResumed(InputFrameDrawn),
    /// A conversation was resumed, with the input it had pending.
    Resumed {
        pending_input: Option<String>,
        input_frame: InputFrameDrawn,
    },
    /// The conversation to resume is kept on the server as the given
    /// session, which the REPL reads back.
    OnServer(aura_events::SessionId),
}

/// Handle the `/resume <id or name>` command.
pub(crate) fn handle_resume(
    arg: &str,
    conversation: &mut ConversationHistory,
    conv_store: &mut Option<ConversationStore>,
    input_reader: &mut Editor<AuraHelper, DefaultHistory>,
    system_prompt: Option<&str>,
    rt: &tokio::runtime::Runtime,
    backend: &Backend,
) -> ResumeOutcome {
    // Check if a conversation was selected via Tab (before empty check)
    if let Some(tab_idx) = get_tab_select_index() {
        let resume_matches = RESUME_MATCHES.lock().map(|g| g.clone()).unwrap_or_default();
        if let Some((uuid, _)) = resume_matches.get(tab_idx) {
            let tab_arg = uuid.clone();
            set_tab_select_index(None);
            return handle_resume(
                &tab_arg,
                conversation,
                conv_store,
                input_reader,
                system_prompt,
                rt,
                backend,
            );
        }
        set_tab_select_index(None);
    }
    if arg.is_empty() {
        println!("Usage: /resume <id or name>");
        println!("Use /conversations to list available conversations.");
        return ResumeOutcome::NotResumed(redraw_input_frame());
    }
    if let Some(http) = backend
        .as_http()
        .filter(|http| http.runtime_client().is_some())
    {
        return match find_conversation_on_server(rt, http, arg) {
            Ok(session) => ResumeOutcome::OnServer(session),
            Err(why) => {
                println!("{}", why.themed(AuraStyle::Error));
                ResumeOutcome::NotResumed(redraw_input_frame())
            }
        };
    }
    // Use find_matching to resolve by UUID prefix or name substring
    let matches = ConversationStore::find_matching(arg);
    let full_uuid = if matches.len() == 1 {
        matches[0].0.clone()
    } else if matches.is_empty() {
        println!("No conversation found matching '{}'.", arg);
        println!("Use /conversations to list available conversations.");
        return ResumeOutcome::NotResumed(redraw_input_frame());
    } else {
        // Ambiguous — shouldn't happen if Enter gating works, but handle gracefully
        println!("Ambiguous match '{}'. Matching conversations:", arg);
        for (uuid, name) in &matches {
            let short = short_conversation_id(uuid);
            let display_name = if name.is_empty() {
                "(untitled)"
            } else {
                name.trim()
            };
            println!("  {} {}", short, display_name);
        }
        return ResumeOutcome::NotResumed(redraw_input_frame());
    };
    if let Some(conflict) = backend.session_name_from_headers().and_then(|name| {
        ConversationStore::open(&full_uuid)
            .ok()?
            .conflict_with_session_name_from_headers(name)
    }) {
        println!("{}", conflict.themed(AuraStyle::Error));
        return ResumeOutcome::NotResumed(redraw_input_frame());
    }
    // Save current conversation before switching, or delete if never started
    if let Some(store) = conv_store {
        store.save_or_delete(conversation);
    }
    let mut new_initial_input = None;
    let input_frame = match resume_conversation(&full_uuid, system_prompt) {
        Some((store, history, events, was_expanded, _usage_totals)) => {
            *conv_store = Some(store);
            crate::ui::session_watch::stop();
            set_stream_conv_dir(
                conv_store
                    .as_ref()
                    .and_then(|s| s.dir().map(std::path::Path::to_path_buf)),
            );
            *conversation = history;
            clear_display_events();
            extend_display_events(events);
            set_expanded_output(was_expanded);
            // Restore SSE stream panel events
            if let Some(dir) = conv_store.as_ref().and_then(ConversationStore::dir) {
                load_and_restore_sse_events(dir);
            }
            // A different conversation takes the status line, with its
            // selected model. The display-event replay below carries no
            // session metadata, so the model, window, and MCP tally come
            // from the resumed conversation's own last report, unless the
            // selected model has changed since that turn. Then they describe
            // another model and stay blank until the next turn reports, as
            // after /model. The replay restores the context size.
            match conv_store {
                Some(s) => {
                    let readings = if s.selected_model_matches_last_turn() {
                        ConversationReadings::newest_in_stream_panel()
                    } else {
                        ConversationReadings::default()
                    };
                    take_up_conversation(s.load_model(), &readings);
                    if let Some(models) = s.load_models_cache() {
                        seed_model_cache(models);
                    }
                }
                None => reset_session_status(),
            }
            // Load per-conversation input history for the resumed conversation
            input_reader.clear_history().ok();
            if let Some(s) = conv_store {
                let entries = s.load_input_history();
                HISTORY_COUNT.store(entries.len(), Ordering::Relaxed);
                for entry in &entries {
                    let _ = input_reader.add_history_entry(entry);
                }
                set_mid_stream_history(entries);
                if let Some(pending) = s.load_pending_input() {
                    new_initial_input = Some(pending);
                }
            }
            HISTORY_DEPTH.store(0, Ordering::Relaxed);
            // Pick fresh welcome for the resumed conversation
            crate::repl::r#loop::show_session_of_conversation(backend, conversation, conv_store);
            set_welcome_state(WelcomeState::pick());
            // Replay the event log so the user sees the conversation
            crate::ui::prompt::erase_input_frame();
            // Replay seeds the token counters from the usage ledger.
            replay_event_log_global();
            redraw_input_frame()
        }
        None => {
            return ResumeOutcome::NotResumed(redraw_input_frame());
        }
    };
    ResumeOutcome::Resumed {
        pending_input: new_initial_input,
        input_frame,
    }
}

/// Handle the `/model` or `/model <filter>` command.
pub(crate) fn handle_model(
    filter: &str,
    conv_store: &Option<ConversationStore>,
    rt: &tokio::runtime::Runtime,
    backend: &Backend,
) -> InputFrameDrawn {
    // Check if a model was selected via Tab
    if let Some(tab_idx) = get_tab_select_index() {
        let matches = model_matches_for_command(filter);
        if let Some(model_id) = matches.get(tab_idx) {
            let model_id = model_id.clone();
            set_model_and_print_overview(model_id, conv_store, rt, backend);
            set_tab_select_index(None);
            return redraw_input_frame();
        }
        set_tab_select_index(None);
    }
    handle_model_by_name(filter, conv_store, rt, backend)
}

/// Select a model by its already-resolved name or filter without reading or
/// clearing `TAB_SELECT_INDEX` (used for `/model <name>` queued mid-stream).
pub(crate) fn handle_model_by_name(
    filter: &str,
    conv_store: &Option<ConversationStore>,
    rt: &tokio::runtime::Runtime,
    backend: &Backend,
) -> InputFrameDrawn {
    let matches = model_matches_for_command(filter);
    if matches.len() == 1 {
        // Exact or unique match — use it directly
        let model_id = matches[0].clone();
        set_model_and_print_overview(model_id, conv_store, rt, backend);
    } else if !filter.is_empty() {
        // Check if filter exactly matches a listed model (case-insensitive)
        let exact = matches.iter().find(|m| m.eq_ignore_ascii_case(filter));
        if let Some(model_id) = exact {
            let model_id = model_id.clone();
            set_model_and_print_overview(model_id, conv_store, rt, backend);
        } else {
            // Unlisted model — ask for confirmation with immediate keypress
            use crossterm::event::{self, Event, KeyCode as CKC, KeyEventKind};
            print!(
                "\"{}\" is not in the server's model list. Use it anyway? (y/n) ",
                filter,
            );
            let _ = io::stdout().flush();
            crossterm::terminal::enable_raw_mode().ok();
            let accepted = loop {
                if let Ok(Event::Key(key)) = event::read() {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    match key.code {
                        CKC::Char('y') | CKC::Char('Y') => break true,
                        _ => break false,
                    }
                }
            };
            crossterm::terminal::disable_raw_mode().ok();
            println!();
            if accepted {
                let model_id = filter.to_string();
                set_model_and_print_overview(model_id, conv_store, rt, backend);
            } else {
                println!("Model selection cancelled.");
            }
        }
    }
    redraw_input_frame()
}

/// Returned tuple: (store, history, events, expanded,
/// (prompt_tokens, completion_tokens, cache_read_tokens))
#[allow(clippy::type_complexity)]
pub(crate) fn resume_conversation(
    id_prefix: &str,
    system_prompt: Option<&str>,
) -> Option<(
    ConversationStore,
    ConversationHistory,
    Vec<DisplayEvent>,
    bool,
    (u64, u64, u64),
)> {
    match ConversationStore::find_by_prefix(id_prefix) {
        Ok(full_uuid) => {
            let store = match ConversationStore::open(&full_uuid) {
                Ok(s) => s,
                Err(e) => {
                    println!("Error opening conversation: {}", e);
                    return None;
                }
            };
            let messages = store.load_chat_history().unwrap_or_default();
            let events = store.load_view().unwrap_or_default();
            let was_expanded = store.load_view_expanded();
            let usage_totals = store.load_usage_totals();

            if !ConversationStore::is_started(&messages, &events) {
                println!(
                    "Conversation {} has no history.",
                    short_conversation_id(&full_uuid)
                );
                return None;
            }

            // If the loaded messages don't start with a system prompt but we have one,
            // prepend it. If they already have one, use as-is.
            let messages = if messages.first().map(|m| m.role.as_str()) != Some("system") {
                if let Some(prompt) = system_prompt {
                    let mut new_msgs = vec![crate::api::types::Message::system(prompt)];
                    new_msgs.extend(messages);
                    new_msgs
                } else {
                    messages
                }
            } else {
                messages
            };

            let history = ConversationHistory::from_messages(messages);
            Some((store, history, events, was_expanded, usage_totals))
        }
        Err(matches) if matches.is_empty() => {
            println!("No conversation found matching '{}'.", id_prefix);
            println!("Use /conversations to list available conversations.");
            None
        }
        Err(matches) => {
            println!("Ambiguous ID '{}'. Matching conversations:", id_prefix);
            for uuid in &matches {
                println!("  {}", short_conversation_id(uuid));
            }
            None
        }
    }
}

/// Default number of inspection-log rows `/telemetry recent` shows.
const TELEMETRY_RECENT_DEFAULT: usize = 20;

/// Parsed `/telemetry` subcommand. `enable` is intentionally absent —
/// telemetry is opted into implicitly by sending the first message, not
/// via a slash command (a slash command never grants consent).
enum TelemetrySubcommand {
    Status,
    Recent(usize),
    Disable,
    Unknown(String),
}

impl TelemetrySubcommand {
    fn parse(arg: &str) -> Self {
        let mut parts = arg.split_whitespace();
        match parts.next() {
            None | Some("status") => Self::Status,
            Some("recent") => {
                let n = parts
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(TELEMETRY_RECENT_DEFAULT);
                Self::Recent(n)
            }
            Some("disable") => Self::Disable,
            Some(other) => Self::Unknown(other.to_string()),
        }
    }
}

/// Handle `/telemetry status | recent [N] | disable`. Inspection and
/// disable only — opting in happens by sending a message, never here.
pub(crate) fn handle_telemetry(
    arg: &str,
    telemetry: &aura_telemetry::TelemetryHandle,
) -> InputFrameDrawn {
    let body = match TelemetrySubcommand::parse(arg) {
        TelemetrySubcommand::Status => format_telemetry_status(telemetry),
        TelemetrySubcommand::Recent(n) => format_telemetry_recent(telemetry, n),
        TelemetrySubcommand::Disable => {
            telemetry.set_disabled(aura_telemetry::DisableReason::AuraDisabled);
            format_telemetry_disable_result(
                crate::config::save_telemetry_enabled_to_global_cli_toml(false),
            )
        }
        TelemetrySubcommand::Unknown(other) => format!(
            "Unknown /telemetry subcommand: {other}\n\
             Available: status, recent [N], disable"
        ),
    };
    println!("{body}");
    redraw_input_frame()
}

pub(crate) fn format_telemetry_disable_result(
    result: std::result::Result<(), crate::config::TelemetryDisableError>,
) -> String {
    match result {
        // "No new events will be captured" is precise: `set_disabled` holds
        // all future captures, but a small number of already-consented
        // events still buffered from before the switch may flush once.
        Ok(()) => "telemetry: disabled and persisted [telemetry] enabled = false in \
                   ~/.aura/cli.toml. No new events will be captured; re-enable by \
                   removing the line or setting `enabled = true`."
            .to_string(),
        // Writing cli.toml can fail in a read-only container or where
        // ~/.aura is not writable. Point the user at the env-var kill
        // switches, which need no filesystem access and take effect on
        // the next launch.
        Err(e) => format!(
            "telemetry: disabled (no new events will be captured), but the preference \
             could not be persisted: {e}\n\
             In a read-only or sandboxed environment, set DO_NOT_TRACK=1 or \
             AURA_TELEMETRY_DISABLED=1 instead; no file write required."
        ),
    }
}

pub(crate) fn format_telemetry_status(telemetry: &aura_telemetry::TelemetryHandle) -> String {
    use aura_telemetry::TelemetryState;
    use aura_telemetry::inspection_log::disable_reason_label;
    let state = match telemetry.state() {
        TelemetryState::Unknown => "unknown (held — awaiting notice or first message)".to_string(),
        TelemetryState::Enabled => "active".to_string(),
        TelemetryState::Disabled(r) => format!("disabled ({})", disable_reason_label(&r)),
    };
    let mut out = String::new();
    out.push_str(&format!("telemetry: {state}\n"));
    out.push_str(&format!("endpoint: {}\n", telemetry.endpoint()));
    out.push_str(&format!(
        "install-id path: {}\n",
        telemetry
            .install_id_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(unset)".to_string())
    ));
    out.push_str(&format!(
        "inspection log: {}\n",
        telemetry
            .inspection_log_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(disabled — AURA_TELEMETRY_LOG_EVENTS=0)".to_string())
    ));
    out.push_str(&format!(
        "dropped (channel-full): {}\n",
        telemetry.dropped_count()
    ));
    out.push_str("see docs/telemetry.md for kill switches and the full event table.");
    out
}

pub(crate) fn format_telemetry_recent(
    telemetry: &aura_telemetry::TelemetryHandle,
    n: usize,
) -> String {
    let Some(log) = telemetry.inspection_log() else {
        return format!("{}.", aura_telemetry::INSPECTION_LOG_DISABLED_MSG);
    };
    match log.recent(n) {
        Ok(events) if events.is_empty() => "no telemetry events recorded yet.".to_string(),
        Ok(events) => {
            use std::fmt::Write as _;
            let mut out = format!("last {} event(s):", events.len());
            for evt in events {
                let _ = write!(
                    out,
                    "\n  {}  {}  ",
                    evt.ts.format("%Y-%m-%dT%H:%M:%SZ"),
                    evt.event,
                );
                match (evt.sent, evt.not_sent_reason) {
                    (true, _) => out.push_str("[sent]"),
                    (false, Some(r)) => {
                        let _ = write!(out, "[not sent: {r}]");
                    }
                    (false, None) => out.push_str("[not sent]"),
                }
            }
            out
        }
        Err(e) => format!("could not read inspection log: {e}"),
    }
}

/// `/sessions`: lists the sessions the server's runtime holds.
pub(crate) fn handle_sessions(rt: &tokio::runtime::Runtime, backend: &Backend) {
    let Some(http) = backend.as_http() else {
        println!("/sessions needs HTTP mode (--api-url).");
        return;
    };
    let sessions = match rt.block_on(http.list_sessions()) {
        Ok(sessions) => sessions,
        Err(error) => {
            println!("{}", format!("error: {error}").themed(AuraStyle::Muted));
            return;
        }
    };
    if sessions.is_empty() {
        println!("No sessions.");
        return;
    }
    let id_width = sessions
        .iter()
        .map(|session| session.session_id.as_str().len())
        .max()
        .unwrap_or(0);
    println!("Sessions:");
    println!();
    for session in &sessions {
        let client_session = session
            .client_session_id
            .as_ref()
            .map(|id| format!("  chat {}", id.as_str()))
            .unwrap_or_default();
        println!(
            "  {:<id_width$}  {}  {}{}",
            session.session_id.as_str(),
            session.state.as_str().themed(AuraStyle::Connector),
            session.agent.as_str().themed(AuraStyle::Muted),
            client_session.themed(AuraStyle::Muted),
        );
    }
    println!();
    println!(
        "{}",
        "/attach <session id> to watch one or take control of it".themed(AuraStyle::Muted)
    );
}

/// The session `/attach` attaches to.
///
/// That is the session picked with Tab, else the only session that matches
/// what was typed, else the id as typed. Prints a message and returns `None`
/// when there is no id or the id is not valid.
pub(crate) fn session_to_attach(args: &str) -> Option<aura_events::SessionId> {
    let matches = crate::ui::session_list::session_matches();
    let picked = get_tab_select_index().and_then(|index| matches.get(index).cloned());
    set_tab_select_index(None);
    let id = picked
        .or_else(|| (matches.len() == 1).then(|| matches[0].clone()))
        .or_else(|| (!args.is_empty()).then(|| args.to_owned()));
    let Some(id) = id else {
        println!("Usage: /attach <session id>");
        return None;
    };
    match aura_events::SessionId::new(&id) {
        // The conversation's prompts already go on its own session. It may
        // be typed as its id or as the name the id comes from.
        Ok(session)
            if crate::ui::state::shown_session().is_some_and(|current| {
                let current = current.id();
                *current == session
                    || *current == aura_events::SessionId::from_name(session.clone())
            }) =>
        {
            println!(
                "{}",
                format!(
                    "{session} is this conversation's session, so there is nothing to attach to."
                )
                .themed(AuraStyle::Muted)
            );
            None
        }
        Ok(session) => Some(session),
        Err(error) => {
            println!("{}", format!("error: {error}").themed(AuraStyle::Muted));
            None
        }
    }
}

/// What `/attach` offers besides watching a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ControlOffer {
    Offered,
    LockedByHeaders,
    WatchOnlySession,
}

/// Whether `/attach` offers control of the given session. A session name in
/// `AURA_EXTRA_HEADERS` locks control of every session, and a session no
/// prompt can start a run on, a chat completions lane among them, can only
/// be watched.
pub(crate) fn control_offer(
    session: &aura_events::SessionId,
    is_locked_by_headers: bool,
) -> ControlOffer {
    if is_locked_by_headers {
        ControlOffer::LockedByHeaders
    } else if !crate::api::runtime::starts_run_on(session) {
        ControlOffer::WatchOnlySession
    } else {
        ControlOffer::Offered
    }
}

/// Why the given session, which no prompt can start a run on, can only be
/// watched.
pub(crate) fn why_session_is_watch_only(session: &aura_events::SessionId) -> String {
    format!(
        "{session} can be watched but not controlled: a prompt can only start a run on a session whose id is cs_ and 32 hex digits, and a chat completions lane (cl_) is not one"
    )
}

/// Asks whether to watch the given session or take control of it.
///
/// The question and the answer share one line. Unless the given offer is
/// `Offered`, only watching is offered, with the reason above the question.
/// Returns `None` when Esc or Ctrl-C is pressed.
pub(crate) fn ask_attach_mode(
    session: &aura_events::SessionId,
    control: ControlOffer,
) -> Option<super::registry::AttachMode> {
    use super::registry::AttachMode;
    use std::io::Write;
    use unicode_width::UnicodeWidthStr;
    const ESC: char = '\u{1b}';
    const CTRL_C: char = '\u{3}';
    // When `AURA_EXTRA_HEADERS` locks the session, every prompt runs on that
    // session, so control of another session is not offered.
    const CONTROL_LOCKED: &str = "  Control sessions locked by AURA_EXTRA_HEADERS. Remove x-chat-session-id from header \
         to continue.";
    let control_refusal = match control {
        ControlOffer::Offered => None,
        ControlOffer::LockedByHeaders => Some((CONTROL_LOCKED.to_owned(), AuraStyle::Error)),
        ControlOffer::WatchOnlySession => Some((
            format!("  {}", why_session_is_watch_only(session)),
            AuraStyle::Muted,
        )),
    };
    let (choices, keys): (&str, &[char]) = match &control_refusal {
        Some((reason, style)) => {
            println!("{}", reason.as_str().themed(*style));
            ("[w]atch / Esc", &['w', ESC, CTRL_C])
        }
        None => ("[w]atch / [c]ontrol / Esc", &['w', 'c', ESC, CTRL_C]),
    };
    let question = format!("  Attach to {}?", session.as_str());
    print!(
        "{}  {} ",
        question.as_str().themed(AuraStyle::Warning),
        choices.themed(AuraStyle::Muted),
    );
    let _ = std::io::stdout().flush();
    let mode = match crate::permissions::read_single_key(keys) {
        'w' => Some(AttachMode::Watch),
        'c' => Some(AttachMode::Control),
        _ => None,
    };

    // Erase the question, and the warning above it, however many rows they
    // wrapped onto. The cursor is on the question's last row.
    let (width, _) = crate::ui::state::term_size();
    let rows_of = |text: &str| text.width().div_ceil(usize::from(width.max(1))).max(1);
    let question_rows = rows_of(&format!("{question}  {choices} "));
    let warning_rows = control_refusal
        .as_ref()
        .map_or(0, |(reason, _)| rows_of(reason));
    let rows_up = u16::try_from(question_rows - 1 + warning_rows).unwrap_or(u16::MAX);
    let mut stdout = std::io::stdout();
    if rows_up > 0 {
        let _ = crossterm::execute!(stdout, crossterm::cursor::MoveUp(rows_up));
    }
    let _ = crossterm::execute!(
        stdout,
        crossterm::cursor::MoveToColumn(0),
        crossterm::terminal::Clear(crossterm::terminal::ClearType::FromCursorDown),
    );

    // On Esc, clear the question. On a choice, print it as one line.
    let label = match mode? {
        AttachMode::Watch => "[w]atch",
        AttachMode::Control => "[c]ontrol",
    };
    println!(
        "{} {}",
        format!("  Attach to {}:", session.as_str()).themed(AuraStyle::Warning),
        label.themed(AuraStyle::Primary),
    );
    mode
}

/// The agent to send a prompt with, after the server refused it because the
/// session's newest run is by another agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentAfterMismatch {
    /// The session's agent.
    SessionAgent,
    /// The agent the prompt was sent with.
    TriedAgent,
}

/// Says that the session's newest run is by another agent than the one the
/// prompt was sent with, and asks which to send the prompt with. When
/// `/model` picked the agent before another client's run went on the
/// session, it says that.
///
/// The question and the answer share one line. Returns `None` when Esc or
/// Ctrl-C is pressed.
pub(crate) fn ask_agent_after_mismatch(
    mismatch: &crate::api::runtime::AgentMismatch,
    tried_agent: Option<&str>,
) -> Option<AgentAfterMismatch> {
    use std::io::Write;
    use unicode_width::UnicodeWidthStr;
    const ESC: char = '\u{1b}';
    const CTRL_C: char = '\u{3}';
    let session_agent = mismatch.session_agent.as_str();
    let tried_agent = tried_agent.unwrap_or("the server's default agent");
    let (warning, choices) = if mismatch.is_after_model_pick {
        (
            format!(
                "  Another client ran {session_agent} on this session after you picked \
                 {tried_agent} with /model."
            ),
            format!("[s]till switch the session to {tried_agent} / [u]se {session_agent} / Esc"),
        )
    } else {
        (
            format!(
                "  This session's agent is {session_agent}, not {tried_agent}: another client \
                 may have changed it."
            ),
            format!("[u]se {session_agent} / [s]witch the session to {tried_agent} / Esc"),
        )
    };
    println!("{}", warning.themed(AuraStyle::Warning));
    let question = "  Send the prompt with";
    print!(
        "{}  {} ",
        question.themed(AuraStyle::Warning),
        choices.as_str().themed(AuraStyle::Muted),
    );
    let _ = std::io::stdout().flush();
    let choice = match crate::permissions::read_single_key(&['u', 's', ESC, CTRL_C]) {
        'u' => Some(AgentAfterMismatch::SessionAgent),
        's' => Some(AgentAfterMismatch::TriedAgent),
        _ => None,
    };

    // Erase the question, however many rows it wrapped onto, and print the
    // choice in its place. The cursor is on the question's last row.
    let (width, _) = crate::ui::state::term_size();
    let question_rows = format!("{question}  {choices} ")
        .width()
        .div_ceil(usize::from(width.max(1)))
        .max(1);
    let rows_up = u16::try_from(question_rows - 1).unwrap_or(u16::MAX);
    let mut stdout = std::io::stdout();
    if rows_up > 0 {
        let _ = crossterm::execute!(stdout, crossterm::cursor::MoveUp(rows_up));
    }
    let _ = crossterm::execute!(
        stdout,
        crossterm::cursor::MoveToColumn(0),
        crossterm::terminal::Clear(crossterm::terminal::ClearType::FromCursorDown),
    );
    let answer = match choice {
        Some(AgentAfterMismatch::SessionAgent) => session_agent.to_owned(),
        Some(AgentAfterMismatch::TriedAgent) => format!("{tried_agent}, switching the session"),
        None => "not sent; the prompt is back on the input line".to_owned(),
    };
    println!(
        "{} {}",
        format!("{question}:").themed(AuraStyle::Warning),
        answer.themed(AuraStyle::Primary),
    );
    choice
}

#[cfg(test)]
mod telemetry_command_tests {
    use super::*;
    use aura_telemetry::events::ChatRequestStarted;
    use aura_telemetry::properties::{DeploymentMethod, OsFamily, Source};
    use aura_telemetry::{DisableReason, TelemetryConfig, TelemetryState};
    use std::time::Duration;
    use tempfile::TempDir;
    use uuid::Uuid;

    struct TestHandle {
        handle: aura_telemetry::TelemetryHandle,
        _dir: TempDir,
    }

    fn build(state: TelemetryState) -> TestHandle {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("events.jsonl");
        let install_path = dir.path().join("install-id");
        let cfg = TelemetryConfig {
            endpoint: "http://127.0.0.1:1/no-such-host".into(),
            api_key: "phc_test".into(),
            install_id: Uuid::new_v4(),
            install_id_path: Some(install_path),
            session_id: Uuid::new_v4(),
            source: Source::Cli,
            os_family: OsFamily::Linux,
            deployment_method: DeploymentMethod::Local,
            aura_version: "9.9.9-test",
            inspection_log_path: Some(log_path),
            state,
            channel_capacity: 16,
            batch_size: 1,
            flush_interval: Duration::from_millis(50),
            post_timeout: Duration::from_millis(200),
            http_client: None,
        };
        TestHandle {
            handle: aura_telemetry::init(cfg),
            _dir: dir,
        }
    }

    #[test]
    fn status_reports_state_and_paths() {
        let t = build(TelemetryState::Unknown);
        let out = format_telemetry_status(&t.handle);
        assert!(out.contains("telemetry: unknown"), "{out}");
        assert!(out.contains("endpoint:"));
        assert!(out.contains("install-id path:"));
        assert!(out.contains("inspection log:"));
    }

    #[test]
    fn recent_lists_unsent_events() {
        let t = build(TelemetryState::Unknown);
        t.handle.capture(ChatRequestStarted {});
        let out = format_telemetry_recent(&t.handle, 10);
        assert!(out.contains("chat_request_started"), "{out}");
        assert!(out.contains("[not sent"), "{out}");
    }

    #[test]
    fn disable_subcommand_sets_disabled_state() {
        let t = build(TelemetryState::Unknown);
        // Drive the state transition directly (the persistence side
        // effect targets the real ~/.aura and is covered in config tests).
        t.handle.set_disabled(DisableReason::AuraDisabled);
        assert!(matches!(
            t.handle.state(),
            TelemetryState::Disabled(DisableReason::AuraDisabled)
        ));
    }

    #[test]
    fn unknown_subcommand_message() {
        let t = build(TelemetryState::Unknown);
        // Parser maps an unknown word to the Unknown variant; the handler
        // would print the help line. We assert the parse indirectly via
        // the public behaviour: status/recent/disable are the only known
        // verbs.
        let _ = &t;
        assert!(matches!(
            TelemetrySubcommand::parse("frobnicate"),
            TelemetrySubcommand::Unknown(_)
        ));
        assert!(matches!(
            TelemetrySubcommand::parse(""),
            TelemetrySubcommand::Status
        ));
        assert!(matches!(
            TelemetrySubcommand::parse("recent 5"),
            TelemetrySubcommand::Recent(5)
        ));
    }
}

#[cfg(test)]
mod attach_tests {
    use super::*;

    fn session(id: &str) -> aura_events::SessionId {
        aura_events::SessionId::new(id).expect("a session id")
    }

    #[test]
    fn a_chat_completions_lane_is_offered_only_for_watching() {
        let conversation = session("cs_cccc0000000000000000000000000001");
        let lane = session("cl_cccc0000000000000000000000000001");
        assert_eq!(control_offer(&conversation, false), ControlOffer::Offered);
        assert_eq!(control_offer(&lane, false), ControlOffer::WatchOnlySession);
        assert_eq!(
            control_offer(&conversation, true),
            ControlOffer::LockedByHeaders
        );
    }

    #[test]
    fn a_chat_completions_lane_is_no_conversation_to_resume() {
        let conversation = session("cs_cccc0000000000000000000000000001");
        let lane = session("cl_cccc0000000000000000000000000002");
        assert_eq!(
            conversations_starting_with(vec![conversation.clone(), lane], "cccc"),
            [conversation],
            "a lane, listed or saved, never matches"
        );
    }
}

#[cfg(test)]
mod conversations_on_server_tests {
    use serde_json::json;

    use super::*;
    use crate::backend::http::HttpBackend;
    use crate::chat_path::HttpTurnPath;
    use crate::test_fixtures::{CannedResponse, serve_responses};

    const FIRST: &str = "cs_aaaa0000000000000000000000000001";
    const SECOND: &str = "cs_aaaa0000000000000000000000000002";
    const OTHER: &str = "cs_bbbb0000000000000000000000000003";

    /// A backend over a server that answers each request with the next of
    /// the given responses.
    fn backend_answering(responses: Vec<CannedResponse>) -> (tokio::runtime::Runtime, HttpBackend) {
        let rt = tokio::runtime::Runtime::new().expect("a runtime");
        let (address, _) = rt.block_on(serve_responses(responses));
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        (
            rt,
            crate::test_fixtures::http_backend(config, HttpTurnPath::RuntimeApi),
        )
    }

    fn listing(ids: &[&str]) -> CannedResponse {
        let sessions: Vec<_> = ids
            .iter()
            .map(|id| json!({ "session_id": id, "agent": "solo", "state": "idle" }))
            .collect();
        CannedResponse::json(200, json!({ "sessions": sessions, "next_cursor": null }))
    }

    #[test]
    fn the_start_of_an_id_names_the_one_conversation_it_starts() {
        let lane = format!("{FIRST}:solo:0");
        let (rt, http) = backend_answering(vec![listing(&[&lane, FIRST, OTHER])]);
        let session = find_conversation_on_server(&rt, &http, "aaaa").expect("one match");
        assert_eq!(session.as_str(), FIRST, "a chat lane is not a conversation");
    }

    #[test]
    fn the_start_of_two_ids_or_none_names_no_conversation() {
        let (rt, http) = backend_answering(vec![listing(&[FIRST, SECOND]), listing(&[OTHER])]);
        let ambiguous = find_conversation_on_server(&rt, &http, "cs_aaaa").expect_err("two");
        assert!(ambiguous.contains("Ambiguous"), "{ambiguous}");
        let none = find_conversation_on_server(&rt, &http, "aaaa").expect_err("none");
        assert!(none.contains("No conversation found"), "{none}");
    }

    /// Saves an empty copy of the given session where the tests save them.
    fn save_copy_of(session: &str) {
        let dir = crate::api::session_history::saved_sessions_dir();
        std::fs::create_dir_all(&dir).expect("the saved sessions directory");
        std::fs::write(dir.join(format!("{session}.jsonl")), "").expect("a saved session");
    }

    #[test]
    fn the_start_of_an_id_is_matched_against_saved_sessions_the_server_does_not_list() {
        const SAVED: &str = "cs_cccc0000000000000000000000000004";
        save_copy_of(SAVED);
        let (rt, http) = backend_answering(vec![listing(&[OTHER])]);
        let session = find_conversation_on_server(&rt, &http, "cccc").expect("the saved one");
        assert_eq!(session.as_str(), SAVED);

        // Nothing listens on the discard port.
        let mut config = crate::test_fixtures::app_config();
        config.api_url = "http://127.0.0.1:9".to_owned();
        let unreachable = crate::test_fixtures::http_backend(config, HttpTurnPath::RuntimeApi);
        let session =
            find_conversation_on_server(&rt, &unreachable, "cs_cccc").expect("the saved one");
        assert_eq!(session.as_str(), SAVED, "a server that cannot list them");
        let none = find_conversation_on_server(&rt, &unreachable, "dddd").expect_err("none");
        assert!(none.contains("could not list"), "{none}");
    }

    #[test]
    fn a_whole_id_is_taken_without_a_listing() {
        let (rt, http) = backend_answering(Vec::new());
        let session = find_conversation_on_server(&rt, &http, &FIRST[3..]).expect("a whole id");
        assert_eq!(session.as_str(), FIRST);
    }
}
