// ---------------------------------------------------------------------------
// Global statics and accessor functions ("state store")
// ---------------------------------------------------------------------------
//
// Every `static` / `Mutex` / `AtomicXxx` that was previously declared at the
// top of `prompt.rs` now lives here.  Other `ui::*` modules import from this
// module instead of reaching into prompt.rs directly.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Instant;

use crossterm::style::Color;

use crate::api::mcp_status::McpCounts;
use crate::api::types::{DisplayEvent, ModelEntry};
use crate::repl::registry::PendingCommand;
use crate::ui::status_bar::AgentHost;
use crate::ui::status_line::Segment;
use crate::ui::welcome::WelcomeState;

use super::orchestrator::{ActiveOrchTool, OrchLastToolInfo};
use super::stream_panel::StreamPanelState;

// ---------------------------------------------------------------------------
// Terminal helpers
// ---------------------------------------------------------------------------

/// Global mutex that serializes all cursor-positioned terminal I/O.
/// Any code that does cursor save/move/write/restore or erase_input_frame
/// must hold this lock for the duration of its terminal write sequence.
pub(crate) static TERM_WRITE: Mutex<()> = Mutex::new(());

/// Acquire the terminal write lock.  Returns a `MutexGuard` that must be held
/// for the entire cursor-manipulation sequence.
pub(crate) fn lock_term() -> std::sync::MutexGuard<'static, ()> {
    TERM_WRITE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Held by whoever reads the keys typed at the terminal: an approval prompt
/// for its whole question, and [`crate::ui::mid_stream::drain_stdin`] for
/// each drain.
static STDIN_READS: Mutex<()> = Mutex::new(());

/// Takes the terminal's keys for the guard's lifetime, waiting for a drain
/// going on to finish.
pub(crate) fn lock_stdin_reads() -> std::sync::MutexGuard<'static, ()> {
    STDIN_READS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Takes the terminal's keys for the guard's lifetime, or gives `None` while
/// another reader holds them.
pub(crate) fn try_lock_stdin_reads() -> Option<std::sync::MutexGuard<'static, ()>> {
    match STDIN_READS.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

pub fn term_size() -> (u16, u16) {
    crossterm::terminal::size().unwrap_or((80, 24))
}

// ---------------------------------------------------------------------------
// Status bar state
// ---------------------------------------------------------------------------

pub(crate) static STATUS_HINT: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Per-turn status notices (pre-styled error/warning lines) shown below the
/// status line in the status area while the REPL is idle. Populated during a
/// turn (e.g. from `aura.mcp_status`) and cleared at the start of the next
/// request. Hidden while a request is processing and while a hint overlay is
/// active — this is the *persistent* surface that sticks after the turn ends.
///
/// For *immediate* visibility during the turn (so the user can react before it
/// finishes), notices are also printed into the scrollback as `⏺ Error/Warning`
/// lines when the event arrives — see the `aura.mcp_status` handler in
/// `repl::loop`. The two surfaces are complementary: scrollback = immediate,
/// status area = sticky.
pub(crate) static TURN_NOTICES: Mutex<Vec<String>> = Mutex::new(Vec::new());
pub(crate) static CUMULATIVE_PROMPT: Mutex<u64> = Mutex::new(0);
pub(crate) static CUMULATIVE_COMPLETION: Mutex<u64> = Mutex::new(0);
pub(crate) static CUMULATIVE_CACHE_READ: Mutex<u64> = Mutex::new(0);
pub(crate) static CUMULATIVE_SCRATCHPAD_INTERCEPTED: Mutex<u64> = Mutex::new(0);
pub(crate) static CUMULATIVE_SCRATCHPAD_EXTRACTED: Mutex<u64> = Mutex::new(0);
pub(crate) static PROCESSING: AtomicBool = AtomicBool::new(false);
pub(crate) static QUEUED_INPUT: Mutex<String> = Mutex::new(String::new());
pub(crate) static QUEUED_WAVE_POS: Mutex<f32> = Mutex::new(0.0);
pub(crate) static QUEUED_WAVE_DIR: Mutex<f32> = Mutex::new(0.5);

// ---------------------------------------------------------------------------
// Status line state
// ---------------------------------------------------------------------------

