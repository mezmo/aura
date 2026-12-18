// ---------------------------------------------------------------------------
// Mid-stream input handling (drain_stdin, render_input_line, poll_input)
// ---------------------------------------------------------------------------

use crossterm::cursor;
use crossterm::execute;
use crossterm::terminal;

use crate::theme::{AuraStyle, Themed};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::event_replay::{list_conversations, print_help, replay_event_log_global};
use super::input_frame::{erase_input_frame, input_row_while_watching, redraw_input_frame};
use super::input_hint::update_input_hint;
use super::state::{
    CTRLC_HINT_VISIBLE, CTRLC_STOPS_WATCHING, EXPANDED_OUTPUT, IS_ESC_IGNORED, IS_WATCHING_SESSION,
    LAST_ANIM_LINES, MID_STREAM_HISTORY, MID_STREAM_HISTORY_POS, MID_STREAM_SAVED_INPUT,
    PROCESSING, QUEUED_INPUT, RESUME_MATCHES, SIGINT_RECEIVED, STYLE_MATCHES, add_pending_command,
    capture_style_preview_original, clear_style_preview_original, get_model_matches,
    get_selected_model, get_tab_select_index, lock_term, set_queued_input, set_tab_select_index,
    term_size,
};
use super::status_bar::{handle_ctrlc, reset_ctrlc_state, update_status_bar};
use super::stream_panel::{
    at_stream_top, clear_stream_panel_in_place, enter_stream_focus, exit_stream_focus,
    is_stream_panel_focused, is_stream_panel_visible, scroll_stream_down, scroll_stream_page_down,
    scroll_stream_page_up, scroll_stream_up, set_stream_show_all, toggle_stream_expand,
    toggle_stream_panel,
};
use crate::repl::registry::{
    MidStream, PendingCommand, QUEUED_MODEL_COMMAND, QUIT_COMMAND, lookup, split_command,
};

const PROMPT_COLS: usize = 2; // "❯ " occupies 2 display columns

/// Return the styled prompt string for rustyline.
pub fn styled_prompt() -> String {
    format!("{} ", "❯".themed(AuraStyle::Prompt))
}

/// Reprint cached animation lines above the frame after a replay.
fn reprint_cached_anim_lines() {
    if let Ok(lines) = LAST_ANIM_LINES.lock()
        && !lines.0.is_empty()
    {
        println!("{}", lines.0);
        println!("{}", lines.1);
    }
}

// ---------------------------------------------------------------------------
// Mid-stream immediate command execution
// ---------------------------------------------------------------------------

enum ImmediateResult {
    Handled,
    HandledCancel,
    NotHandled,
}

/// Handle a slash command typed while a response streams: run live commands
/// now, defer the rest to the main loop. Non-commands return `NotHandled` so
/// the caller queues them as the next message.
fn execute_immediate_command(input: &str) -> ImmediateResult {
    if !input.starts_with('/') {
        return ImmediateResult::NotHandled;
    }
    let (word, args) = split_command(input);
    match lookup(word) {
        Some(cmd) => match cmd.mid_stream {
            MidStream::Live(run) => {
                run(args);
                ImmediateResult::Handled
            }
            // Run immediately without interrupting the stream when invoked with
            // no arguments; when given an argument (or a Tab-selected model),
            // queue it as a pending command to run in the main loop once the
            // stream finishes without cancelling the stream.
            MidStream::LiveWithoutArgs(run) => {
                let effective_args = if cmd.name == "/model" {
                    let tab_pick =
                        get_tab_select_index().and_then(|i| get_model_matches().get(i).cloned());
                    set_tab_select_index(None);
                    tab_pick.unwrap_or_else(|| args.to_string())
                } else {
                    args.to_string()
                };
                if effective_args.is_empty() {
                    run("");
                } else {
                    let command = if cmd.name == "/model" {
                        &QUEUED_MODEL_COMMAND
                    } else {
                        cmd
                    };
                    add_pending_command(PendingCommand {
                        command,
                        args: effective_args,
                    });
                }
                ImmediateResult::Handled
            }
            MidStream::Defer => {
                let command = PendingCommand {
                    command: cmd,
                    args: args.to_string(),
                };
                let session_taken_up = SESSION_BEING_TAKEN_UP
                    .lock()
                    .ok()
                    .and_then(|session| session.clone());
                match effect_of_deferred_command(command, session_taken_up) {
                    DeferredCommandEffect::StopsTheStream(command) => {
                        add_pending_command(command);
                        ImmediateResult::HandledCancel
                    }
                    DeferredCommandEffect::StopsTheRunOf(session) => {
                        session.stop_its_run();
                        ImmediateResult::Handled
                    }
                    DeferredCommandEffect::WaitsForTheSessionTakenUp(command) => {
                        add_pending_command(command);
                        ImmediateResult::Handled
                    }
                }
            }
            MidStream::Queue => ImmediateResult::NotHandled,
        },
        None => ImmediateResult::NotHandled,
    }
}

