// ---------------------------------------------------------------------------
// Status area below the input frame: row sizing, the hint overlay, per-turn
// notices, Ctrl-C handling, and the counters the status line reads. Row 0's
// text itself is rendered by `status_line`.
// ---------------------------------------------------------------------------

use std::io::{self, Write};
use std::num::NonZeroU64;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use crossterm::cursor;
use crossterm::execute;
use crossterm::terminal;

use crate::api::mcp_status::{McpCounts, counts_from_event};
use crate::event_names;
use crate::theme::{AuraStyle, Themed};

use super::animation::render_queued_wave;
use super::state::{
    AGENT_HOST, CONTEXT_USED, CONTEXT_USED_FRESH, CTRLC_HINT_VISIBLE, CTRLC_RESET_SKIP,
    CUMULATIVE_CACHE_READ, CUMULATIVE_COMPLETION, CUMULATIVE_PROMPT,
    CUMULATIVE_SCRATCHPAD_EXTRACTED, CUMULATIVE_SCRATCHPAD_INTERCEPTED, CURSOR_ROW, CWD,
    FRAME_LINES, LAST_CTRLC, MCP_COUNTS, MODEL_CONTEXT_LIMIT, ORCHESTRATED, PROCESSING,
    QUEUED_INPUT, QUEUED_WAVE_POS, SESSION_MODEL, STATUS_HINT, STATUS_ROWS, STATUS_SEGMENTS,
    TURN_NOTICES, get_selected_model, lock_term, status_rows, term_size,
};
use super::status_line::{self, ContextUsage, DEFAULT_SEGMENTS, Segment, Snapshot};
use super::text::strip_control_chars;

/// Right-aligned on the status line while the REPL is idle.
const IDLE_RIGHT_TEXT: &str = "AURA, by Mezmo!";
/// Right-aligned on the status line while a request is in flight.
const BUSY_RIGHT_TEXT: &str = "esc to stop";
const DETACHED_TURN_RIGHT_TEXT: &str = "esc to detach";

/// Where the agent the status line describes is running.
#[derive(Debug)]
pub enum AgentHost {
    /// In this process.
    Local,
    /// On an aura-web-server reached over HTTP.
    Remote {
        /// Server address in display form (see `status_line::server_display`).
        server: String,
        /// Whether this process runs local tools on the server's behalf.
        client_tools: bool,
    },
}

/// Install the segments the status line shows; only the first call takes
/// effect.
pub fn set_status_segments(segments: Vec<Segment>) {
    let _ = STATUS_SEGMENTS.set(segments);
}

/// Record where the agent runs; only the first call takes effect.
pub fn set_agent_host(host: AgentHost) {
    let _ = AGENT_HOST.set(host);
}

/// Record the model and context window reported by `aura.session_info`.
///
/// A window already learned for the same model — from an earlier
/// `session_info` or an `aura.context_usage` reading — survives an event that
/// omits one, so the meter does not blink out at the start of every turn. A
/// different model has a different window, so a model change forgets the old
/// one unless the event reports a new one.
pub fn set_session_info(model: String, context_limit: Option<u64>) {
    let model_changed = SESSION_MODEL
        .lock()
        .map(|mut g| {
            let changed = g.as_deref() != Some(model.as_str());
            *g = Some(model);
            changed
        })
        .unwrap_or(true);
    match context_limit {
        Some(limit) => MODEL_CONTEXT_LIMIT.store(limit, Ordering::Relaxed),
        None if model_changed => MODEL_CONTEXT_LIMIT.store(0, Ordering::Relaxed),
        None => {}
    }
}

/// Record the tokens currently occupying the model's context.
pub fn set_context_used(tokens: u64) {
    CONTEXT_USED.store(tokens, Ordering::Relaxed);
}

/// Record a mid-turn context estimate taken from an `aura.tool_usage` reading.
///
/// Ignored in an orchestrated conversation: those readings come from every
/// worker as well as the coordinator (the event carries no agent id), so only
/// the conversation's own `aura.context_usage` reading describes its context
/// there.
pub fn set_mid_turn_context_estimate(tokens: u64) {
    if ORCHESTRATED.load(Ordering::Relaxed) {
        return;
    }
    set_context_used(tokens);
}