/// Segments the status line shows; unset means `status_line::DEFAULT_SEGMENTS`.
pub(crate) static STATUS_SEGMENTS: OnceLock<Vec<Segment>> = OnceLock::new();
/// Where the agent runs.
pub(crate) static AGENT_HOST: OnceLock<AgentHost> = OnceLock::new();
/// Process working directory, resolved once.
pub(crate) static CWD: OnceLock<Option<PathBuf>> = OnceLock::new();
/// Model name reported by the server for the current session.
pub(crate) static SESSION_MODEL: Mutex<Option<String>> = Mutex::new(None);
/// Tokens occupying the model's context after the latest usage report.
pub(crate) static CONTEXT_USED: AtomicU64 = AtomicU64::new(0);
/// Whether [`CONTEXT_USED`] was reported during the current turn.
pub(crate) static CONTEXT_USED_FRESH: AtomicBool = AtomicBool::new(false);
/// Model context window in tokens (0 = unknown).
pub(crate) static MODEL_CONTEXT_LIMIT: AtomicU64 = AtomicU64::new(0);
/// Latest MCP server tally.
pub(crate) static MCP_COUNTS: Mutex<Option<McpCounts>> = Mutex::new(None);
/// Whether this conversation has streamed orchestration events.
pub(crate) static ORCHESTRATED: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------------------
// Mid-stream input history (for up/down arrow during streaming)
// ---------------------------------------------------------------------------

/// Copy of per-conversation input history for mid-stream browsing.
pub(crate) static MID_STREAM_HISTORY: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Current browse position: `len()` = at current typed input (not browsing).
pub(crate) static MID_STREAM_HISTORY_POS: Mutex<usize> = Mutex::new(0);
/// The buffer contents before the user started pressing up.
pub(crate) static MID_STREAM_SAVED_INPUT: Mutex<String> = Mutex::new(String::new());

// ---------------------------------------------------------------------------
// Shared REPL state (promoted from loop-local for mid-stream command access)
// ---------------------------------------------------------------------------

pub(crate) static EXPANDED_OUTPUT: AtomicBool = AtomicBool::new(false);
pub(crate) static EVENT_LOG: Mutex<Vec<DisplayEvent>> = Mutex::new(Vec::new());
pub(crate) static WELCOME_STATE: Mutex<Option<WelcomeState>> = Mutex::new(None);
/// Status line shown under the welcome banner (cli version + connected server).
/// Computed once at startup and reused across `/clear` and `/resume` re-renders.
pub(crate) static STARTUP_STATUS: Mutex<String> = Mutex::new(String::new());
/// The server session the status line names.
pub(crate) static SHOWN_SESSION: Mutex<Option<ShownSession>> = Mutex::new(None);

/// A server session the status line names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ShownSession {
    /// A new conversation's session, before any prompt has gone on it.
    NotOnServerYet(aura_events::SessionId),
    /// A session the server may hold.
    MaybeOnServer(aura_events::SessionId),
}

impl ShownSession {
    pub(crate) fn id(&self) -> &aura_events::SessionId {
        match self {
            Self::NotOnServerYet(id) | Self::MaybeOnServer(id) => id,
        }
    }
}

/// Cached last-rendered animation lines (so replay can reprint them).
pub(crate) static LAST_ANIM_LINES: Mutex<(String, String)> =
    Mutex::new((String::new(), String::new()));

/// The registry commands typed mid-stream that must run in the main loop
/// after the stream tears down, in the order they were typed, already
/// resolved so no re-parsing is needed.
pub(crate) static PENDING_COMMANDS: Mutex<VecDeque<PendingCommand>> = Mutex::new(VecDeque::new());

/// Flag set by a SIGINT handler so drain_stdin detects Ctrl-C even when ISIG
/// is (unexpectedly) still enabled and the byte never reaches stdin.
pub(crate) static SIGINT_RECEIVED: AtomicBool = AtomicBool::new(false);

/// Tracks when the first Ctrl-C was pressed for double-press-to-quit logic.
pub(crate) static LAST_CTRLC: Mutex<Option<Instant>> = Mutex::new(None);
/// Whether the "press Ctrl-C again to quit" hint is currently visible.
pub(crate) static CTRLC_HINT_VISIBLE: AtomicBool = AtomicBool::new(false);
/// Whether one Ctrl-C stops `/attach` reading a session.
pub(crate) static CTRLC_STOPS_WATCHING: AtomicBool = AtomicBool::new(false);
/// Whether Esc is ignored while a run is shown.
pub(crate) static IS_ESC_IGNORED: AtomicBool = AtomicBool::new(false);
/// Whether `/attach` is watching a session.
pub(crate) static IS_WATCHING_SESSION: AtomicBool = AtomicBool::new(false);
/// Whether the turn going on was sent with `/send-detached`.
pub(crate) static IS_TURN_DETACHED: AtomicBool = AtomicBool::new(false);
/// Skip one `reset_ctrlc_state` call.
pub(crate) static CTRLC_RESET_SKIP: AtomicBool = AtomicBool::new(false);

