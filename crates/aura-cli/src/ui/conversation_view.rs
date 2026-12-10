// ---------------------------------------------------------------------------
// The conversation's view, put aside while `/attach` watches a session
// ---------------------------------------------------------------------------

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use crossterm::{cursor, execute};

use crate::api::mcp_status::McpCounts;
use crate::api::types::DisplayEvent;

use super::event_replay::replay_event_log_below_output;
use super::state::{
    CONTEXT_USED, CONTEXT_USED_FRESH, CUMULATIVE_CACHE_READ, CUMULATIVE_COMPLETION,
    CUMULATIVE_PROMPT, CUMULATIVE_SCRATCHPAD_EXTRACTED, CUMULATIVE_SCRATCHPAD_INTERCEPTED,
    EVENT_LOG, MCP_COUNTS, MODEL_CONTEXT_LIMIT, ORCHESTRATED, SESSION_MODEL, SHOWN_SESSION,
    STATUS_ROWS, STREAM_CONV_DIR, STREAM_PANEL, TURN_NOTICES, print_welcome_state, term_size,
};
use super::status_bar::notice_status_rows;
use super::stream_panel::RawSseEvent;

/// A copy of what the screen and status line show of the conversation: its
/// display events, its stream events, what its runs reported, and the
/// notices under the status line.
pub(crate) struct ConversationView {
    display_events: Vec<DisplayEvent>,
    stream_events: Vec<RawSseEvent>,
    next_stream_event_index: usize,
    conversation_dir: Option<PathBuf>,
    session_model: Option<String>,
    model_context_limit: u64,
    mcp_counts: Option<McpCounts>,
    is_orchestrated: bool,
    context_used: u64,
    is_context_used_fresh: bool,
    prompt_tokens: u64,
    completion_tokens: u64,
    cache_read_tokens: u64,
    scratchpad_intercepted: u64,
    scratchpad_extracted: u64,
    turn_notices: Vec<String>,
    shown_session: Option<super::state::ShownSession>,
}

fn copy_of<T: Clone>(value: &Mutex<T>) -> T {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn put<T>(value: &Mutex<T>, new_value: T) {
    *value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = new_value;
}

impl ConversationView {
    /// Copies the conversation's view, so a watched session's runs can
    /// render over it.
    ///
    /// Until the view is put back, stream events are not written to the
    /// conversation's directory. That keeps what is watched out of the
    /// saved conversation.
    pub(crate) fn put_aside() -> Self {
        let (stream_events, next_stream_event_index) = STREAM_PANEL
            .lock()
            .map(|panel| (panel.events.clone(), panel.next_seq))
            .unwrap_or_default();
        let conversation_dir = STREAM_CONV_DIR
            .lock()
            .map(|mut dir| dir.take())
            .unwrap_or_default();
        Self {
            display_events: copy_of(&EVENT_LOG),
            stream_events,
            next_stream_event_index,
            conversation_dir,
            session_model: copy_of(&SESSION_MODEL),
            model_context_limit: MODEL_CONTEXT_LIMIT.load(Ordering::Relaxed),
            mcp_counts: copy_of(&MCP_COUNTS),
            is_orchestrated: ORCHESTRATED.load(Ordering::Relaxed),
            context_used: CONTEXT_USED.load(Ordering::Relaxed),
            is_context_used_fresh: CONTEXT_USED_FRESH.load(Ordering::Relaxed),
            prompt_tokens: copy_of(&CUMULATIVE_PROMPT),
            completion_tokens: copy_of(&CUMULATIVE_COMPLETION),
            cache_read_tokens: copy_of(&CUMULATIVE_CACHE_READ),
            scratchpad_intercepted: copy_of(&CUMULATIVE_SCRATCHPAD_INTERCEPTED),
            scratchpad_extracted: copy_of(&CUMULATIVE_SCRATCHPAD_EXTRACTED),
            turn_notices: copy_of(&TURN_NOTICES),
            shown_session: copy_of(&SHOWN_SESSION),
        }
    }

    /// Whether the conversation shows a prompt. The prompt counts whether it
    /// was sent from this process or resumed, and even if its turn was
    /// cancelled.
    pub(crate) fn shows_a_prompt(&self) -> bool {
        self.display_events
            .iter()
            .any(|event| matches!(event, DisplayEvent::UserInput(_)))
    }

    /// Puts the conversation's view back as it was put aside, without
    /// drawing it.
    fn put_back(self) {
        put(&EVENT_LOG, self.display_events);
        if let Ok(mut panel) = STREAM_PANEL.lock() {
            panel.events = self.stream_events;
            panel.next_seq = self.next_stream_event_index;
            panel.scroll_offset = 0;
            panel.selected_index = 0;
            panel.expanded_index = None;
            panel.focused = false;
        }
        put(&STREAM_CONV_DIR, self.conversation_dir);
        put(&SESSION_MODEL, self.session_model);
        MODEL_CONTEXT_LIMIT.store(self.model_context_limit, Ordering::Relaxed);
        put(&MCP_COUNTS, self.mcp_counts);
        ORCHESTRATED.store(self.is_orchestrated, Ordering::Relaxed);
        CONTEXT_USED.store(self.context_used, Ordering::Relaxed);
        CONTEXT_USED_FRESH.store(self.is_context_used_fresh, Ordering::Relaxed);
        put(&CUMULATIVE_PROMPT, self.prompt_tokens);
        put(&CUMULATIVE_COMPLETION, self.completion_tokens);
        put(&CUMULATIVE_CACHE_READ, self.cache_read_tokens);
        put(
            &CUMULATIVE_SCRATCHPAD_INTERCEPTED,
            self.scratchpad_intercepted,
        );
        put(&CUMULATIVE_SCRATCHPAD_EXTRACTED, self.scratchpad_extracted);
        put(&TURN_NOTICES, self.turn_notices);
        put(&SHOWN_SESSION, self.shown_session);
        STATUS_ROWS.store(notice_status_rows(), Ordering::Relaxed);
    }

    /// Puts the conversation's view back and replays the conversation below
    /// what the screen shows.
    ///
    /// What was shown meanwhile stays in the scrollback. The caller erases
    /// the input frame first and draws it again after.
    pub(crate) fn put_back_below_output(self) {
        self.put_back();
        replay_event_log_below_output();
    }

    /// Puts the conversation's view back and shows it the way a freshly
    /// opened CLI does.
    ///
    /// The screen's contents scroll up into the scrollback, and the welcome
    /// banner is drawn at the top. The caller erases the input frame first
    /// and draws it again after.
    pub(crate) fn put_back_as_just_opened(self) {
        self.put_back();
        let (_, rows) = term_size();
        print!("{}", "\n".repeat(usize::from(rows)));
        let _ = execute!(io::stdout(), cursor::MoveTo(0, 0));
        print_welcome_state();
        let _ = io::stdout().flush();
    }
}