/// What a command that runs in the main loop does when it is typed while a
/// response streams or a session is read.
enum DeferredCommandEffect {
    /// Stops the stream or the reading, and runs once it has stopped.
    StopsTheStream(PendingCommand),
    /// Stops the run going on the session being taken up. The reading goes
    /// on, to that run's ending.
    StopsTheRunOf(Arc<SessionBeingTakenUp>),
    /// Runs once the session being read is the conversation.
    WaitsForTheSessionTakenUp(PendingCommand),
}

/// While a take-control or a resume reads a session to make it the
/// conversation, a command typed acts as if the reading had been instant:
/// `/stop` stops the run going on that session now, and another command
/// runs on the session once it is the conversation. Only quitting stops the
/// reading. Otherwise a command stops the stream or the reading, and runs
/// on the conversation as it is.
fn effect_of_deferred_command(
    command: PendingCommand,
    session_taken_up: Option<Arc<SessionBeingTakenUp>>,
) -> DeferredCommandEffect {
    match session_taken_up {
        Some(_) if command.quits() => DeferredCommandEffect::StopsTheStream(command),
        Some(session) if command.stops_the_run_going() => {
            DeferredCommandEffect::StopsTheRunOf(session)
        }
        Some(_) => DeferredCommandEffect::WaitsForTheSessionTakenUp(command),
        None => DeferredCommandEffect::StopsTheStream(command),
    }
}

/// The session a take-control or a resume is reading to make it the
/// conversation, while it reads it.
static SESSION_BEING_TAKEN_UP: Mutex<Option<Arc<SessionBeingTakenUp>>> = Mutex::new(None);

/// A session the CLI reads to make it the conversation, and the client and
/// runtime to reach the server that holds it.
pub(crate) struct SessionBeingTakenUp {
    pub(crate) session: aura_events::SessionId,
    pub(crate) client: crate::api::runtime::RuntimeClient,
    pub(crate) runtime: tokio::runtime::Handle,
}

impl SessionBeingTakenUp {
    /// Reads the commands typed from now on as typed while this session is
    /// taken up, until the returned take-up drops.
    pub(crate) fn begin(self) -> SessionTakeUp {
        if let Ok(mut session) = SESSION_BEING_TAKEN_UP.lock() {
            *session = Some(Arc::new(self));
        }
        SessionTakeUp(())
    }

    /// Cancels the run going on the session, in the background, so the
    /// reading goes on meanwhile. A cancel the server refuses is warned
    /// about on stderr, since the run may keep going.
    fn stop_its_run(&self) {
        let session = self.session.clone();
        let client = self.client.clone();
        self.runtime.spawn(async move {
            stop_run_going_on(&client, &session).await;
        });
    }
}