/// Shared agent reasoning text.
pub(crate) static AGENT_REASONING: Mutex<String> = Mutex::new(String::new());
/// Sequence counter bumped each time the reasoning text changes.
pub(crate) static AGENT_REASONING_SEQ: AtomicU32 = AtomicU32::new(0);

// ---------------------------------------------------------------------------
// Orchestrator tool call tracking
// ---------------------------------------------------------------------------

/// Cumulative scrollback line counter for orchestrator output.
pub static ORCH_SCROLLBACK_COUNTER: AtomicU32 = AtomicU32::new(0);
/// Active orchestrator tool calls being tracked for live updates.
pub static ACTIVE_ORCH_TOOLS: Mutex<Vec<Arc<ActiveOrchTool>>> = Mutex::new(Vec::new());

/// Per-task tracking of the last tool's line numbers for tree-connector updates.
pub(crate) static ORCH_LAST_TOOL_LINES: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, OrchLastToolInfo>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Per-task scrollback line one past the task's last tree row.
pub(crate) static ORCH_TASK_TREE_END: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, u32>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Maps an MCP `progress_token` (canonical JSON repr) to the `tool_id` it
/// belongs to. Populated from `aura.tool_start` events; consulted when an
/// `aura.progress` arrives so the message can be rendered on the matching
/// active orchestrator tool's running line. Cleared on `/clear` and at the
/// start of each turn via [`super::orchestrator::reset_orch_tools`].
pub(crate) static PROGRESS_TOKEN_TO_TOOL_ID: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, String>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

// ---------------------------------------------------------------------------
// SSE Stream panel state
// ---------------------------------------------------------------------------

pub(crate) static STREAM_PANEL: Mutex<StreamPanelState> = Mutex::new(StreamPanelState::new());
pub(crate) static STREAM_PANEL_DIRTY: AtomicBool = AtomicBool::new(false);

/// Conversation directory used for persisting SSE events to `events.jsonl`.
pub(crate) static STREAM_CONV_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

// ---------------------------------------------------------------------------
// Input geometry tracking
// ---------------------------------------------------------------------------

/// How many visual terminal lines the input text currently occupies.
pub(crate) static INPUT_LINES: AtomicU16 = AtomicU16::new(1);
/// Where the frame (border + status) is actually drawn.
pub(crate) static FRAME_LINES: AtomicU16 = AtomicU16::new(1);
/// The cursor's row within the input area (0-indexed).
pub(crate) static CURSOR_ROW: AtomicU16 = AtomicU16::new(0);
/// Set by resize_status_area (growing) to force rustyline to do a full
/// repaint, which fixes cursor positioning after terminal scrolling.
pub(crate) static FORCE_REPAINT: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------------------
// Terminal resize detection
// ---------------------------------------------------------------------------

/// Last known terminal width.
pub(crate) static LAST_TERM_WIDTH: AtomicU16 = AtomicU16::new(0);

/// Visual-flourish flag (set from `--pretty` / `AURA_PRETTY` at startup).
/// Gates animations that aren't essential to legibility — currently the
/// `.welcome` fade-in and the queued-input brightness wave.
pub(crate) static PRETTY_ENABLED: AtomicBool = AtomicBool::new(false);