/// Record the latest MCP server tally.
pub fn set_mcp_counts(counts: McpCounts) {
    if let Ok(mut g) = MCP_COUNTS.lock() {
        *g = Some(counts);
    }
}

/// Record what the status line learns from a stream event: the model and
/// context window from `aura.session_info`, the server tally from
/// `aura.mcp_status`. Other events are ignored.
pub fn record_session_event(event_name: &str, val: &serde_json::Value) {
    if event_name == event_names::SESSION_INFO {
        if let Some(model) = val.get("model").and_then(|m| m.as_str()) {
            set_session_info(
                model.to_owned(),
                val.get("model_context_limit").and_then(|l| l.as_u64()),
            );
        }
    } else if event_name == event_names::MCP_STATUS
        && let Some(counts) = counts_from_event(val)
    {
        set_mcp_counts(counts);
    }
}

/// The newest readings a conversation's runs reported for the status line.
#[derive(Debug, Clone, Default)]
pub struct ConversationReadings {
    /// The newest `aura.session_info`.
    session_info: Option<serde_json::Value>,
    /// The newest `aura.mcp_status`.
    mcp_status: Option<serde_json::Value>,
    /// The conversation agent's newest `aura.context_usage`.
    context_usage: Option<ContextUsageReading>,
    is_orchestrated: bool,
}

/// One `aura.context_usage` reading.
#[derive(Debug, Clone, Copy)]
struct ContextUsageReading {
    context_tokens: u64,
    response_tokens: u64,
    context_window: Option<u64>,
}

impl ConversationReadings {
    /// The newest `aura.session_info` and `aura.mcp_status` the stream panel
    /// holds.
    pub fn newest_in_stream_panel() -> Self {
        let mut readings = Self::default();
        for name in [event_names::SESSION_INFO, event_names::MCP_STATUS] {
            if let Some(value) = crate::ui::stream_panel::last_sse_event(name) {
                readings.note_event(name, &value);
            }
        }
        readings
    }

    /// Keeps the given event when it is `aura.session_info` or
    /// `aura.mcp_status`, in place of the one kept before.
    pub fn note_event(&mut self, event_name: &str, value: &serde_json::Value) {
        if event_name == event_names::SESSION_INFO {
            self.session_info = Some(value.clone());
        } else if event_name == event_names::MCP_STATUS {
            self.mcp_status = Some(value.clone());
        }
    }

    /// Keeps the conversation agent's context reading, in place of the one
    /// kept before.
    pub fn note_context_usage(
        &mut self,
        context_tokens: u64,
        response_tokens: u64,
        context_window: Option<u64>,
    ) {
        self.context_usage = Some(ContextUsageReading {
            context_tokens,
            response_tokens,
            context_window,
        });
    }

    pub fn note_orchestrated(&mut self) {
        self.is_orchestrated = true;
    }

    /// Takes the given later readings, keeping each earlier one the later
    /// runs did not report.
    pub fn update_with(&mut self, later: Self) {
        self.session_info = later.session_info.or(self.session_info.take());
        self.mcp_status = later.mcp_status.or(self.mcp_status.take());
        self.context_usage = later.context_usage.or(self.context_usage);
        self.is_orchestrated |= later.is_orchestrated;
    }
}

/// Shows another conversation on the status line: forgets what it showed of
/// the conversation before, selects the given model, then records the given
/// readings of the conversation taken up.
///
/// Selecting a model forgets the context window of the one before, so the
/// readings are recorded after it.
pub fn take_up_conversation(selected_model: Option<String>, readings: &ConversationReadings) {
    reset_session_status();
    crate::ui::state::set_selected_model(selected_model);
    if let Some(session_info) = &readings.session_info {
        record_session_event(event_names::SESSION_INFO, session_info);
    }
    if let Some(mcp_status) = &readings.mcp_status {
        record_session_event(event_names::MCP_STATUS, mcp_status);
    }
    if let Some(usage) = readings.context_usage {
        set_context_window_usage(
            usage.context_tokens,
            usage.response_tokens,
            usage.context_window,
        );
    }
    if readings.is_orchestrated {
        mark_orchestrated();
    }
}