/// Cancels the run going on the given session, if there is one, as `/stop`
/// asks. A cancel the server refuses is warned about on stderr.
async fn stop_run_going_on(
    client: &crate::api::runtime::RuntimeClient,
    session: &aura_events::SessionId,
) {
    let cancel = client
        .cancel_run_going_on(session, crate::backend::http::CANCEL_REASON)
        .await;
    if let Err(error) = cancel {
        tracing::warn!(%session, %error, "the run going on the session could not be cancelled");
        eprintln!(
            "warning: the run going on {session} could not be stopped and may still be going: {error}"
        );
    }
}

/// The reading of a session to make it the conversation, while it lasts.
pub(crate) struct SessionTakeUp(());

impl Drop for SessionTakeUp {
    fn drop(&mut self) {
        if let Ok(mut session) = SESSION_BEING_TAKEN_UP.lock() {
            *session = None;
        }
    }
}

pub(crate) fn live_stream(_args: &str) {
    clear_stream_panel_in_place();
    toggle_stream_panel();
    erase_input_frame();
    redraw_input_frame();
}

pub(crate) fn live_expand(_args: &str) {
    let expanded = !EXPANDED_OUTPUT.load(Ordering::Relaxed);
    EXPANDED_OUTPUT.store(expanded, Ordering::Relaxed);
    set_stream_show_all(expanded);
    replay_event_log_global();
    reprint_cached_anim_lines();
    redraw_input_frame();
}

pub(crate) fn live_help(_args: &str) {
    replay_event_log_global();
    print_help();
    reprint_cached_anim_lines();
    redraw_input_frame();
}

pub(crate) fn live_conversations(_args: &str) {
    replay_event_log_global();
    list_conversations();
    reprint_cached_anim_lines();
    redraw_input_frame();
}

pub(crate) fn live_model(_args: &str) {
    replay_event_log_global();
    match get_selected_model() {
        Some(m) => println!("Current model: {}", m),
        None => println!("No model selected (using server default)"),
    }
    reprint_cached_anim_lines();
    redraw_input_frame();
}

pub(crate) fn live_style(args: &str) {
    // A tab pick (set by the Tab handler in `drain_stdin`) wins over a typed
    // arg; with neither, the in-progress animation is left untouched. Tab
    // cycling already applied a live preview, so Enter just commits by
    // dropping the captured revert target.
    let tab_pick = get_tab_select_index()
        .and_then(|i| STYLE_MATCHES.lock().ok().and_then(|g| g.get(i).cloned()));
    set_tab_select_index(None);
    clear_style_preview_original();
    let chosen: Option<String> = tab_pick.or_else(|| {
        if args.is_empty() {
            None
        } else {
            let lower = args.to_ascii_lowercase();
            let matches: Vec<&&str> = crate::theme::STYLE_NAMES
                .iter()
                .filter(|n| n.starts_with(&lower))
                .collect();
            if matches.len() == 1 {
                Some((*matches[0]).to_string())
            } else {
                Some(args.to_string())
            }
        }
    });
    if let Some(name) = chosen
        && let Some(t) = crate::theme::theme_by_name(&name)
    {
        crate::theme::set_theme(t);
        replay_event_log_global();
        reprint_cached_anim_lines();
        redraw_input_frame();
        let public_name = crate::theme::theme_public_name(crate::theme::theme());
        if let Err(e) = crate::config::save_style_to_global_cli_toml(public_name) {
            eprintln!("warning: could not persist style to ~/.aura/cli.toml: {e}");
        }
    }
}

// ---------------------------------------------------------------------------
// Mid-stream history navigation
// ---------------------------------------------------------------------------

/// Navigate backward (older) in mid-stream input history.
fn mid_stream_history_up(buf: &mut String) {
    if buf.is_empty()
        && let Ok(mut queued) = QUEUED_INPUT.lock()
        && !queued.is_empty()
    {
        buf.clear();
        buf.push_str(&queued);
        queued.clear();
        render_input_line(buf);
        return;
    }

    let history = match MID_STREAM_HISTORY.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if history.is_empty() {
        return;
    }
    let mut pos = MID_STREAM_HISTORY_POS.lock().unwrap();
    if *pos == 0 {
        return;
    }
    if *pos == history.len()
        && let Ok(mut saved) = MID_STREAM_SAVED_INPUT.lock()
    {
        *saved = buf.clone();
    }
    *pos -= 1;
    buf.clear();
    buf.push_str(&history[*pos]);
    render_input_line(buf);
}