/// Enable/disable visual flourishes globally. Called once from `main.rs`
/// based on the resolved CLI/env value of `--pretty` / `AURA_PRETTY`.
pub fn set_pretty(enabled: bool) {
    PRETTY_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Whether visual flourishes are active. Animation render paths consult
/// this to fall back to a plain static rendering when `false`.
pub fn is_pretty() -> bool {
    PRETTY_ENABLED.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Bullet ("●") color helpers
// ---------------------------------------------------------------------------

pub(crate) const BULLET_PALETTE: &[(u8, u8, u8)] = &[
    (0, 255, 255),   // Cyan
    (255, 0, 255),   // Magenta
    (255, 255, 0),   // Yellow
    (0, 255, 0),     // Green
    (100, 149, 237), // Cornflower blue
    (255, 165, 0),   // Orange
    (147, 112, 219), // Purple
    (0, 255, 127),   // Spring green
    (255, 105, 180), // Hot pink
    (64, 224, 208),  // Turquoise
];

pub(crate) static BULLET_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Session-local map of orchestrator key (task_id, tool_initiator_id, or
/// a synthetic coordinator key) → palette index. First sighting allocates
/// the next slot. Theme-independent so theme switches repaint via
/// `task_color_for` re-resolving through `theme().task_palette`.
/// Cleared on `/clear` via `reset_task_colors()`.
pub(crate) static TASK_COLOR_INDEXES: LazyLock<Mutex<HashMap<String, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Theme that was active before the user started tab-previewing styles via
/// `/style`. Captured on the first Tab press while in `/style` mode so that
/// Esc can revert to the original. Cleared (without restoring) on Enter.
pub(crate) static STYLE_PREVIEW_ORIGINAL: Mutex<Option<&'static crate::theme::Theme>> =
    Mutex::new(None);

// Cached matches from the last /resume autocomplete lookup.
pub(crate) static RESUME_MATCHES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

// Model selection state. `MODEL_CACHE` holds every model the backend offers;
// `MODEL_MATCHES` holds the ids of those matching the current `/model` filter.
pub(crate) static MODEL_CACHE: Mutex<Vec<ModelEntry>> = Mutex::new(Vec::new());
pub(crate) static MODEL_MATCHES: Mutex<Vec<String>> = Mutex::new(Vec::new());
pub(crate) static MODEL_ERROR: Mutex<String> = Mutex::new(String::new());

// Style selection state. Populated by `update_input_hint` from `STYLE_NAMES`
// when the user is typing `/style` and consumed by the Tab/Shift-Tab handlers
// and the command dispatcher.
pub(crate) static STYLE_MATCHES: Mutex<Vec<String>> = Mutex::new(Vec::new());
pub(crate) static SELECTED_MODEL: Mutex<Option<String>> = Mutex::new(None);
/// The model a new conversation starts with: `--model`, `AURA_MODEL`, or
/// the model in `cli.toml`.
static STARTING_MODEL: Mutex<Option<String>> = Mutex::new(None);
/// Whether a model fetch is currently in progress.
pub(crate) static MODEL_FETCH_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
/// Last input line from the hinter.
pub(crate) static LAST_HINT_LINE: Mutex<String> = Mutex::new(String::new());

/// Number of rows currently reserved for the status/hint area below the frame border.
/// Default is 3 (the legacy fixed size). Updated whenever STATUS_HINT changes.
pub(crate) static STATUS_ROWS: AtomicU16 = AtomicU16::new(3);

/// Tab-cycling index into the current match list (models or conversations).
/// None = no tab selection active.
pub(crate) static TAB_SELECT_INDEX: Mutex<Option<usize>> = Mutex::new(None);

/// Store config needed for model fetching (set once at REPL start).
#[allow(clippy::type_complexity)]
pub(crate) static MODEL_FETCH_CONFIG: Mutex<
    Option<(String, Option<String>, Vec<(String, String)>)>,
> = Mutex::new(None);

// ---------------------------------------------------------------------------
// Basic accessor functions
// ---------------------------------------------------------------------------

pub fn set_expanded_output(val: bool) {
    EXPANDED_OUTPUT.store(val, Ordering::Relaxed);
}

pub fn is_expanded_output() -> bool {
    EXPANDED_OUTPUT.load(Ordering::Relaxed)
}

pub fn push_display_event(event: DisplayEvent) {
    EVENT_LOG.lock().unwrap().push(event);
}

pub fn extend_display_events(events: Vec<DisplayEvent>) {
    EVENT_LOG.lock().unwrap().extend(events);
}

/// Makes tests that write the screen's and status line's process globals
/// take turns, so one test's reset does not land inside another's
/// readings.
#[cfg(test)]
pub(crate) fn lock_ui_state_for_tests() -> std::sync::MutexGuard<'static, ()> {
    static UI_STATE: Mutex<()> = Mutex::new(());
    UI_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn clear_display_events() {
    EVENT_LOG.lock().unwrap().clear();
}

pub fn with_event_log<R>(f: impl FnOnce(&[DisplayEvent]) -> R) -> R {
    let log = EVENT_LOG.lock().unwrap();
    f(&log)
}

pub fn with_event_log_mut<R>(f: impl FnOnce(&mut Vec<DisplayEvent>) -> R) -> R {
    let mut log = EVENT_LOG.lock().unwrap();
    f(&mut log)
}

pub fn set_welcome_state(w: Option<WelcomeState>) {
    *WELCOME_STATE.lock().unwrap() = w;
}

/// Store the startup status line (cli version + connected server). Set once at
/// REPL launch; `WelcomeState::pick` reads it when rendering the banner.
pub fn set_startup_status(status: String) {
    *STARTUP_STATUS.lock().unwrap_or_else(|e| e.into_inner()) = status;
}

/// Read the startup status line, or an empty string if it hasn't been set.
pub(crate) fn startup_status() -> String {
    STARTUP_STATUS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Sets the server session the status line names.
pub(crate) fn set_shown_session(session: Option<ShownSession>) {
    *SHOWN_SESSION.lock().unwrap_or_else(|e| e.into_inner()) = session;
}

pub(crate) fn shown_session() -> Option<ShownSession> {
    SHOWN_SESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn print_welcome_state() {
    let w = WELCOME_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref ws) = *w {
        ws.print_static();
    }
}

/// Like `print_welcome_state` but plays the fade-in animation.
pub fn print_welcome_state_animated() {
    let w = WELCOME_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref ws) = *w {
        ws.print();
    }
}

pub fn cache_anim_lines(top: &str, bottom: &str) {
    if let Ok(mut lines) = LAST_ANIM_LINES.lock() {
        lines.0 = top.to_string();
        lines.1 = bottom.to_string();
    }
}

/// Adds the given command behind the commands waiting for the main loop.
pub(crate) fn add_pending_command(cmd: PendingCommand) {
    PENDING_COMMANDS.lock().unwrap().push_back(cmd);
}

/// Takes the commands waiting for the main loop, in the order they were
/// typed.
pub(crate) fn take_pending_commands() -> Vec<PendingCommand> {
    PENDING_COMMANDS.lock().unwrap().drain(..).collect()
}

/// Whether a command waiting for the main loop quits the CLI. A second
/// Ctrl-C, or `/quit` typed during a turn, leaves such a command.
pub(crate) fn is_quit_pending() -> bool {
    PENDING_COMMANDS
        .lock()
        .is_ok_and(|pending| pending.iter().any(PendingCommand::quits))
}

/// Drops the commands waiting for the main loop, except those that leave the
/// session (quitting or `/detach`).
pub(crate) fn drop_pending_commands_that_do_not_leave_the_session() {
    if let Ok(mut pending) = PENDING_COMMANDS.lock() {
        pending.retain(PendingCommand::leaves_the_session);
    }
}

#[cfg(test)]
pub(crate) static PENDING_COMMANDS_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Mark whether the app is actively processing a request.
pub fn set_processing(active: bool) {
    PROCESSING.store(active, Ordering::Relaxed);
}

/// Whether a request is currently being processed.
pub fn is_processing() -> bool {
    PROCESSING.load(Ordering::Relaxed)
}

/// Whether the REPL is idle in `readline()`. Gates the resize watcher so it
/// doesn't repaint mid-turn.
pub(crate) static READLINE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Mark whether the REPL is blocked in `readline()` (idle at the prompt).
pub fn set_readline_active(active: bool) {
    READLINE_ACTIVE.store(active, Ordering::Relaxed);
}

/// Whether the REPL is idle in `readline()`.
pub fn is_readline_active() -> bool {
    READLINE_ACTIVE.load(Ordering::Relaxed)
}

/// Store text as the queued next input (replaces any previous value).
pub fn set_queued_input(text: String) {
    if let Ok(mut g) = QUEUED_INPUT.lock() {
        *g = text;
    }
    if let Ok(mut pos) = QUEUED_WAVE_POS.lock() {
        *pos = 0.0;
    }
    if let Ok(mut dir) = QUEUED_WAVE_DIR.lock() {
        *dir = 0.5;
    }
}

/// Consume and return the queued input, clearing it.
pub fn take_queued_input() -> String {
    QUEUED_INPUT
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default()
}

/// Clear the queued input without returning it.
#[allow(dead_code)]
pub fn clear_queued_input() {
    if let Ok(mut g) = QUEUED_INPUT.lock() {
        g.clear();
    }
}

/// Replace the mid-stream input history.
pub fn set_mid_stream_history(entries: Vec<String>) {
    if let Ok(mut g) = MID_STREAM_HISTORY.lock() {
        let len = entries.len();
        *g = entries;
        if let Ok(mut pos) = MID_STREAM_HISTORY_POS.lock() {
            *pos = len;
        }
    }
    if let Ok(mut g) = MID_STREAM_SAVED_INPUT.lock() {
        g.clear();
    }
}

/// Append a single entry to mid-stream history.
pub fn push_mid_stream_history(entry: String) {
    if let Ok(mut g) = MID_STREAM_HISTORY.lock() {
        if g.last() != Some(&entry) {
            g.push(entry);
        }
        if let Ok(mut pos) = MID_STREAM_HISTORY_POS.lock() {
            *pos = g.len();
        }
    }
}

/// Returns the most recent mid-stream history entry, if any.
pub fn last_mid_stream_history_entry() -> Option<String> {
    MID_STREAM_HISTORY
        .lock()
        .ok()
        .and_then(|g| g.last().cloned())
}

/// Get the currently selected model (None = let server decide).
pub fn get_selected_model() -> Option<String> {
    SELECTED_MODEL.lock().ok().and_then(|g| g.clone())
}

/// The model a new conversation starts with.
pub fn starting_model() -> Option<String> {
    STARTING_MODEL.lock().ok().and_then(|g| g.clone())
}

/// Keeps the model a new conversation starts with, and selects it.
pub fn set_starting_model(model: Option<String>) {
    if let Ok(mut g) = STARTING_MODEL.lock() {
        g.clone_from(&model);
    }
    set_selected_model(model);
}

/// Set the selected model.
pub fn set_selected_model(model: Option<String>) {
    let changed = SELECTED_MODEL
        .lock()
        .map(|mut g| {
            let changed = *g != model;
            *g = model;
            changed
        })
        .unwrap_or(false);
    if !changed {
        return;
    }
    // A different model has a different window; forget the old one rather
    // than measure the next turn against it until session_info reports again.
    MODEL_CONTEXT_LIMIT.store(0, Ordering::Relaxed);
    if let Ok(mut g) = SESSION_MODEL.lock() {
        *g = None;
    }
}

/// Get the cached model matches.
pub fn get_model_matches() -> Vec<String> {
    MODEL_MATCHES.lock().map(|g| g.clone()).unwrap_or_default()
}

pub fn get_model_cache() -> Vec<ModelEntry> {
    MODEL_CACHE.lock().map(|g| g.clone()).unwrap_or_default()
}

/// Get the cached style matches (populated while typing `/style`).
pub fn get_style_matches() -> Vec<String> {
    STYLE_MATCHES.lock().map(|g| g.clone()).unwrap_or_default()
}

/// Current number of status/hint rows below the frame border.
pub fn status_rows() -> u16 {
    STATUS_ROWS.load(Ordering::Relaxed)
}

/// Get the current tab-selection index.
pub fn get_tab_select_index() -> Option<usize> {
    TAB_SELECT_INDEX.lock().ok().and_then(|g| *g)
}

/// Set the tab-selection index.
pub fn set_tab_select_index(idx: Option<usize>) {
    if let Ok(mut g) = TAB_SELECT_INDEX.lock() {
        *g = idx;
    }
}

/// Register a SIGINT handler that sets [`SIGINT_RECEIVED`].
pub fn install_sigint_handler() {
    #[cfg(unix)]
    {
        unsafe {
            let _ = signal_hook::low_level::register(signal_hook::consts::SIGINT, || {
                SIGINT_RECEIVED.store(true, Ordering::Relaxed);
            });
        }
    }
}

/// Pick a random color from the active theme's task palette for a "●"
/// bullet. Returns `Color::Reset` under `no-colors`. Use for **ephemeral
/// accents** that have no stable identity (input-hint "press enter…" cues,
/// per-render single-agent bullets, etc.). For orchestrator entities that
/// need a stable color across re-renders (so a task's bullets and its
/// children share one accent within a render pass), use [`task_color_for`]
/// keyed by task_id / tool_initiator_id / `"__orchestrator__"`.
pub fn random_bullet_color() -> Color {
    let palette = crate::theme::theme().task_palette;
    if palette.is_empty() {
        return Color::Reset;
    }
    let count = BULLET_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let idx = ((count.wrapping_mul(7) ^ nanos) as usize) % palette.len();
    palette[idx].fg
}

/// Resolve a stable bullet color for an orchestrator entity (task or
/// coordinator-level event), keyed by `key`. First sighting allocates the
/// next palette slot from the active theme's `task_palette`; subsequent
/// calls with the same `key` return the same slot. Always re-resolved
/// through `theme().task_accent(idx)` so theme switches repaint
/// automatically.
///
/// Use task_id for per-task events (and tool_initiator_id for tool calls
/// under a task — they belong to the task that started them). Use a
/// synthetic key like `"__orchestrator__"` for coordinator-level events
/// (plan, synthesizing, iteration complete) so they share a color.
pub fn task_color_for(key: &str) -> Color {
    let idx = {
        let mut indexes = TASK_COLOR_INDEXES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&existing) = indexes.get(key) {
            existing
        } else {
            let new_idx = indexes.len();
            indexes.insert(key.to_string(), new_idx);
            new_idx
        }
    };
    let palette = crate::theme::theme().task_palette;
    if palette.is_empty() {
        Color::Reset
    } else {
        palette[idx % palette.len()].fg
    }
}

/// Clear the task→color allocation. Called from `/clear`.
pub fn reset_task_colors() {
    if let Ok(mut indexes) = TASK_COLOR_INDEXES.lock() {
        indexes.clear();
    }
}

/// Capture the active theme as the "revert target" for `/style` Tab preview.
/// No-op if a preview is already in progress (so consecutive Tabs don't
/// overwrite the original).
pub fn capture_style_preview_original() {
    let active = crate::theme::theme();
    if let Ok(mut g) = STYLE_PREVIEW_ORIGINAL.lock()
        && g.is_none()
    {
        *g = Some(active);
    }
}

/// Restore the captured theme (Esc during `/style` Tab preview). Returns
/// `true` if a preview was active and restored.
pub fn restore_style_preview_original() -> bool {
    if let Ok(mut g) = STYLE_PREVIEW_ORIGINAL.lock()
        && let Some(t) = g.take()
    {
        crate::theme::set_theme(t);
        return true;
    }
    false
}

/// Clear the captured original without restoring (called on Enter, when the
/// user commits the previewed theme).
pub fn clear_style_preview_original() {
    if let Ok(mut g) = STYLE_PREVIEW_ORIGINAL.lock() {
        *g = None;
    }
}

/// Reset input geometry to defaults.
pub fn reset_input_geometry() {
    INPUT_LINES.store(1, Ordering::Relaxed);
    FRAME_LINES.store(1, Ordering::Relaxed);
    CURSOR_ROW.store(0, Ordering::Relaxed);
}

/// How many visual lines the frame currently occupies.
pub fn frame_lines() -> u16 {
    FRAME_LINES.load(Ordering::Relaxed)
}

/// How many visual lines the text currently occupies.
pub fn text_lines() -> u16 {
    INPUT_LINES.load(Ordering::Relaxed)
}

/// Check if the terminal width changed since the last check.
pub fn check_resize() -> Option<u16> {
    let (w, _) = term_size();
    let prev = LAST_TERM_WIDTH.swap(w, Ordering::Relaxed);
    if prev != 0 && prev != w {
        Some(prev)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_commands_wait_in_order_and_leaving_commands_outlast_dropping_them() {
        let _guard = PENDING_COMMANDS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _ = take_pending_commands();
        let command = |name: &str| PendingCommand {
            command: crate::repl::registry::COMMANDS
                .iter()
                .chain(crate::repl::registry::RUNTIME_COMMANDS)
                .find(|command| command.name == name)
                .expect("a command"),
            args: String::new(),
        };
        add_pending_command(command("/clear"));
        add_pending_command(command("/rename"));
        let names: Vec<&str> = take_pending_commands()
            .iter()
            .map(|pending| pending.command.name)
            .collect();
        assert_eq!(names, ["/clear", "/rename"]);

        add_pending_command(command("/clear"));
        add_pending_command(command("/quit"));
        add_pending_command(command("/detach"));
        add_pending_command(command("/rename"));
        drop_pending_commands_that_do_not_leave_the_session();
        let left: Vec<&str> = take_pending_commands()
            .iter()
            .map(|pending| pending.command.name)
            .collect();
        assert_eq!(left, ["/quit", "/detach"]);
    }
}