/// Record that this conversation is orchestrated.
pub fn mark_orchestrated() {
    ORCHESTRATED.store(true, Ordering::Relaxed);
}

/// Forget everything the status line learned from the previous
/// conversation's stream — reported model, context window, MCP tally,
/// context size, and whether it was orchestrated — so a fresh conversation
/// starts blank rather than showing the old session's metadata until its
/// first turn reports.
pub fn reset_session_status() {
    if let Ok(mut g) = SESSION_MODEL.lock() {
        *g = None;
    }
    MODEL_CONTEXT_LIMIT.store(0, Ordering::Relaxed);
    if let Ok(mut g) = MCP_COUNTS.lock() {
        *g = None;
    }
    ORCHESTRATED.store(false, Ordering::Relaxed);
    set_context_used(0);
    CONTEXT_USED_FRESH.store(false, Ordering::Relaxed);
}

fn capture_snapshot() -> Snapshot {
    // A remote agent's working tree is the server's, so the local directory
    // and branch say nothing about it — except that client tools still run
    // against the local directory, which keeps the cwd relevant.
    let (server, show_cwd, show_git) = match AGENT_HOST.get() {
        None | Some(AgentHost::Local) => (None, true, true),
        Some(AgentHost::Remote {
            server,
            client_tools,
        }) => (Some(server.clone()), *client_tools, false),
    };
    let cwd = if show_cwd {
        CWD.get_or_init(|| std::env::current_dir().ok()).as_deref()
    } else {
        None
    };
    // Show the count once something has been reported, with the meter when
    // the model's window is known. In an orchestrated conversation this is the
    // persistent conversation's context, not any worker's.
    let used = CONTEXT_USED.load(Ordering::Relaxed);
    let limit = NonZeroU64::new(MODEL_CONTEXT_LIMIT.load(Ordering::Relaxed));
    let context = (used > 0 || limit.is_some()).then_some(ContextUsage { used, limit });
    Snapshot {
        model: get_selected_model().or_else(|| SESSION_MODEL.lock().ok().and_then(|g| g.clone())),
        session: server
            .is_some()
            .then(super::state::shown_session)
            .flatten()
            .map(|session| match session {
                super::state::ShownSession::NotOnServerYet(_) => "(new session)".to_owned(),
                super::state::ShownSession::MaybeOnServer(id) => id.into(),
            }),
        server,
        cwd: cwd.map(|p| status_line::abbreviate_home(p, dirs::home_dir().as_deref())),
        git_branch: cwd.filter(|_| show_git).and_then(status_line::git_branch),
        context,
        prompt_tokens: CUMULATIVE_PROMPT.lock().map(|g| *g).unwrap_or(0),
        completion_tokens: CUMULATIVE_COMPLETION.lock().map(|g| *g).unwrap_or(0),
        cached_prompt_tokens: CUMULATIVE_CACHE_READ.lock().map(|g| *g).unwrap_or(0),
        scratchpad_intercepted: CUMULATIVE_SCRATCHPAD_INTERCEPTED
            .lock()
            .map(|g| *g)
            .unwrap_or(0),
        scratchpad_extracted: CUMULATIVE_SCRATCHPAD_EXTRACTED
            .lock()
            .map(|g| *g)
            .unwrap_or(0),
        mcp: MCP_COUNTS.lock().ok().and_then(|g| *g),
        claim: super::session_watch::claim(),
        read_only: super::session_watch::read_only_cause(),
    }
}