/// Navigate forward (newer) in mid-stream input history.
fn mid_stream_history_down(buf: &mut String) {
    let history = match MID_STREAM_HISTORY.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    let mut pos = MID_STREAM_HISTORY_POS.lock().unwrap();
    if *pos < history.len() {
        *pos += 1;
        buf.clear();
        if *pos == history.len() {
            if let Ok(saved) = MID_STREAM_SAVED_INPUT.lock() {
                buf.push_str(&saved);
            }
        } else {
            buf.push_str(&history[*pos]);
        }
        render_input_line(buf);
    } else if is_stream_panel_visible() {
        enter_stream_focus();
    }
}

// ---------------------------------------------------------------------------
// drain_stdin
// ---------------------------------------------------------------------------

/// Cycle through the active hint matches mid-stream. Mirrors the rustyline
/// TabHandler/ShiftTabHandler so tab completion works the same way during
/// streaming as it does at the prompt. Returns `true` if any matches existed
/// (and the hint was refreshed).
fn mid_stream_cycle_matches(buf: &str, forward: bool) -> bool {
    let match_count = if buf == "/model" || buf.starts_with("/model ") {
        get_model_matches().len()
    } else if buf == "/resume" || buf.starts_with("/resume ") {
        RESUME_MATCHES.lock().map(|g| g.len()).unwrap_or(0)
    } else if buf == "/style" || buf.starts_with("/style ") {
        STYLE_MATCHES.lock().map(|g| g.len()).unwrap_or(0)
    } else {
        return false;
    };
    if match_count == 0 {
        return false;
    }
    let was_first = get_tab_select_index().is_none();
    let next = match (get_tab_select_index(), forward) {
        (Some(idx), true) => (idx + 1) % match_count,
        (None, true) => 0,
        (Some(0), false) | (None, false) => match_count - 1,
        (Some(idx), false) => idx - 1,
    };
    set_tab_select_index(Some(next));
    // Live preview for `/style`: capture original on first Tab so the user
    // could revert (mid-stream Esc cancels the stream itself though, so the
    // commit-on-Enter path is the practical one here). Apply the cycled
    // theme immediately so the user sees what they're about to commit.
    if buf == "/style" || buf.starts_with("/style ") {
        if was_first {
            capture_style_preview_original();
        }
        let name = STYLE_MATCHES.lock().ok().and_then(|g| g.get(next).cloned());
        if let Some(name) = name {
            crate::repl::commands::apply_style_live(&name);
        }
    }
    update_input_hint(buf);
    true
}

/// Whether the given byte after an Esc makes the pair Alt+Backspace.
///
/// A terminal sends Alt+Backspace as Esc and Backspace in one write. Esc
/// followed by any other key is read as Esc, then that key.
fn is_alt_backspace(byte_after_esc: Option<u8>) -> bool {
    matches!(byte_after_esc, Some(0x7F | 0x08))
}

/// Deletes the last word of the input, and any non-word characters after
/// it, as Alt+Backspace does in the input box.
fn delete_last_word(buf: &mut String) {
    let before_trailing = buf.trim_end_matches(|c: char| !c.is_alphanumeric());
    let word_start = before_trailing
        .trim_end_matches(char::is_alphanumeric)
        .len();
    buf.truncate(word_start);
}