/// The status line for the current REPL state, styled and fitted to the
/// terminal width.
fn status_line_now() -> String {
    let (width, _) = term_size();
    // Esc stops a turn. On a turn sent with `/send-detached`, Esc only
    // detaches, and the run goes on.
    // Esc does nothing while another client's run is shown, so don't offer
    // it.
    let right = if PROCESSING.load(Ordering::Relaxed)
        && !super::state::IS_ESC_IGNORED.load(Ordering::Relaxed)
    {
        if super::state::IS_TURN_DETACHED.load(Ordering::Relaxed) {
            DETACHED_TURN_RIGHT_TEXT
        } else {
            BUSY_RIGHT_TEXT
        }
    } else {
        IDLE_RIGHT_TEXT
    };
    let segments = STATUS_SEGMENTS
        .get()
        .map(Vec::as_slice)
        .unwrap_or(DEFAULT_SEGMENTS);
    status_line::render(&capture_snapshot(), segments, width as usize, right)
}

/// Whether the status area is currently showing a hint overlay.
pub(crate) fn is_hint_active() -> bool {
    STATUS_HINT.lock().map(|g| !g.is_empty()).unwrap_or(false)
}

/// Whether per-turn notices should currently be shown. Notices are hidden
/// while a request is processing and while a hint overlay is active.
fn notices_visible() -> bool {
    !PROCESSING.load(Ordering::Relaxed)
        && !is_hint_active()
        && TURN_NOTICES.lock().map(|g| !g.is_empty()).unwrap_or(false)
}

/// Number of status rows the notices require when idle: status line + a blank
/// separator + one row per notice + a trailing (reserved) row. Returns the
/// legacy default of 3 when no notices are visible.
pub(crate) fn notice_status_rows() -> u16 {
    let n = if !PROCESSING.load(Ordering::Relaxed) {
        TURN_NOTICES.lock().map(|g| g.len()).unwrap_or(0)
    } else {
        0
    };
    if n == 0 { 3 } else { n as u16 + 3 }
}

/// Desired status-row count given the current hint and notice state. The hint
/// overlay takes precedence over notices (it replaces the status area).
pub(crate) fn desired_status_rows() -> u16 {
    let hint_len = STATUS_HINT.lock().map(|g| g.len()).unwrap_or(0);
    if hint_len > 0 {
        return (hint_len as u16 + 1).max(3);
    }
    notice_status_rows()
}

/// Return the styled lines to display in the status area.
pub(crate) fn get_effective_status() -> Vec<String> {
    let hint = STATUS_HINT.lock().map(|g| g.clone()).unwrap_or_default();
    if !hint.is_empty() {
        return hint;
    }

    let first = status_line_now();
    if !notices_visible() {
        return vec![first];
    }

    let notices = TURN_NOTICES.lock().map(|g| g.clone()).unwrap_or_default();
    let mut lines = Vec::with_capacity(notices.len() + 2);
    lines.push(first);
    lines.push(String::new());
    lines.extend(notices);
    lines
}

/// Print one already-styled status line.
pub(crate) fn print_status_line(line: &str) {
    print!("{line}");
}

/// Append a per-turn status notice (error/warning) shown below the status
/// line while idle. The `style` colours the whole line. The notice is
/// data-only here — it becomes visible the next time the input frame is
/// redrawn (i.e. once the in-flight request finishes), so this is safe to
/// call mid-stream.
pub fn add_turn_notice(style: AuraStyle, message: impl AsRef<str>) {
    let styled = strip_control_chars(message.as_ref())
        .themed(style)
        .to_string();
    if let Ok(mut g) = TURN_NOTICES.lock() {
        g.push(styled);
    }
}

/// Clear all per-turn notices and reflow the status area back to its baseline
/// size. Called at the start of each request, after the previous frame has
/// already been erased, so a plain store (no in-place reflow) is sufficient.
pub fn clear_turn_notices() {
    if let Ok(mut g) = TURN_NOTICES.lock() {
        g.clear();
    }
    STATUS_ROWS.store(notice_status_rows(), Ordering::Relaxed);
}

/// Update the status bar rows in place (dynamically sized).
pub fn update_status_bar() {
    let _term = lock_term();
    update_status_bar_unlocked();
}

/// Inner implementation — caller must already hold `TERM_WRITE`.
pub(crate) fn update_status_bar_unlocked() {
    let lines = get_effective_status();
    let queued = QUEUED_INPUT.lock().map(|g| g.clone()).unwrap_or_default();
    let show_queued = PROCESSING.load(Ordering::Relaxed) && !queued.is_empty();
    let sr = status_rows() as usize;

    let mut stdout = io::stdout();
    let n = i32::from(FRAME_LINES.load(Ordering::Relaxed));
    let r = i32::from(CURSOR_ROW.load(Ordering::Relaxed));
    let _ = execute!(stdout, cursor::SavePosition);
    let down1 = n - r + 1;
    if down1 > 0 {
        let _ = execute!(
            stdout,
            cursor::MoveDown(down1 as u16),
            cursor::MoveToColumn(0)
        );
    } else if down1 < 0 {
        let _ = execute!(
            stdout,
            cursor::MoveUp((-down1) as u16),
            cursor::MoveToColumn(0)
        );
    } else {
        let _ = execute!(stdout, cursor::MoveToColumn(0));
    }
    for i in 0..sr {
        if i > 0 {
            let _ = execute!(stdout, cursor::MoveDown(1), cursor::MoveToColumn(0));
        }
        let _ = execute!(stdout, terminal::Clear(terminal::ClearType::CurrentLine));
        if i == sr - 1 && show_queued {
            let wave_pos = QUEUED_WAVE_POS.lock().map(|g| *g).unwrap_or(0.0);
            print!("{}", render_queued_wave(&queued, wave_pos));
        } else if let Some(line) = lines.get(i) {
            print_status_line(line);
        }
    }
    let _ = execute!(stdout, cursor::RestorePosition);
    let _ = stdout.flush();
}

/// Accumulate a turn's billed token usage.
pub fn set_status_bar_tokens(prompt_tokens: u64, completion_tokens: u64) {
    if let Ok(mut g) = CUMULATIVE_PROMPT.lock() {
        *g += prompt_tokens;
    }
    if let Ok(mut g) = CUMULATIVE_COMPLETION.lock() {
        *g += completion_tokens;
    }
}

/// Accumulate prompt tokens the provider served from its prompt cache
/// (a subset of the prompt tokens counted by `set_status_bar_tokens`).
pub fn add_status_bar_cached_tokens(cache_read_tokens: u64) {
    if let Ok(mut g) = CUMULATIVE_CACHE_READ.lock() {
        *g += cache_read_tokens;
    }
}

/// Accumulate scratchpad savings.
pub fn add_scratchpad_usage(tokens_intercepted: u64, tokens_extracted: u64) {
    if let Ok(mut g) = CUMULATIVE_SCRATCHPAD_INTERCEPTED.lock() {
        *g += tokens_intercepted;
    }
    if let Ok(mut g) = CUMULATIVE_SCRATCHPAD_EXTRACTED.lock() {
        *g += tokens_extracted;
    }
}

/// Return the current cumulative total *billed* tokens (left-side display).
pub fn get_cumulative_tokens() -> u64 {
    let prompt = CUMULATIVE_PROMPT.lock().map(|g| *g).unwrap_or(0);
    let completion = CUMULATIVE_COMPLETION.lock().map(|g| *g).unwrap_or(0);
    prompt + completion
}

/// Mark the occupancy reading as belonging to a previous turn.
///
/// The reading itself is kept: it is the closest estimate available while the
/// current turn streams, and dropping it would blank the indicator. Decisions
/// that must not act on a previous turn's context use
/// [`fresh_context_window_usage`] instead.
pub fn begin_turn_context_tracking() {
    CONTEXT_USED_FRESH.store(false, Ordering::Relaxed);
}

/// Tokens occupying the model's context window, measured against that window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextWindowUsage {
    pub used: u64,
    pub window: NonZeroU64,
}

impl ContextWindowUsage {
    /// Occupied fraction of the window.
    pub fn fill(self) -> f64 {
        self.used as f64 / self.window.get() as f64
    }
}