/// Drain all available bytes from stdin into the buffer.
/// Returns `true` if a standalone ESC key press was detected.
///
/// While an approval prompt reads the terminal's keys, it drains nothing,
/// so the prompt gets every key typed at it.
pub fn drain_stdin(buf: &mut String) -> bool {
    let Some(_stdin_reads) = crate::ui::state::try_lock_stdin_reads() else {
        return false;
    };
    let mut esc_pressed = false;
    if CTRLC_STOPS_WATCHING.load(Ordering::Relaxed)
        && SIGINT_RECEIVED.swap(false, Ordering::Relaxed)
    {
        esc_pressed = true;
    } else if SIGINT_RECEIVED.swap(false, Ordering::Relaxed) && handle_ctrlc() {
        add_pending_command(PendingCommand {
            command: &QUIT_COMMAND,
            args: String::new(),
        });
        esc_pressed = true;
    }
    #[cfg(unix)]
    {
        let prev_len = buf.len();
        let mut tmp = [0u8; 256];
        loop {
            let n = unsafe {
                libc::read(
                    libc::STDIN_FILENO,
                    tmp.as_mut_ptr() as *mut libc::c_void,
                    tmp.len(),
                )
            };
            if n <= 0 {
                break;
            }
            let bytes = &tmp[..n as usize];
            let mut i = 0;
            while i < bytes.len() {
                let b = bytes[i];
                if b == 0x03 {
                    if CTRLC_STOPS_WATCHING.load(Ordering::Relaxed) {
                        esc_pressed = true;
                    } else if handle_ctrlc() {
                        add_pending_command(PendingCommand {
                            command: &QUIT_COMMAND,
                            args: String::new(),
                        });
                        esc_pressed = true;
                    }
                    i += 1;
                    continue;
                }
                if CTRLC_HINT_VISIBLE.load(Ordering::Relaxed) {
                    reset_ctrlc_state();
                }
                if IS_WATCHING_SESSION.load(Ordering::Relaxed) {
                    // A watched session has no input box, so only Esc does
                    // anything. An escape sequence, such as an arrow key, is
                    // skipped whole.
                    if b == 0x1B && matches!(bytes.get(i + 1), Some(b'[' | b'O')) {
                        i += 2;
                        while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                            i += 1;
                        }
                    } else if b == 0x1B && is_alt_backspace(bytes.get(i + 1).copied()) {
                        i += 1;
                    } else if b == 0x1B {
                        esc_pressed = !IS_ESC_IGNORED.load(Ordering::Relaxed);
                    }
                    i += 1;
                    continue;
                }
                if b == 0x1B {
                    if i + 1 < bytes.len() && (bytes[i + 1] == b'[' || bytes[i + 1] == b'O') {
                        let seq_start = i;
                        i += 2;
                        if bytes.get(seq_start + 1) == Some(&b'[') {
                            while i < bytes.len() && !(bytes[i] >= 0x40 && bytes[i] <= 0x7E) {
                                i += 1;
                            }
                            if i < bytes.len() && bytes[i] == b'B' && (i - seq_start) == 2 {
                                if is_stream_panel_focused() {
                                    scroll_stream_down();
                                } else {
                                    mid_stream_history_down(buf);
                                }
                            }
                            if i < bytes.len() && bytes[i] == b'A' && (i - seq_start) == 2 {
                                if is_stream_panel_focused() {
                                    if at_stream_top() {
                                        exit_stream_focus();
                                    } else {
                                        scroll_stream_up();
                                    }
                                } else {
                                    mid_stream_history_up(buf);
                                }
                            }
                            if i < bytes.len()
                                && bytes[i] == b'~'
                                && bytes.get(seq_start + 2) == Some(&b'6')
                                && is_stream_panel_focused()
                            {
                                scroll_stream_page_down();
                            }
                            if i < bytes.len()
                                && bytes[i] == b'~'
                                && bytes.get(seq_start + 2) == Some(&b'5')
                                && is_stream_panel_focused()
                            {
                                scroll_stream_page_up();
                            }
                            // Shift+Tab — cycle backward through hint matches.
                            if i < bytes.len() && bytes[i] == b'Z' && (i - seq_start) == 2 {
                                mid_stream_cycle_matches(buf, false);
                            }
                            if i < bytes.len() {
                                i += 1;
                            }
                        } else if i < bytes.len() {
                            i += 1;
                        }
                    } else if is_alt_backspace(bytes.get(i + 1).copied()) {
                        // Deletes a word, as in the input box.
                        delete_last_word(buf);
                        i += 2;
                    } else {
                        // Esc does nothing while another client's run is
                        // shown.
                        esc_pressed = !IS_ESC_IGNORED.load(Ordering::Relaxed);
                        i += 1;
                    }
                    continue;
                }
                if b == 0x09 {
                    // Tab — cycle forward through hint matches.
                    mid_stream_cycle_matches(buf, true);
                    i += 1;
                    continue;
                }
                if b == 0x7F || b == 0x08 {
                    buf.pop();
                } else if b == b'?' && buf.is_empty() {
                    update_input_hint("?");
                } else if b == 0x0A || b == 0x0D {
                    if is_stream_panel_focused() {
                        toggle_stream_expand();
                    } else if !buf.is_empty() {
                        match execute_immediate_command(buf.trim()) {
                            ImmediateResult::Handled => {
                                buf.clear();
                            }
                            ImmediateResult::HandledCancel => {
                                buf.clear();
                                esc_pressed = true;
                            }
                            ImmediateResult::NotHandled => {
                                set_queued_input(buf.clone());
                                buf.clear();
                                update_status_bar();
                            }
                        }
                    }
                } else if (0x20..0x7F).contains(&b) {
                    buf.push(b as char);
                }
                i += 1;
            }
        }
        if buf.len() != prev_len {
            update_input_hint(buf);
        }
    }
    esc_pressed
}

/// Render the prompt and input buffer on the current line.
pub fn render_input_line(buf: &str) {
    let mut stdout = io::stdout();
    let (width, _) = term_size();
    let prompt = styled_prompt();
    let available = (width as usize).saturating_sub(PROMPT_COLS);

    let _ = execute!(stdout, cursor::MoveToColumn(0));
    let _ = execute!(stdout, terminal::Clear(terminal::ClearType::CurrentLine));

    if let Some(input_row) = input_row_while_watching() {
        print!("{input_row}");
        let _ = execute!(stdout, cursor::MoveToColumn(0));
    } else if CTRLC_HINT_VISIBLE.load(Ordering::Relaxed) {
        print!(
            "{}{}",
            prompt,
            "Press Ctrl+C again to quit".themed(AuraStyle::Muted)
        );
        let _ = execute!(stdout, cursor::MoveToColumn(PROMPT_COLS as u16));
    } else if available > 1 && buf.len() > available {
        let start = buf.len() - (available - 1);
        print!("{}…{}", prompt, &buf[start..]);
    } else if buf.is_empty()
        && PROCESSING.load(Ordering::Relaxed)
        && QUEUED_INPUT.lock().map(|g| !g.is_empty()).unwrap_or(false)
    {
        let hint = "Press up to edit queued message";
        print!("{}{}", prompt, hint.themed(AuraStyle::Muted));
        let _ = execute!(stdout, cursor::MoveToColumn(PROMPT_COLS as u16));
    } else {
        print!("{}{}", prompt, buf);
    }
    let _ = stdout.flush();
}

/// Make the input line interactive during processing.
pub fn prepare_input_line(input_buf: &Mutex<String>, cancel: Option<&AtomicBool>) {
    if let Ok(mut buf) = input_buf.lock() {
        if drain_stdin(&mut buf)
            && let Some(flag) = cancel
        {
            flag.store(true, Ordering::Relaxed);
        }
        let _term = lock_term();
        render_input_line(&buf);
    }
    if !IS_WATCHING_SESSION.load(Ordering::Relaxed) {
        let _ = execute!(io::stdout(), cursor::Show);
    }
}