/// Occupancy of the model's context window.
///
/// `None` when either the occupancy or the window is unknown — no
/// `aura.context_usage` has arrived, or neither it nor `aura.session_info`
/// reported the model's window. Cumulative billed tokens are never a
/// substitute: they grow with every turn of every agent and say nothing about
/// what the window currently holds.
pub fn context_window_usage() -> Option<ContextWindowUsage> {
    let used = CONTEXT_USED.load(Ordering::Relaxed);
    let window = NonZeroU64::new(MODEL_CONTEXT_LIMIT.load(Ordering::Relaxed))?;
    (used > 0).then_some(ContextWindowUsage { used, window })
}

/// [`context_window_usage`] restricted to a reading the current turn reported.
///
/// `None` once a turn passes without an `aura.context_usage` event, so callers
/// do not act on a fill that describes an earlier turn's context.
pub fn fresh_context_window_usage() -> Option<ContextWindowUsage> {
    if !CONTEXT_USED_FRESH.load(Ordering::Relaxed) {
        return None;
    }
    context_window_usage()
}

/// Occupied fraction of the model's context window; see
/// [`context_window_usage`].
pub fn context_fill_ratio() -> Option<f64> {
    context_window_usage().map(ContextWindowUsage::fill)
}

/// [`context_fill_ratio`] restricted to a reading the current turn reported;
/// see [`fresh_context_window_usage`].
pub fn fresh_context_fill_ratio() -> Option<f64> {
    fresh_context_window_usage().map(ContextWindowUsage::fill)
}

/// Tokens occupying the model's context, as last reported by
/// `aura.context_usage`; zero until a reading arrives.
pub fn get_context_tokens() -> u64 {
    CONTEXT_USED.load(Ordering::Relaxed)
}

/// Record context-window occupancy from an `aura.context_usage` event.
///
/// Sets the absolute occupancy that drives the context segment and
/// auto-compaction, and, when the event carries the model's context window,
/// records it so the meter reflects the real window.
pub fn set_context_window_usage(
    context_tokens: u64,
    response_tokens: u64,
    context_window: Option<u64>,
) {
    set_context_used(context_tokens + response_tokens);
    CONTEXT_USED_FRESH.store(true, Ordering::Relaxed);
    if let Some(window) = context_window {
        MODEL_CONTEXT_LIMIT.store(window, Ordering::Relaxed);
    }
}

/// Seed cumulative token counters (used when resuming).
pub fn seed_status_bar_tokens(prompt_tokens: u64, completion_tokens: u64, cache_read_tokens: u64) {
    if let Ok(mut g) = CUMULATIVE_PROMPT.lock() {
        *g = prompt_tokens;
    }
    if let Ok(mut g) = CUMULATIVE_COMPLETION.lock() {
        *g = completion_tokens;
    }
    if let Ok(mut g) = CUMULATIVE_CACHE_READ.lock() {
        *g = cache_read_tokens;
    }
}

/// Reset the cumulative token and scratchpad counters to zero. Replaying an
/// event log rebuilds them, so repaint paths call this before a replay;
/// conversation boundaries also call [`reset_session_status`].
pub fn reset_status_bar_tokens() {
    if let Ok(mut g) = CUMULATIVE_PROMPT.lock() {
        *g = 0;
    }
    if let Ok(mut g) = CUMULATIVE_COMPLETION.lock() {
        *g = 0;
    }
    if let Ok(mut g) = CUMULATIVE_CACHE_READ.lock() {
        *g = 0;
    }
    if let Ok(mut g) = CUMULATIVE_SCRATCHPAD_INTERCEPTED.lock() {
        *g = 0;
    }
    if let Ok(mut g) = CUMULATIVE_SCRATCHPAD_EXTRACTED.lock() {
        *g = 0;
    }
}

// ---------------------------------------------------------------------------
// Ctrl-C double-press-to-quit logic
// ---------------------------------------------------------------------------

/// Handle a Ctrl-C press with double-press-to-quit logic.
/// Returns `true` if the user should actually quit (second press within 5 s).
pub fn handle_ctrlc() -> bool {
    let now = Instant::now();
    if let Ok(mut guard) = LAST_CTRLC.lock() {
        if let Some(last) = *guard
            && now.duration_since(last) < Duration::from_secs(5)
        {
            *guard = None;
            CTRLC_HINT_VISIBLE.store(false, Ordering::Relaxed);
            if let Ok(mut h) = STATUS_HINT.lock() {
                h.clear();
            }
            return true;
        }
        *guard = Some(now);
    }
    CTRLC_HINT_VISIBLE.store(true, Ordering::Relaxed);
    CTRLC_RESET_SKIP.store(true, Ordering::Relaxed);
    if let Ok(mut h) = STATUS_HINT.lock() {
        *h = vec![format!(
            "{}",
            "Press Ctrl+C again to quit".themed(AuraStyle::Muted)
        )];
    }
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(5));
        if let Ok(mut guard) = LAST_CTRLC.lock()
            && let Some(last) = *guard
            && last == now
        {
            *guard = None;
            CTRLC_HINT_VISIBLE.store(false, Ordering::Relaxed);
            if let Ok(mut h) = STATUS_HINT.lock() {
                h.clear();
            }
            update_status_bar();
        }
    });
    false
}