/// Poll stdin for new keystrokes and re-render the input line only if new
/// characters arrived.
#[allow(dead_code)]
pub fn poll_input(input_buf: &Mutex<String>, cancel: Option<&AtomicBool>) {
    if let Ok(mut buf) = input_buf.lock() {
        let prev_len = buf.len();
        if drain_stdin(&mut buf)
            && let Some(flag) = cancel
        {
            flag.store(true, Ordering::Relaxed);
        }
        if buf.len() != prev_len {
            render_input_line(&buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::{CannedResponse, serve_responses};

    const SESSION: &str = "cs_4687a6a039fb57c4bb29818011c25f6c";
    const RUN: &str = "01890a5d-ac96-774b-bcce-b302099a8057";

    fn command(name: &str) -> PendingCommand {
        // `lookup` leaves out the commands of the runtime API path, `/stop`
        // among them, outside HTTP mode.
        let command = crate::repl::registry::COMMANDS
            .iter()
            .chain(crate::repl::registry::RUNTIME_COMMANDS)
            .find(|command| command.name == name)
            .expect("a command");
        PendingCommand {
            command,
            args: String::new(),
        }
    }

    fn session_taken_up(api_url: String) -> SessionBeingTakenUp {
        let config = crate::config::AppConfig {
            api_url,
            ..crate::test_fixtures::app_config()
        };
        SessionBeingTakenUp {
            session: aura_events::SessionId::new(SESSION).expect("a session id"),
            client: crate::test_fixtures::runtime_client(config),
            runtime: tokio::runtime::Handle::current(),
        }
    }

    fn session_with_run_going() -> CannedResponse {
        CannedResponse::json(
            200,
            serde_json::json!({
                "session_id": SESSION,
                "agent": "solo",
                "state": "running",
                "current_run": RUN,
            }),
        )
    }

    #[tokio::test]
    async fn a_command_typed_while_a_session_is_taken_up_acts_on_that_session() {
        let taken_up = || {
            Some(Arc::new(session_taken_up(
                "http://localhost:8080".to_owned(),
            )))
        };
        assert!(matches!(
            effect_of_deferred_command(command("/stop"), taken_up()),
            DeferredCommandEffect::StopsTheRunOf(session) if session.session.as_str() == SESSION
        ));
        assert!(matches!(
            effect_of_deferred_command(command("/sessions"), taken_up()),
            DeferredCommandEffect::WaitsForTheSessionTakenUp(pending)
                if pending.command.name == "/sessions"
        ));
        assert!(matches!(
            effect_of_deferred_command(command("/quit"), taken_up()),
            DeferredCommandEffect::StopsTheStream(pending) if pending.quits()
        ));
    }

    #[test]
    fn a_command_typed_with_no_session_taken_up_stops_the_stream() {
        for name in ["/stop", "/sessions", "/quit"] {
            assert!(matches!(
                effect_of_deferred_command(command(name), None),
                DeferredCommandEffect::StopsTheStream(pending) if pending.command.name == name
            ));
        }
    }

    #[tokio::test]
    async fn stopping_the_run_of_a_session_cancels_the_run_going_on_it() {
        let (address, received) = serve_responses(vec![
            session_with_run_going(),
            CannedResponse::json(202, serde_json::json!({})),
        ])
        .await;
        let taken_up = session_taken_up(format!("http://{address}"));
        stop_run_going_on(&taken_up.client, &taken_up.session).await;
        let lines: Vec<String> = received
            .lock()
            .expect("the requests")
            .iter()
            .map(|request| request.line.clone())
            .collect();
        assert_eq!(
            lines,
            [
                format!("GET /aura/sessions/{SESSION} HTTP/1.1"),
                format!("POST /aura/runs/{RUN}/cancel HTTP/1.1"),
            ]
        );
    }

    #[tokio::test]
    async fn stopping_a_session_with_no_run_going_cancels_nothing() {
        let (address, received) =
            serve_responses(vec![CannedResponse::json(404, serde_json::json!({}))]).await;
        let taken_up = session_taken_up(format!("http://{address}"));
        stop_run_going_on(&taken_up.client, &taken_up.session).await;
        assert_eq!(received.lock().expect("the requests").len(), 1);
    }

    #[test]
    fn only_esc_with_backspace_is_alt_backspace() {
        assert!(!is_alt_backspace(None));
        assert!(!is_alt_backspace(Some(0x1B)));
        assert!(is_alt_backspace(Some(0x7F)));
        assert!(is_alt_backspace(Some(0x08)));
        assert!(!is_alt_backspace(Some(b'w')));
    }

    #[test]
    fn alt_backspace_deletes_the_last_word() {
        let mut input = "summarize the logs".to_owned();
        delete_last_word(&mut input);
        assert_eq!(input, "summarize the ");
        let mut input = "read ./src/main.rs  ".to_owned();
        delete_last_word(&mut input);
        assert_eq!(input, "read ./src/main.");
        let mut input = "word".to_owned();
        delete_last_word(&mut input);
        assert_eq!(input, "");
        let mut input = String::new();
        delete_last_word(&mut input);
        assert_eq!(input, "");
    }

    #[test]
    fn model_with_arg_mid_stream_queues_and_selects_model_ignoring_later_tab_index() {
        let _guard = crate::ui::state::lock_ui_state_for_tests();
        let _ = crate::ui::state::take_pending_commands();
        set_tab_select_index(None);
        crate::ui::state::set_selected_model(None);
        crate::ui::input_hint::set_model_cache(vec![
            crate::api::types::ModelEntry {
                id: "foo".to_string(),
                description: None,
            },
            crate::api::types::ModelEntry {
                id: "foo-v2".to_string(),
                description: None,
            },
        ]);

        let result = execute_immediate_command("/model foo");
        assert!(matches!(result, ImmediateResult::Handled));

        let pending = crate::ui::state::take_pending_commands();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].command.name, "/model");
        assert_eq!(pending[0].args, "foo");

        // Simulate a subsequent Tab-pick (e.g. for a queued `/resume` or an
        // unfinished `/model` input) before the queued `/model` runs.
        set_tab_select_index(Some(1));

        let rt = tokio::runtime::Runtime::new().unwrap();
        let config = crate::test_fixtures::app_config();
        let api_url = crate::api::api_url::ApiUrl::parse("http://127.0.0.1:1").unwrap();
        let backend =
            crate::backend::Backend::Http(crate::backend::http::HttpBackend::new(config, api_url));
        let mut conversation = crate::repl::history::ConversationHistory::new(None);
        let mut conv_store = None;
        let mut input_reader = rustyline::Editor::new().unwrap();
        let mut telemetry_cfg = aura_telemetry::TelemetryConfig::default_for(
            aura_telemetry::properties::Source::Cli,
            uuid::Uuid::nil(),
            "http://127.0.0.1:1".to_string(),
            String::new(),
            None,
        );
        telemetry_cfg.state =
            aura_telemetry::TelemetryState::Disabled(aura_telemetry::DisableReason::CargoTest);
        let telemetry = aura_telemetry::init(telemetry_cfg);
        let mut ctx = crate::repl::registry::CommandContext {
            conversation: &mut conversation,
            conv_store: &mut conv_store,
            input_reader: &mut input_reader,
            telemetry: &telemetry,
            rt: &rt,
            backend: &backend,
        };

        (pending[0].command.handler)(&mut ctx, &pending[0].args);

        assert_eq!(get_selected_model().as_deref(), Some("foo"));
        // The queued `/model` handler must not clear the Tab index needed by a
        // later queued command such as `/resume`.
        assert_eq!(get_tab_select_index(), Some(1));

        set_tab_select_index(None);
        crate::ui::state::set_selected_model(None);
        crate::ui::input_hint::set_model_cache(Vec::new());
    }

    #[test]
    fn bare_model_mid_stream_runs_live_without_queuing() {
        let _guard = crate::ui::state::lock_ui_state_for_tests();
        let _ = crate::ui::state::take_pending_commands();
        set_tab_select_index(None);

        let result = execute_immediate_command("/model");
        assert!(matches!(result, ImmediateResult::Handled));

        let pending = crate::ui::state::take_pending_commands();
        assert!(pending.is_empty());
    }
}