/// Reset Ctrl-C double-press state.
pub fn reset_ctrlc_state() {
    if !CTRLC_HINT_VISIBLE.load(Ordering::Relaxed) {
        return;
    }
    if CTRLC_RESET_SKIP.swap(false, Ordering::Relaxed) {
        return;
    }
    if let Ok(mut guard) = LAST_CTRLC.lock() {
        *guard = None;
    }
    CTRLC_HINT_VISIBLE.store(false, Ordering::Relaxed);
    if let Ok(mut h) = STATUS_HINT.lock() {
        h.clear();
    }
    update_status_bar();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Mutex, MutexGuard};

    // The status-line counters are process globals; tests that write them
    // take turns so one test's reset does not land inside another's readings.
    static STATE_LOCK: Mutex<()> = Mutex::new(());

    fn state_lock() -> MutexGuard<'static, ()> {
        STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn session_model() -> Option<String> {
        SESSION_MODEL.lock().unwrap().clone()
    }

    #[test]
    fn a_conversation_taken_up_shows_its_own_readings_under_another_model() {
        let _guard = state_lock();
        crate::ui::state::set_selected_model(Some("starting-agent".to_owned()));
        record_session_event(
            event_names::MCP_STATUS,
            &json!({ "servers": [{ "name": "old", "status": "connected" }] }),
        );
        let mut readings = ConversationReadings::default();
        readings.note_event(
            event_names::SESSION_INFO,
            &json!({ "model": "sonnet", "model_context_limit": 200_000 }),
        );
        readings.note_context_usage(1_500, 500, None);

        take_up_conversation(Some("session-agent".to_owned()), &readings);

        assert_eq!(
            crate::ui::state::get_selected_model().as_deref(),
            Some("session-agent")
        );
        assert_eq!(session_model().as_deref(), Some("sonnet"));
        assert_eq!(MODEL_CONTEXT_LIMIT.load(Ordering::Relaxed), 200_000);
        assert_eq!(CONTEXT_USED.load(Ordering::Relaxed), 2_000);
        // The tally of the conversation before is not this one's.
        assert!(MCP_COUNTS.lock().unwrap().is_none());
        reset_session_status();
    }

    #[test]
    fn later_runs_keep_the_readings_they_did_not_report() {
        let mut earlier = ConversationReadings::default();
        earlier.note_event(event_names::SESSION_INFO, &json!({ "model": "sonnet" }));
        earlier.note_context_usage(10, 1, Some(200_000));
        let mut later = ConversationReadings::default();
        later.note_context_usage(20, 2, None);
        later.note_orchestrated();

        earlier.update_with(later);

        assert_eq!(earlier.session_info, Some(json!({ "model": "sonnet" })));
        assert!(matches!(
            earlier.context_usage,
            Some(ContextUsageReading {
                context_tokens: 20,
                context_window: None,
                ..
            })
        ));
        assert!(earlier.is_orchestrated);
    }

    #[test]
    fn record_session_event_seeds_and_reset_clears() {
        let _guard = state_lock();
        record_session_event(
            event_names::SESSION_INFO,
            &json!({ "model": "gpt-4o", "model_context_limit": 128000 }),
        );
        record_session_event(
            event_names::MCP_STATUS,
            &json!({ "servers": [
                { "server_name": "a", "status": "connected" },
                { "server_name": "b", "status": "failed" }
            ] }),
        );
        record_session_event("aura.progress", &json!({ "model": "other" }));
        assert_eq!(session_model().as_deref(), Some("gpt-4o"));
        assert_eq!(MODEL_CONTEXT_LIMIT.load(Ordering::Relaxed), 128000);
        assert_eq!(
            *MCP_COUNTS.lock().unwrap(),
            Some(McpCounts {
                connected: 1,
                total: 2
            })
        );

        reset_session_status();
        assert_eq!(session_model(), None);
        assert_eq!(MODEL_CONTEXT_LIMIT.load(Ordering::Relaxed), 0);
        assert_eq!(*MCP_COUNTS.lock().unwrap(), None);
    }

    #[test]
    fn session_info_without_a_window_keeps_the_known_one_for_the_same_model() {
        let _guard = state_lock();
        reset_session_status();
        set_session_info("sonnet".to_owned(), Some(500_000));
        // A later turn's session_info that omits the window (or a reading
        // that reported it) leaves the meter's limit alone.
        set_session_info("sonnet".to_owned(), None);
        assert_eq!(MODEL_CONTEXT_LIMIT.load(Ordering::Relaxed), 500_000);
        // A different model's window is unknown until something reports it.
        set_session_info("haiku".to_owned(), None);
        assert_eq!(MODEL_CONTEXT_LIMIT.load(Ordering::Relaxed), 0);
        set_session_info("haiku".to_owned(), Some(200_000));
        assert_eq!(MODEL_CONTEXT_LIMIT.load(Ordering::Relaxed), 200_000);
        reset_session_status();
    }

    #[test]
    fn orchestrated_conversation_shows_the_conversations_context() {
        let _guard = state_lock();
        reset_session_status();
        mark_orchestrated();

        // Worker tool turns stream mid-turn estimates that say nothing about
        // the conversation's own context; they never reach the meter.
        set_mid_turn_context_estimate(180_000);
        assert_eq!(CONTEXT_USED.load(Ordering::Relaxed), 0);
        assert_eq!(capture_snapshot().context, None);

        // The conversation's own reading drives the meter.
        set_context_window_usage(40_000, 1_200, Some(500_000));
        assert_eq!(
            capture_snapshot().context,
            Some(ContextUsage {
                used: 41_200,
                limit: NonZeroU64::new(500_000),
            })
        );
        reset_session_status();
    }

    #[test]
    fn a_previous_turns_reading_still_displays_but_stops_driving_decisions() {
        let _guard = state_lock();
        set_context_window_usage(100_000, 5_000, Some(200_000));
        assert_eq!(fresh_context_fill_ratio(), Some(0.525));

        // A later turn starts without reporting: the gauge keeps showing the
        // last known occupancy rather than blanking...
        begin_turn_context_tracking();
        assert_eq!(CONTEXT_USED.load(Ordering::Relaxed), 105_000);
        assert_eq!(context_fill_ratio(), Some(0.525));

        // ...while compaction decisions see no usable reading.
        assert_eq!(fresh_context_fill_ratio(), None);
        assert_eq!(fresh_context_window_usage(), None);

        // A reading from the current turn drives decisions again.
        set_context_window_usage(150_000, 5_000, Some(200_000));
        assert_eq!(fresh_context_fill_ratio(), Some(0.775));
    }
}
