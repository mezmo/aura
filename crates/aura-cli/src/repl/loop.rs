use anyhow::Result;
use aura_events::CONVERSATION_AGENT_ID;
use crossterm::cursor;
use crossterm::execute;
use crossterm::style::Stylize;

use crate::theme::{AuraStyle, Themed};
use rustyline::error::ReadlineError;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tokio::runtime::Runtime;

use crate::api::mcp_status::McpNotice;
use crate::api::runtime::{ObserverRole, RuntimeApiError};
use crate::api::session_follow::{AcceptedRun, NextRunUpTo, ReadStop};
use crate::api::stream::{StreamHandler, StreamResult};
use crate::api::types::{DisplayEvent, ShellCallDetail, ToolCallInfo, snake_to_pascal_case};
use crate::backend::Backend;
use crate::config::AppConfig;
use crate::event_names;
use crate::repl::commands;
use crate::repl::conversations::ConversationStore;
use crate::repl::history::ConversationHistory;
use crate::repl::input_reader::{self, HISTORY_COUNT, HISTORY_DEPTH, LAST_READLINE_INPUT};
use crate::repl::registry::{self, CommandContext, CommandOutcome};
use crate::repl::telemetry_notice::{FirstMessageConsent, consent_on_first_message};
use crate::tools;
use crate::ui::markdown::{render_markdown, render_summary};
use crate::ui::prompt::{
    ContextWindowUsage, WaveAnimation, cleanup_terminal, clear_display_events, clear_input_hint,
    drain_stdin, erase_input_frame, extend_display_events, frame_lines, fresh_context_fill_ratio,
    fresh_context_window_usage, get_context_tokens, get_selected_model, handle_ctrlc,
    install_sigint_handler, is_expanded_output, is_processing, is_readline_active,
    last_mid_stream_history_entry, load_and_restore_sse_events, lock_term,
    overwrite_orch_task_header_unlocked, prepare_input_line, print_fields_tree,
    print_tool_call_expanded, print_user_echo, print_welcome_state_animated, push_display_event,
    push_mid_stream_history, push_sse_event, random_bullet_color, record_session_event,
    redraw_input_frame, replay_event_log_global, reset_ctrlc_state, reset_input_geometry,
    restore_terminal_mode, seed_model_cache, set_context_window_usage, set_expanded_output,
    set_mid_stream_history, set_mid_turn_context_estimate, set_noncanonical_noecho, set_processing,
    set_readline_active, set_selected_model, set_startup_status, set_status_bar_tokens,
    set_stream_conv_dir, set_welcome_state, setup_terminal, stop_and_clear_animation,
    styled_prompt, take_pending_commands, take_queued_input, task_color_for, text_lines,
    update_status_bar, update_status_bar_unlocked, with_event_log, with_event_log_mut,
};
use crate::ui::session_notes;
use crate::ui::session_watch::ReadOnlyCause;
use crate::ui::welcome::WelcomeState;
use aura_events::RunId;
use aura_events::run::SessionEventRef;

/// Context fill at which an over-long tool result is retried against a
/// compacted conversation.
const AUTO_COMPACT_FILL: f64 = 0.85;
/// How long a prompt waits for the session watch to read the start of a
/// run the server says is going.
const WATCH_CATCH_UP: Duration = Duration::from_secs(1);
/// Context fill at which the user is nudged to compact.
const COMPACT_NUDGE_FILL: f64 = 0.75;
/// Fill the conversation must drop back below before a further nudge is armed,
/// so one long conversation does not nudge on every turn.
const COMPACT_NUDGE_REARM_FILL: f64 = 0.6;

// Re-arming has to sit below the nudge, and the nudge below the retry, or a
// conversation is compacted with no warning first.
const _: () = assert!(COMPACT_NUDGE_REARM_FILL < COMPACT_NUDGE_FILL);
const _: () = assert!(COMPACT_NUDGE_FILL < AUTO_COMPACT_FILL);
const _: () = assert!(AUTO_COMPACT_FILL < 1.0);

/// Whether to nudge at this fill, updating the armed flag.
///
/// Hysteresis between [`COMPACT_NUDGE_FILL`] and [`COMPACT_NUDGE_REARM_FILL`]
/// means a conversation hovering near the threshold nudges once, and
/// compacting it re-arms the next one.
fn should_nudge_at_fill(fill: f64, armed: &mut bool) -> bool {
    if *armed && fill >= COMPACT_NUDGE_FILL {
        *armed = false;
        return true;
    }
    if fill < COMPACT_NUDGE_REARM_FILL {
        *armed = true;
    }
    false
}

/// The user message with the compaction nudge appended, telling the model how
/// full its context window is so it can offer `CompactContext`.
fn compaction_note(input: &str, usage: ContextWindowUsage) -> String {
    format!(
        "{input}\n\n[System note: The context window is {:.0}% full \
         ({} of {} tokens). Ask the user if they'd like to compact the \
         conversation using the CompactContext tool to free context space.]",
        usage.fill() * 100.0,
        usage.used,
        usage.window,
    )
}

/// Repaints the frame after a terminal resize while idle at the prompt.
///
/// Uses an absolute clear+replay+redraw rather than the incremental
/// resize path, which drifts when a reflow scrolls the screen (the
/// saved cursor position becomes stale).
struct ResizeWatcher {
    handle: signal_hook::iterator::Handle,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ResizeWatcher {
    fn spawn() -> std::io::Result<Self> {
        let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGWINCH])?;
        let handle = signals.handle();
        let join = std::thread::spawn(move || {
            // Width we last repainted at. Each SIGWINCH redraws to the current
            // width, so rapid resizes simply track the latest size with no
            // stale-frame lag; identical-width signals are skipped.
            let mut drawn_width = crate::ui::prompt::term_size().0;
            // `forever()` blocks until a signal arrives and ends when the
            // handle is closed on drop.
            for _ in signals.forever() {
                // Only repaint while genuinely idle at the prompt. Otherwise keep
                // the baseline current so we don't repaint spuriously once idle.
                if !is_readline_active() || is_processing() {
                    drawn_width = crate::ui::prompt::term_size().0;
                    continue;
                }
                let width = crate::ui::prompt::term_size().0;
                if width == drawn_width {
                    continue;
                }
                let _term = lock_term();
                // Re-check under the lock: a turn may have started between the
                // signal and acquiring the terminal write lock.
                if is_readline_active() && !is_processing() {
                    let mut stdout = io::stdout();
                    // Batch the clear+repaint into one atomic update where the
                    // terminal supports it, so the redraw doesn't flicker.
                    let _ = execute!(stdout, crossterm::terminal::BeginSynchronizedUpdate);
                    replay_event_log_global();
                    redraw_input_frame();
                    let _ = execute!(stdout, crossterm::terminal::EndSynchronizedUpdate);
                    // Make rustyline fully repaint its line on the next key.
                    crate::ui::state::FORCE_REPAINT.store(true, Ordering::Relaxed);
                }
                drawn_width = width;
            }
        });
        Ok(Self {
            handle,
            join: Some(join),
        })
    }
}

impl Drop for ResizeWatcher {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Orchestrator task tracking — promoted to module scope so reasoning
/// helpers can look up which task a worker's reasoning belongs to.
pub(crate) struct OrchTaskInfo {
    pub header_line_num: u32,
    pub worker_id: String,
    pub tools: Vec<String>,
}

pub(crate) struct OrchDisplayState {
    pub tasks: std::collections::HashMap<String, OrchTaskInfo>,
}

/// Live reasoning state.
///
/// Top-level reasoning (no `parent_agent_id`) renders as a top-level
/// `● Reasoning` header followed by one or more `│ <body>` rows in scrollback.
/// Each `\n` in incoming content pushes a new body row; sub-line content
/// updates the current body row in place via cursor save/move/clear/print/restore.
///
/// Worker reasoning (has `parent_agent_id`) renders as a tree entry inside
/// the worker's task: `└─ ● Reasoning` plus a single `   ⎿ <body>` line that
/// updates in place as chunks arrive. Newlines in worker reasoning are
/// flattened to spaces so the body stays on one line — matching the format
/// of tool-call entries already in the tree.
///
/// Live updates use cursor SavePosition / MoveUp / Clear / Print /
/// RestorePosition (the same pattern the WaveAnimation thread uses for tool
/// duration in-place updates), so the cursor never lives mid-line and the
/// next event lands cleanly.
struct LiveReasoning {
    agent_id: String,
    /// Carried so we can persist it back into the DisplayEvent's fields map
    /// on flush; `is_worker` drives the rendering branch.
    #[allow(dead_code)]
    parent_agent_id: Option<String>,
    /// Task id for worker reasoning (filled in at first chunk via
    /// `orch_state` lookup). `None` for top-level reasoning.
    task_id: Option<String>,
    combined: String,
    fields: BTreeMap<String, serde_json::Value>,
    /// `true` once the header line has been printed to scrollback.
    #[allow(dead_code)]
    started: bool,
    /// Scrollback line number of the first body row. For worker reasoning
    /// this is the single in-place updated row.
    body_line_num: u32,
    /// The body's text so far (worker: shown flattened on one row;
    /// top-level: wrapped across rows).
    body_line_text: String,
    /// Scrollback line number of the top-level body's last row, the one
    /// still taking text.
    open_row_line_num: u32,
    /// Byte offset in `body_line_text` where the open row's text starts.
    open_row_text_start: usize,
    is_worker: bool,
}

/// Worker reasoning body connector (`   ⎿ <text>`). Caller must hold
/// `lock_term()`.
fn write_worker_reasoning_body_line(text: &str) {
    print!(
        "{}{} {}",
        crate::ui::orchestrator::TREE_END_DURATION.themed(AuraStyle::Connector),
        "⎿".themed(AuraStyle::Connector),
        text.themed(AuraStyle::Muted),
    );
}

/// Flatten + truncate worker reasoning body to one terminal row.
fn worker_reasoning_body_for_terminal(text: &str) -> String {
    // Connector width: "   ⎿ " = 5 cols visible.
    let prefix_cols: usize = 5;
    let (term_w, _) = crate::ui::prompt::term_size();
    let avail = (term_w as usize).saturating_sub(prefix_cols).max(8);
    let flattened: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flattened.chars().count() <= avail {
        flattened
    } else {
        let truncated: String = flattened.chars().take(avail.saturating_sub(3)).collect();
        format!("{truncated}...")
    }
}

/// How many rows above the input line the cursor can move up to: the input
/// line's row on screen, since the bottom border, the status rows and the
/// stream panel sit below it. A `MoveUp` past this stops at the top row, so
/// a rewrite of a row further up would draw over whatever is on the top row.
fn rows_reachable_above_input_line() -> u32 {
    let (_, th) = crate::ui::prompt::term_size();
    let below_input_line =
        1 + crate::ui::state::status_rows() + crate::ui::stream_panel::stream_panel_rows();
    u32::from(th.saturating_sub(1 + below_input_line))
}

/// In-place rewrite of the worker reasoning body row.
/// Caller must already hold `lock_term()`. The WaveAnimation is restarted
/// after the worker block opens, so the cursor lives at the input line and
/// we use the same `+3` offset that the animation thread uses for tool
/// durations (line 372 of `ui/animation.rs`).
fn rewrite_worker_reasoning_body_inplace(state: &LiveReasoning, body_text: &str) {
    use std::io::Write;
    let total_sb = crate::ui::prompt::current_orch_scrollback();
    let body_up = (total_sb + 3).saturating_sub(state.body_line_num);
    if body_up == 0 || body_up > rows_reachable_above_input_line() {
        return;
    }
    let mut stdout = std::io::stdout();
    let _ = execute!(stdout, crossterm::cursor::SavePosition);
    let _ = execute!(
        stdout,
        crossterm::cursor::MoveUp(u16::try_from(body_up).unwrap_or(u16::MAX)),
        crossterm::cursor::MoveToColumn(0)
    );
    let _ = execute!(
        stdout,
        crossterm::terminal::Clear(crossterm::terminal::ClearType::CurrentLine)
    );
    write_worker_reasoning_body_line(body_text);
    let _ = execute!(stdout, crossterm::cursor::RestorePosition);
    let _ = stdout.flush();
}

/// Render the top-level `● Reasoning` header and an opening `⎿ ` body row
/// in scrollback. Subsequent reasoning chunks update the body row in-place
/// via the same SavePosition/MoveUp/Clear/Print/RestorePosition pattern
/// that the animation thread uses for tool durations. The cursor lives at
/// the scrollback bottom (spinner is halted before this is called), so
/// the rewrite uses the bare `total_sb - body_line_num` distance.
///
/// `agent_id` is appended when it identifies the coordinator or some other
/// non-default agent (e.g., `● Reasoning - coordinator`); single-agent
/// deployments, whose id is [`CONVERSATION_AGENT_ID`], render just
/// `● Reasoning`.
///
/// Caller must already hold `lock_term()`.
fn open_top_level_reasoning_block(state: &mut LiveReasoning, agent_id: &str) {
    let bullet_color = task_color_for(if agent_id.is_empty() {
        "__orchestrator__"
    } else {
        agent_id
    });
    let header = if agent_id == CONVERSATION_AGENT_ID || agent_id.is_empty() {
        "Reasoning".to_string()
    } else {
        format!("Reasoning - {agent_id}")
    };
    println!(
        "{} {}",
        "●"
            .with(bullet_color)
            .attribute(crossterm::style::Attribute::Bold),
        header
            .as_str()
            .themed(AuraStyle::Primary)
            .attribute(crossterm::style::Attribute::Bold),
    );
    crate::ui::prompt::increment_orch_scrollback();
    // Body row: print "⎿ " (no content yet) and commit with a newline so
    // the body has a stable scrollback index. It is the open row until
    // text fills it and the body moves on to the next.
    print!("{} ", "⎿".themed(AuraStyle::Connector));
    println!();
    crate::ui::prompt::increment_orch_scrollback();
    state.body_line_num = crate::ui::prompt::current_orch_scrollback() - 1;
    state.body_line_text = String::new();
    state.open_row_line_num = state.body_line_num;
    state.open_row_text_start = 0;
    state.started = true;
    // Trailing blank separator row — counted in scrollback so the next
    // event (Plan/Task/Thinking) has a visible gap from the body row.
    // The animation overlay is printed *below* this blank, so the
    // separator stays visible during streaming AND after teardown.
    println!();
    crate::ui::prompt::increment_orch_scrollback();
}

/// Render the worker tree entry: `└─ ● Reasoning` + initial empty body row.
/// Also upgrades any prior tool-call entry's connector from `└─` to `├─`
/// (via `register_orch_reasoning_in_tree`) and registers this entry in
/// `ORCH_LAST_TOOL_LINES` so the next tool call can upgrade reasoning's
/// connector in turn. Caller must already hold `lock_term()`.
fn open_worker_reasoning_block(
    state: &mut LiveReasoning,
    task_id: &str,
    worker_id: &str,
) -> Option<crate::ui::orchestrator::TreeShift> {
    crate::ui::orchestrator::register_orch_reasoning_in_tree(
        task_id,
        worker_id,
        |bullet_line_num, body_line_num| {
            state.body_line_num = body_line_num;
            state.body_line_text = String::new();
            state.started = true;
            let _ = bullet_line_num;
        },
    )
}

/// Apply a chunk of content to the currently-open live block.
/// Caller must already hold `lock_term()`.
///
/// Both top-level and worker reasoning use in-place body rewrites so the
/// cursor never leaves the input line — the WaveAnimation thread can keep
/// ticking in parallel. Both use the animation's `+3` offset (same as the
/// in-flight tool duration updates in `ui/animation.rs`).
///
/// Newlines in incoming content are flattened to spaces — the live body
/// stays on one terminal row to avoid wrapping into the animation rows.
/// The full multi-line content is preserved in `DisplayEvent::Reasoning`
/// for `/expand` replay.
fn apply_reasoning_chunk(state: &mut LiveReasoning, delta: &str) {
    state.combined.push_str(delta);
    state.body_line_text.push_str(delta);
    if state.is_worker {
        let display = worker_reasoning_body_for_terminal(&state.body_line_text);
        rewrite_worker_reasoning_body_inplace(state, &display);
    } else {
        let (rows, _) = rows_from_open_row(
            &state.body_line_text,
            state.open_row_text_start,
            reasoning_row_width(),
        );
        rewrite_open_reasoning_row_inplace(state, rows.first().map_or("", String::as_str));
    }
}

/// One row of a top-level reasoning body.
#[derive(Debug, PartialEq)]
struct ReasoningRow {
    text: String,
    /// Byte offset in the wrapped text where the row after this one starts.
    next_row_start: usize,
}

/// How many columns a top-level reasoning row's text may take: the terminal
/// width less the 2 columns of the `⎿ ` / `  ` row prefix.
fn reasoning_row_width() -> usize {
    let (term_w, _) = crate::ui::prompt::term_size();
    (term_w as usize).saturating_sub(2).max(8)
}

/// Split top-level body content into rows of at most the given width.
/// Each logical line (separated by `\n` in the streamed content) is
/// flattened (consecutive whitespace collapsed) and then word-wrapped. The
/// wrap prefers word boundaries; if a single token is longer than the width
/// it hard-wraps in the middle.
///
/// Each row records where the row after it starts in the given text, so
/// the text from there can be wrapped on its own: a row starts at a word, or
/// inside one it hard-wrapped, so the rows of that text are the rows after
/// it. Returns at least one (possibly empty) row.
fn reasoning_rows(text: &str, row_width: usize) -> Vec<ReasoningRow> {
    let mut rows = Vec::new();
    let mut line_start = 0;
    for line in text.split('\n') {
        let line_end = line_start + line.len();
        let next_line_start = if line_end < text.len() {
            line_end + 1
        } else {
            line_end
        };
        // The line's words joined by single spaces, with the offset in the
        // text of each char. A joining space gets its next word's offset.
        let mut chars: Vec<char> = Vec::new();
        let mut char_starts: Vec<usize> = Vec::new();
        for word in line.split_whitespace() {
            let word_start = line_start + (word.as_ptr() as usize - line.as_ptr() as usize);
            if !chars.is_empty() {
                chars.push(' ');
                char_starts.push(word_start);
            }
            for (offset, c) in word.char_indices() {
                chars.push(c);
                char_starts.push(word_start + offset);
            }
        }
        if chars.is_empty() {
            rows.push(ReasoningRow {
                text: String::new(),
                next_row_start: next_line_start,
            });
        }
        let mut start = 0;
        while start < chars.len() {
            if chars.len() - start <= row_width {
                rows.push(ReasoningRow {
                    text: chars[start..].iter().collect(),
                    next_row_start: next_line_start,
                });
                break;
            }
            let hard_end = start + row_width;
            // Prefer a soft break at the last space within [start, hard_end).
            let mut soft_end = hard_end;
            while soft_end > start && chars[soft_end - 1] != ' ' {
                soft_end -= 1;
            }
            let wrap_end = if soft_end > start { soft_end } else { hard_end };
            // The next row starts past the spaces broken on.
            let mut next = wrap_end;
            while next < chars.len() && chars[next] == ' ' {
                next += 1;
            }
            let row_text: String = chars[start..wrap_end].iter().collect();
            rows.push(ReasoningRow {
                text: row_text.trim_end().to_string(),
                next_row_start: char_starts.get(next).copied().unwrap_or(next_line_start),
            });
            start = next;
        }
        line_start = next_line_start;
    }
    if rows.is_empty() {
        rows.push(ReasoningRow {
            text: String::new(),
            next_row_start: text.len(),
        });
    }
    rows
}

/// The rows of the given body text from its open row on, wrapped at the
/// given width, and the offset where the last of them, the open row once
/// they are printed, starts. Every row before the last is complete: text
/// arriving later changes only the last.
fn rows_from_open_row(
    text: &str,
    open_row_text_start: usize,
    row_width: usize,
) -> (Vec<String>, usize) {
    let rows = reasoning_rows(&text[open_row_text_start..], row_width);
    let last_row_start = rows
        .len()
        .checked_sub(2)
        .map_or(0, |before_last| rows[before_last].next_row_start);
    (
        rows.into_iter().map(|row| row.text).collect(),
        open_row_text_start + last_row_start,
    )
}

/// The connector a top-level body row starts with: `⎿` on the first row
/// (descent from the bullet), two spaces on the rest so the text stays
/// aligned under the connector.
fn reasoning_row_connector(state: &LiveReasoning, line_num: u32) -> &'static str {
    if line_num == state.body_line_num {
        "⎿"
    } else {
        " "
    }
}

/// In-place rewrite of the top-level body's open row with the given text.
/// The WaveAnimation is running (cursor at the input line); we use the same
/// `+3` offset that the animation thread uses for tool durations to find
/// how far up the row is, above the anim overlay. A row the cursor cannot
/// reach is skipped rather than drawn over the top row of the screen.
///
/// Caller must already hold `lock_term()`.
fn rewrite_open_reasoning_row_inplace(state: &LiveReasoning, row_text: &str) {
    use std::io::Write;
    let total_sb = crate::ui::prompt::current_orch_scrollback();
    let row_up = (total_sb + 3).saturating_sub(state.open_row_line_num);
    if row_up == 0 || row_up > rows_reachable_above_input_line() {
        return;
    }
    let mut stdout = std::io::stdout();
    let _ = execute!(
        stdout,
        crossterm::cursor::SavePosition,
        crossterm::cursor::MoveUp(u16::try_from(row_up).unwrap_or(u16::MAX)),
        crossterm::cursor::MoveToColumn(0),
        crossterm::terminal::Clear(crossterm::terminal::ClearType::CurrentLine)
    );
    print!(
        "{} {}",
        reasoning_row_connector(state, state.open_row_line_num).themed(AuraStyle::Connector),
        row_text.themed(AuraStyle::Muted),
    );
    let _ = execute!(stdout, crossterm::cursor::RestorePosition);
    let _ = stdout.flush();
}

/// Prints the top-level body's rows from its open row on, each with its
/// text, then a blank separator row, and moves the open row to the last of
/// them. A complete row is printed once and never drawn again, so a body
/// taller than the screen keeps every row, and a resize changes only the
/// rows not printed yet.
///
/// The rows start on the open row, which sits above the separator, both
/// overwritten in place. On a screen too short to reach the open row from
/// the cursor, they start at the cursor instead.
///
/// Caller must already hold `lock_term()` and have erased the input frame,
/// so the cursor is on the row below the separator.
fn print_reasoning_rows_from_open_row(state: &mut LiveReasoning) {
    use std::io::Write;
    let (rows, last_row_start) = rows_from_open_row(
        &state.body_line_text,
        state.open_row_text_start,
        reasoning_row_width(),
    );
    let total_sb = crate::ui::prompt::current_orch_scrollback();
    let open_row_up = total_sb.saturating_sub(state.open_row_line_num);
    // The cursor is on the frame's top border, one row above the input line.
    let reachable_above_cursor = rows_reachable_above_input_line().saturating_sub(1);
    let mut stdout = std::io::stdout();
    let first_line_num = if open_row_up > 0 && open_row_up <= reachable_above_cursor {
        let _ = execute!(
            stdout,
            crossterm::cursor::MoveUp(u16::try_from(open_row_up).unwrap_or(u16::MAX))
        );
        state.open_row_line_num
    } else {
        total_sb
    };
    let mut line_num = first_line_num;
    for row_text in &rows {
        let _ = execute!(
            stdout,
            crossterm::cursor::MoveToColumn(0),
            crossterm::terminal::Clear(crossterm::terminal::ClearType::CurrentLine)
        );
        println!(
            "{} {}",
            reasoning_row_connector(state, line_num).themed(AuraStyle::Connector),
            row_text.as_str().themed(AuraStyle::Muted),
        );
        line_num += 1;
    }
    let _ = execute!(
        stdout,
        crossterm::cursor::MoveToColumn(0),
        crossterm::terminal::Clear(crossterm::terminal::ClearType::CurrentLine)
    );
    println!();
    let _ = stdout.flush();
    // Each row printed past the old cursor is a new scrollback row.
    for _ in total_sb..line_num + 1 {
        crate::ui::prompt::increment_orch_scrollback();
    }
    state.open_row_line_num = line_num - 1;
    state.open_row_text_start = last_row_start;
}

/// Persist the live reasoning block as a `DisplayEvent::Reasoning` so
/// replay/resume see one block per agent stretch.
///
/// Returns `true` when a top-level block was flushed — the caller (the
/// orchestrator-event handler) uses this to defer a separator blank row
/// until AFTER `erase_input_frame` has run, so the println lands in
/// scrollback rather than clobbering the live input frame.
///
/// No terminal output happens inside this function: the body row already
/// lives in scrollback at `body_line_num`, and the deferred separator
/// (when applicable) is committed by the caller.
fn flush_live_reasoning(state: &Arc<Mutex<Option<LiveReasoning>>>) -> bool {
    let Some(s) = state.lock().ok().and_then(|mut g| g.take()) else {
        return false;
    };
    if s.combined.is_empty() {
        return false;
    }
    let was_top_level = !s.is_worker;
    persist_reasoning_display_event(s);
    was_top_level
}

/// Scrollback line for an `approval_requested` event. Route-neutral: the
/// event carries no route, and a conversational `approval_pending` prompt
/// appends below this line rather than replacing it, so the wording must
/// not claim a route.
fn approval_requested_line(requested: &aura_events::ApprovalRequested) -> String {
    use aura_events::ApprovalOriginWire;
    let origin = match &requested.origin {
        ApprovalOriginWire::ConfigGate {
            matched_pattern, ..
        } => {
            format!("config gate · {matched_pattern}")
        }
        ApprovalOriginWire::AgentRequested { .. } => "agent requested".to_string(),
        ApprovalOriginWire::Unknown => "unknown origin".to_string(),
    };
    format!("⏸ Approval requested — {} ({origin})", requested.tool_name)
}

/// Style and scrollback line for an `approval_completed` outcome.
fn approval_outcome_line(outcome: &aura_events::ApprovalOutcomeWire) -> (AuraStyle, String) {
    use aura_events::ApprovalOutcomeWire;
    let (style, label, detail) = match outcome {
        ApprovalOutcomeWire::Approved => (AuraStyle::Success, "✓ Approved", String::new()),
        ApprovalOutcomeWire::Denied { reason } => (
            AuraStyle::Warning,
            "✗ Denied",
            reason
                .as_ref()
                .map(|r| format!(" — {r}"))
                .unwrap_or_default(),
        ),
        ApprovalOutcomeWire::TimedOut { waited_ms } => {
            (AuraStyle::Muted, "⏱ Timed out", format!(" ({waited_ms}ms)"))
        }
        ApprovalOutcomeWire::Cancelled { reason } => {
            (AuraStyle::Error, "✗ Cancelled", format!(" — {reason:?}"))
        }
        ApprovalOutcomeWire::Errored { message } => {
            (AuraStyle::Error, "✗ Error", format!(" — {message}"))
        }
        ApprovalOutcomeWire::Unknown => (
            AuraStyle::Muted,
            "? Ended",
            " (unknown outcome)".to_string(),
        ),
    };
    (style, format!("⏺ Approval {label}{detail}"))
}

/// Live worker reasoning blocks, one per concurrently-executing task.
/// Keyed by `task_id` so interleaved deltas from same-wave workers each
/// update their own tree row instead of contending for a single block.
type LiveWorkerReasoningMap = Arc<Mutex<std::collections::HashMap<String, LiveReasoning>>>;

/// Close one task's live worker reasoning block, persisting it as a
/// `DisplayEvent::Reasoning`. No terminal output happens here — the body
/// row already lives in scrollback at its recorded line.
fn flush_worker_reasoning_for_task(map: &LiveWorkerReasoningMap, task_id: &str) {
    let Some(s) = map.lock().ok().and_then(|mut g| g.remove(task_id)) else {
        return;
    };
    if s.combined.is_empty() {
        return;
    }
    persist_reasoning_display_event(s);
}

/// Close every live worker reasoning block (end of stream, or an event —
/// e.g. an approval prompt — that takes over the terminal).
fn flush_all_worker_reasoning(map: &LiveWorkerReasoningMap) {
    let mut states: Vec<(String, LiveReasoning)> = match map.lock() {
        Ok(mut g) => g.drain().collect(),
        Err(_) => return,
    };
    // HashMap drain order is arbitrary; sort by task id so replay order is
    // deterministic.
    states.sort_by(|(a, _), (b, _)| a.cmp(b));
    for (_, s) in states {
        if !s.combined.is_empty() {
            persist_reasoning_display_event(s);
        }
    }
}

/// Record a closed reasoning block as a `DisplayEvent::Reasoning` for
/// replay/resume, with `content` holding the full accumulated text.
fn persist_reasoning_display_event(s: LiveReasoning) {
    let mut fields = s.fields;
    fields.insert(
        "content".to_string(),
        serde_json::Value::String(s.combined.clone()),
    );
    push_display_event(DisplayEvent::Reasoning {
        content: s.combined,
        agent_id: s.agent_id,
        fields,
    });
}

/// Orchestrator events that actually `println!` scrollback content.
/// `flush_live_reasoning` must run before these so the open reasoning block
/// closes cleanly and the next event lands on its own row. Events that only
/// touch the spinner sub-line or do in-place updates (`worker_reasoning`,
/// `synthesizing`) are deliberately excluded — flushing on them would slice
/// multi-chunk reasoning into separate `DisplayEvent::Reasoning` entries, one
/// per delta.
fn orch_event_prints_scrollback(event_name: &str) -> bool {
    matches!(
        event_name,
        event_names::PLAN_CREATED
            | event_names::TASK_STARTED
            | event_names::TOOL_CALL_STARTED
            | event_names::TOOL_CALL_COMPLETED
            | event_names::TASK_COMPLETED
            | event_names::ITERATION_COMPLETE
    )
}

/// Bare-word aliases for slash commands that are not themselves command names —
/// abbreviations and editor-isms (vim's `:q`, a lone `?`) typed without a
/// leading slash. Each maps to the canonical command name to suggest, resolved
/// through [`registry`] at lookup time.
///
/// Inputs that match a command name directly (`clear`, `model`, …) resolve
/// against the registry in [`command_hint`] and have no entry here.
const COMMAND_ALIASES: &[(&str, &str)] = &[
    ("q", "/quit"),
    (":q", "/quit"),
    (":wq", "/quit"),
    (":x", "/quit"),
    ("bye", "/exit"),
    ("logout", "/exit"),
    ("?", "/help"),
];

/// Returns the slash command to suggest for a bare, slash-less word, or `None`
/// when the input is neither a command name nor a known alias.
///
/// Matches case-insensitively against the trimmed input — first against
/// registered command names (bare `clear` resolves to `/clear`), then against
/// [`COMMAND_ALIASES`]. Multi-word input never matches. The result is advisory:
/// a suggestion to surface, not a command to run.
fn command_hint(input: &str) -> Option<&'static str> {
    let trimmed = input.trim();
    // A command word is a single token; multi-word input is ordinary chat.
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(cmd) = registry::lookup(&format!("/{lower}")) {
        return Some(cmd.name);
    }
    COMMAND_ALIASES
        .iter()
        .find(|(bare, _)| *bare == lower)
        .and_then(|(_, name)| registry::lookup(name))
        .map(|cmd| cmd.name)
}

pub fn run_repl(
    rt: &Runtime,
    config: AppConfig,
    mut permissions: crate::permissions::PermissionChecker,
    backend: &Backend,
    post_launch_warning: Option<String>,
    telemetry: &aura_telemetry::TelemetryHandle,
    is_standalone: bool,
) -> Result<()> {
    let mut conversation = ConversationHistory::new(config.system_prompt.as_deref());
    let _terminal_status = crate::ui::terminal_status::session();

    // Catch SIGINT so Ctrl-C works even when ISIG is unexpectedly enabled.
    install_sigint_handler();

    // Reset shared globals for this REPL session
    clear_display_events();
    set_expanded_output(false);
    // The starting model (`--model`, `AURA_MODEL`, then `cli.toml`) is
    // selected now and again for each new conversation `/clear` opens.
    crate::ui::state::set_starting_model(config.model.clone());
    backend.setup_model_cache(&config);
    let mut conv_store: Option<ConversationStore> = backend.new_conversation().ok();
    // Per-process UUID used as the chat-session-id fallback when ConversationStore
    // can't be created (e.g. ~/.aura/conversations is unwritable). Without it, every
    // request would share a blank x-chat-session-id and collapse server-side
    // tracing/cancellation across unrelated turns.
    let fallback_session_uuid = uuid::Uuid::new_v4().to_string();
    set_stream_conv_dir(
        conv_store
            .as_ref()
            .and_then(|s| s.dir().map(std::path::Path::to_path_buf)),
    );

    // Persist the resolved system prompt for this conversation (enables comparison on resume)
    if let (Some(store), Some(prompt)) = (&conv_store, &config.system_prompt) {
        store.save_system_prompt(prompt);
    }

    // Context compaction state
    let mut compact_nudge_armed = true;
    let mut compact_hint: Option<ContextWindowUsage> = None;

    // Handle --resume flag. A conversation kept on the server is read back
    // from its session once the prompt is ready, below. Otherwise it is
    // loaded from disk.
    let runtime_http = backend
        .as_http()
        .filter(|http| http.runtime_client().is_some());
    let mut session_to_resume: Option<aura_events::SessionId> = None;
    if let (Some(resume_id), Some(http)) = (&config.resume, runtime_http) {
        match commands::find_conversation_on_server(rt, http, resume_id) {
            Ok(session) => session_to_resume = Some(session),
            Err(why) => {
                eprintln!("{why}");
                anyhow::bail!("Could not resume conversation '{resume_id}'");
            }
        }
    } else if let Some(ref resume_id) = config.resume {
        match commands::resume_conversation(resume_id, config.system_prompt.as_deref()) {
            Some((store, history, events, was_expanded, _usage_totals)) => {
                // Delete the empty conversation that was just created
                if let Some(old) = conv_store.take() {
                    old.delete();
                }
                conv_store = Some(store);
                set_stream_conv_dir(
                    conv_store
                        .as_ref()
                        .and_then(|s| s.dir().map(std::path::Path::to_path_buf)),
                );
                conversation = history;
                clear_display_events();
                extend_display_events(events);
                set_expanded_output(was_expanded);
                // Restore SSE stream panel events
                if let Some(ref s) = conv_store {
                    if let Some(dir) = s.dir() {
                        load_and_restore_sse_events(dir);
                    }

                    if let Some(model) = s.load_model() {
                        set_selected_model(Some(model));
                    }

                    // Restore model cache from resumed conversation
                    if let Some(models) = s.load_models_cache() {
                        seed_model_cache(models);
                    }

                    // If system prompt was changed during resume conflict resolution, persist it
                    if let Some(ref prompt) = config.system_prompt {
                        s.save_system_prompt(prompt);
                    }
                }
            }
            None => {
                // resume_conversation already printed the error
                anyhow::bail!("Could not resume conversation '{}'", resume_id);
            }
        }
    }

    let history_path = input_reader::get_history_path();
    let mut input_reader: rustyline::Editor<
        input_reader::AuraHelper,
        rustyline::history::FileHistory,
    > = input_reader::create_input_reader()?;
    crate::ui::prompt_handoff::install(&mut input_reader);
    // Load per-conversation input history when resuming; otherwise start fresh.
    HISTORY_DEPTH.store(0, Ordering::Relaxed);
    if let Some(ref store) = conv_store {
        let entries = store.load_input_history();
        HISTORY_COUNT.store(entries.len(), Ordering::Relaxed);
        for entry in &entries {
            let _ = input_reader.add_history_entry(entry);
        }
        set_mid_stream_history(entries);
    } else {
        HISTORY_COUNT.store(0, Ordering::Relaxed);
        set_mid_stream_history(Vec::new());
    }

    // Build the banner status line (cli version + connected server) once; the
    // welcome template renders it where the working directory used to appear.
    // `/clear` and `/resume` re-pick the welcome, so stash it for reuse.
    let server = rt.block_on(backend.connection_summary());
    set_startup_status(format!(
        "aura-cli v{} · {}",
        env!("CARGO_PKG_VERSION"),
        server
    ));

    // First-run telemetry notice: the REPL is the interactive surface
    // where consent is obtained. If no preference is recorded yet
    // (state == Unknown), present the one-time notice before any other
    // output. Telemetry stays held until the user's first non-opt-out
    // input enables it (see the first-input gate in the loop below).
    let needs_consent = matches!(telemetry.state(), aura_telemetry::TelemetryState::Unknown);
    if needs_consent {
        crate::repl::telemetry_notice::present_notice();
    }

    show_session_of_conversation(backend, &conversation, &conv_store);
    // The status line names the session --resume reads back, which becomes
    // the conversation once it is read. A resume that does not take it over
    // names the conversation's own session again (`resume_from_server`).
    if let Some(session) = &session_to_resume {
        crate::ui::state::set_shown_session(Some(crate::ui::state::ShownSession::MaybeOnServer(
            session.clone(),
        )));
    }
    // Pick the welcome content + colors once; reused on /expand and /resume replays.
    set_welcome_state(WelcomeState::pick());
    // Visual flourish gate: only run the fade-in animation under `--pretty`.
    // Default is the static print so logs/CI/screen-readers stay predictable.
    if config.pretty {
        print_welcome_state_animated();
    } else {
        crate::ui::prompt::print_welcome_state();
    }
    let startup_agent = rt.block_on(backend.startup_agent_overview());
    if let Some(agent) = startup_agent {
        crate::ui::agent_overview::print_agent_overview(&agent);
        crate::ui::agent_overview::print_startup_cta(&agent);
    }
    setup_terminal();

    // Coordinate session telemetry here: Enabled sessions start now;
    // Unknown sessions defer until the first submitted chat message.
    let mut telemetry_lifecycle = ReplTelemetryLifecycle::new(
        telemetry,
        aura_telemetry::events::CliSessionStarted {
            interactive: true,
            standalone_mode: is_standalone,
            client_tools_enabled: config.enable_client_tools,
        },
        needs_consent,
    );

    // If resuming, replay the event log so the user sees the conversation
    let has_events = with_event_log(|log| !log.is_empty());
    if config.resume.is_some() && has_events {
        erase_input_frame();
        // Replay seeds the token counters from the usage ledger.
        replay_event_log_global();
        redraw_input_frame();
    }

    // Show post-launch warning if any (A2, C1, C2, C3 scenarios)
    if let Some(ref warning) = post_launch_warning {
        erase_input_frame();
        println!(
            "{}",
            format!("Warning: {}", warning).themed(AuraStyle::Warning),
        );
        println!();
        redraw_input_frame();
    }

    // Redraw the frame on terminal resize while idle at the prompt. Dropped
    // (which stops the thread) when `run_repl` returns via any path. If signal
    // registration fails we simply skip auto-redraw rather than abort the REPL.
    let _resize_watcher = ResizeWatcher::spawn().ok();

    let input_buf: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    // Restore any partially-typed input from a previous session
    let mut initial_input = conv_store
        .as_ref()
        .and_then(|s| s.load_pending_input())
        .unwrap_or_default();
    let mut auto_submit = false;
    // The lines that wait while a command typed meanwhile runs: the
    // commands typed after it, then the prompt or text that waited. The
    // next one goes on the input line once the command is handled.
    let mut waiting_lines = WaitingLines::default();
    // The echo of a prompt the server refused for its agent stays on screen
    // above the question, so the prompt is not echoed again when it is sent.
    let mut is_refused_prompt_still_shown = false;

    // Read back the conversation kept on the server that --resume named.
    let mut is_quit_at_start = false;
    if let Some(session) = session_to_resume {
        // The reading prints below the welcome, in place of the frame
        // drawn under it.
        erase_input_frame();
        match resume_from_server(
            rt,
            backend,
            &input_buf,
            session,
            &config,
            &mut conversation,
            &mut conv_store,
            &mut input_reader,
        ) {
            InputAfterFollowing::Quit => is_quit_at_start = true,
            InputAfterFollowing::Lines(lines) => {
                WaitingLine {
                    text: initial_input,
                    is_submitted: auto_submit,
                } = waiting_lines.next_line_after_adding(lines);
            }
        }
    }

    // Every outer-loop exit assigns this before the post-loop read;
    // leaving it uninitialized lets the compiler prove complete coverage.
    let exit_reason: aura_telemetry::events::ExitReason;

    loop {
        if is_quit_at_start {
            exit_reason = aura_telemetry::events::ExitReason::Quit;
            break;
        }
        // Frame is already drawn (by setup or previous iteration).
        // Restore normal terminal mode and show cursor for readline.
        let _ = execute!(io::stdout(), cursor::Show);
        restore_terminal_mode();

        let was_auto_submit = auto_submit;
        let readline = if auto_submit {
            // Queued input — skip readline entirely
            let queued = std::mem::take(&mut initial_input);
            auto_submit = false;
            Ok(queued)
        } else if initial_input.is_empty() {
            set_readline_active(true);
            let result = input_reader.readline(&styled_prompt());
            set_readline_active(false);
            result
        } else {
            set_readline_active(true);
            let result = input_reader.readline_with_initial(&styled_prompt(), (&initial_input, ""));
            set_readline_active(false);
            initial_input.clear();
            result
        };

        // A run another client started on the session, or notes on the
        // session, took over the prompt. Show them, then give the typed text
        // back to the prompt.
        if !was_auto_submit && crate::ui::prompt_handoff::after_readline(&readline) {
            let typed = LAST_READLINE_INPUT
                .lock()
                .map(|line| line.clone())
                .unwrap_or_default();
            move_to_frame_end_after_readline();
            erase_input_frame();
            reset_input_geometry();
            for note in crate::ui::session_watch::take_notes_for_the_prompt() {
                session_notes::print_note(&note);
            }
            let runs = runs_of_other_clients_to_show(rt, backend, &conv_store);
            let (Some((session, first_run)), Some(http)) = (runs, backend.as_http()) else {
                redraw_input_frame();
                initial_input = typed;
                continue;
            };
            let mut followed = follow_runs_of_other_clients(
                rt,
                http,
                &input_buf,
                &session,
                FollowStart::Run(first_run),
                ReasonToFollow::StartedAtThePrompt(typed),
            );
            add_turns_of_other_clients(&mut followed, &mut conversation, &conv_store);
            let InputAfterFollowing::Lines(lines) = input_after_following(
                WaitingInput::TypedLine(followed.on_input_line),
                &followed.end,
            ) else {
                exit_reason = aura_telemetry::events::ExitReason::Quit;
                break;
            };
            WaitingLine {
                text: initial_input,
                is_submitted: auto_submit,
            } = waiting_lines.next_line_after_adding(lines);
            continue;
        }

        match readline {
            Ok(line) => {
                clear_input_hint();
                reset_ctrlc_state();
                // Clear the snapshot — this input was submitted, not abandoned.
                if let Ok(mut g) = LAST_READLINE_INPUT.lock() {
                    g.clear();
                }
                let mut input = line.trim().to_string();
                // What happens to the turn's run once nothing claims it, for
                // example when the CLI quits.
                let mut turn_liveness = aura_events::run::LivenessPolicy::Cancel;
                if input.is_empty() {
                    if !was_auto_submit {
                        // Readline's Enter moved cursor to bottom border line.
                        // Move back up to input line so the frame is consistent.
                        let _ = execute!(io::stdout(), cursor::MoveUp(1));
                        // Refresh status bar in case a hint (e.g. "?") was showing
                        update_status_bar();
                    }
                    continue;
                }

                // Skip contiguous duplicate history entries so up/down
                // navigation jumps past repeated identical inputs.
                let is_dup = last_mid_stream_history_entry().as_deref() == Some(input.as_str());
                if !is_dup {
                    let _ = input_reader.add_history_entry(&input);
                    HISTORY_COUNT.fetch_add(1, Ordering::Relaxed);
                }
                HISTORY_DEPTH.store(0, Ordering::Relaxed);
                push_mid_stream_history(input.clone());

                if was_auto_submit {
                    // Auto-submit: the frame is already drawn, so erase it. The
                    // prompt is echoed where it is sent, as a typed one is.
                    let _ = execute!(io::stdout(), cursor::Hide);
                    erase_input_frame();
                    reset_input_geometry();
                } else {
                    // After Enter, rustyline moved cursor one row below the text end
                    // (row = text_lines). Navigate to the frame's last input row
                    // (row = frame_lines - 1) so erase_input_frame works correctly.
                    // With a deferred shrink the frame may be further down than
                    // the text, so we can't just MoveUp(1).
                    let _ = execute!(io::stdout(), cursor::Hide);
                    let fl = i32::from(frame_lines());
                    let tl = i32::from(text_lines());
                    let move_to_frame_end = (fl - 1) - tl; // normally -1
                    if move_to_frame_end >= 0 {
                        let _ = execute!(
                            io::stdout(),
                            cursor::MoveDown(u16::try_from(move_to_frame_end).unwrap_or(u16::MAX))
                        );
                    } else {
                        let _ = execute!(
                            io::stdout(),
                            cursor::MoveUp(u16::try_from(-move_to_frame_end).unwrap_or(u16::MAX))
                        );
                    }
                    erase_input_frame();
                    reset_input_geometry();
                }

                // The lines that waited go on while commands are handled.
                // Anything else drops them.
                let lines_after_command = std::mem::take(&mut waiting_lines);
                if input.starts_with('/') {
                    let mut ctx = CommandContext {
                        conversation: &mut conversation,
                        conv_store: &mut conv_store,
                        input_reader: &mut input_reader,
                        telemetry,
                        rt,
                        backend,
                    };
                    match registry::dispatch(&input, &mut ctx) {
                        Some(CommandOutcome::Exit) => {
                            exit_reason = aura_telemetry::events::ExitReason::Quit;
                            break;
                        }
                        Some(CommandOutcome::Reinject(new_input)) => {
                            initial_input = new_input;
                            continue;
                        }
                        Some(CommandOutcome::Handled(_)) => {
                            waiting_lines = lines_after_command;
                            WaitingLine {
                                text: initial_input,
                                is_submitted: auto_submit,
                            } = waiting_lines.next_line();
                            continue;
                        }
                        Some(CommandOutcome::Attach(session, mode)) => {
                            waiting_lines = lines_after_command;
                            match attach_to_session(
                                rt,
                                backend,
                                &input_buf,
                                session,
                                mode,
                                &config,
                                &mut conversation,
                                &mut conv_store,
                            ) {
                                InputAfterFollowing::Quit => {
                                    exit_reason = aura_telemetry::events::ExitReason::Quit;
                                    break;
                                }
                                InputAfterFollowing::Lines(lines) => {
                                    WaitingLine {
                                        text: initial_input,
                                        is_submitted: auto_submit,
                                    } = waiting_lines.next_line_after_adding(lines);
                                    continue;
                                }
                            }
                        }
                        Some(CommandOutcome::ResumeFromServer(session)) => {
                            waiting_lines = lines_after_command;
                            match resume_from_server(
                                rt,
                                backend,
                                &input_buf,
                                session,
                                &config,
                                &mut conversation,
                                &mut conv_store,
                                &mut input_reader,
                            ) {
                                InputAfterFollowing::Quit => {
                                    exit_reason = aura_telemetry::events::ExitReason::Quit;
                                    break;
                                }
                                InputAfterFollowing::Lines(lines) => {
                                    WaitingLine {
                                        text: initial_input,
                                        is_submitted: auto_submit,
                                    } = waiting_lines.next_line_after_adding(lines);
                                    continue;
                                }
                            }
                        }
                        Some(CommandOutcome::SendDetached(prompt)) => {
                            input = prompt;
                            turn_liveness = aura_events::run::LivenessPolicy::Continue;
                        }
                        None => {
                            // Unknown command — don't send to API
                            println!("Unknown command: {}", input);
                            println!("Type /help for available commands.");
                            redraw_input_frame();
                            continue;
                        }
                    }
                } else if let Some(suggestion) = command_hint(&input) {
                    println!(
                        "{}",
                        format!("This REPL uses slash commands. Did you mean {suggestion} ?")
                            .themed(AuraStyle::Muted),
                    );
                    redraw_input_frame();
                    continue;
                }

                // The conversation's session is read-only: the server does
                // not have it, or cannot be reached. A prompt cannot run on
                // it, and the CLI never starts another session in its place.
                // Commands still work, and the prompt stays on the input
                // line.
                if let Some(cause) = session_of_conversation(&conv_store)
                    .and_then(|session| crate::ui::session_watch::read_only_cause_of(&session))
                {
                    println!(
                        "{}",
                        format!("read-only: {}; the prompt was not sent", cause.describe())
                            .themed(AuraStyle::Error),
                    );
                    redraw_input_frame();
                    initial_input = prompt_as_typed(&input, turn_liveness);
                    continue;
                }

                // If another client's run on the session is going, or has not
                // been shown yet, the prompt waits for it. The prompt is
                // queued, like a prompt typed during a turn.
                if let Some((session, first_run)) =
                    runs_of_other_clients_to_show(rt, backend, &conv_store)
                {
                    let prompt = prompt_as_typed(&input, turn_liveness);
                    let Some(http) = backend.as_http() else {
                        continue;
                    };
                    let mut followed = follow_runs_of_other_clients(
                        rt,
                        http,
                        &input_buf,
                        &session,
                        FollowStart::Run(first_run),
                        ReasonToFollow::QueuedPrompt(prompt.clone()),
                    );
                    add_turns_of_other_clients(&mut followed, &mut conversation, &conv_store);
                    let InputAfterFollowing::Lines(lines) =
                        input_after_following(WaitingInput::QueuedPrompt(prompt), &followed.end)
                    else {
                        exit_reason = aura_telemetry::events::ExitReason::Quit;
                        break;
                    };
                    WaitingLine {
                        text: initial_input,
                        is_submitted: auto_submit,
                    } = waiting_lines.next_line_after_adding(lines);
                    continue;
                }

                // First-message consent gate (runs once, on the first input
                // that is actually submitted to the agent after the notice
                // was shown). Implied consent is tied to the act of sending a
                // message — slash commands (`/telemetry …`, typos, `/quit`)
                // were dispatched above and never grant consent. The decision
                // is derived from the telemetry state those commands left
                // behind, so the gate can't drift from the command parser.
                if telemetry_lifecycle.on_first_message()
                    && let Err(e) = crate::config::save_telemetry_enabled_to_global_cli_toml(true)
                {
                    eprintln!("warning: could not persist telemetry preference: {e}");
                }

                // One chat turn begins. Paired 1:1 with the completed event
                // below, fired once per turn regardless of backend (held and
                // unsent unless telemetry is Enabled).
                telemetry.capture(aura_telemetry::events::ChatRequestStarted {});

                // Append the compaction nudge to the user message if one is pending
                match compact_hint.take() {
                    Some(usage) => conversation.add_user(&compaction_note(&input, usage)),
                    None => conversation.add_user(&input),
                }

                // Persist: set conversation name from first user input
                if let Some(ref store) = conv_store {
                    store.set_name_if_empty(&input);
                }

                // Track event_log length so we can find new usage events after the turn
                let event_log_turn_start = with_event_log(|log| log.len());

                // Echo user input then start animation (which draws the frame)
                let is_turn_detached = turn_liveness == aura_events::run::LivenessPolicy::Continue;
                // The rows the echo takes, with the note under it.
                let rows_of_prompt_echo = if std::mem::take(&mut is_refused_prompt_still_shown) {
                    0
                } else {
                    print_user_echo(&input);
                    println!();
                    let rows_of_echo = crate::ui::event_replay::user_echo_rows(&input) + 1;
                    if is_turn_detached {
                        crate::ui::session_notes::print_note(DETACHED_TURN_NOTE);
                        rows_of_echo + rows_of_note(DETACHED_TURN_NOTE)
                    } else {
                        rows_of_echo
                    }
                };
                crate::ui::state::IS_TURN_DETACHED.store(is_turn_detached, Ordering::Relaxed);

                // Record UserInput event now (before streaming) so it
                // precedes any orchestrator events pushed during the turn.
                push_display_event(DisplayEvent::UserInput(input.clone()));
                // The prompt starts a run on the session, so it is not new.
                show_session_of_conversation(backend, &conversation, &conv_store);

                // Clear input buffer and enter non-canonical no-echo mode for processing
                if let Ok(mut buf) = input_buf.lock() {
                    buf.clear();
                }
                set_noncanonical_noecho();
                set_processing(true);
                crate::ui::prompt::clear_agent_reasoning();
                crate::ui::prompt::reset_orch_tools();
                // Per-turn status notices (e.g. MCP connection errors/warnings)
                // are scoped to the current request; clear last turn's set.
                crate::ui::prompt::clear_turn_notices();
                crate::ui::prompt::begin_turn_context_tracking();

                // Per-turn event recording state
                let pending_args: Arc<
                    Mutex<std::collections::HashMap<String, BTreeMap<String, serde_json::Value>>>,
                > = Arc::new(Mutex::new(std::collections::HashMap::new()));
                let turn_events: Arc<Mutex<Vec<DisplayEvent>>> = Arc::new(Mutex::new(Vec::new()));
                let cancel_flag = Arc::new(AtomicBool::new(false));

                // Live reasoning block — accumulated as chunks stream in,
                // closed by `flush_live_reasoning` on the next non-reasoning
                // event (or end of stream). Reasoning is NOT routed through
                // `set_agent_reasoning` — that sub-line is reserved for the
                // `_aura_reasoning` blurbs attached to tool calls and to
                // `aura.progress` messages.
                let live_reasoning: Arc<Mutex<Option<LiveReasoning>>> = Arc::new(Mutex::new(None));

                // Per-task live worker reasoning blocks — concurrent same-wave
                // workers each stream into their own tree row.
                let live_worker_reasoning: LiveWorkerReasoningMap =
                    Arc::new(Mutex::new(std::collections::HashMap::new()));
                let worker_reasoning_seen = Arc::new(AtomicBool::new(false));
                let session_info_seen = Arc::new(AtomicBool::new(false));
                let run_notes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

                let (anim, stop_flag) = WaveAnimation::start(
                    "Thinking",
                    vec![],
                    input_buf.clone(),
                    Some(cancel_flag.clone()),
                );
                let mut anim = Some(anim);
                prepare_input_line(&input_buf, Some(&cancel_flag));

                let anim_cleared = Arc::new(AtomicBool::new(false));

                let cancel_for_stream = cancel_flag.clone();

                #[allow(clippy::type_complexity)]
                let post_tool_wave: Arc<
                    Mutex<Option<(WaveAnimation, Arc<AtomicBool>)>>,
                > = Arc::new(Mutex::new(None));

                // --- Orchestrator display state ---
                let orch_state: Arc<Mutex<OrchDisplayState>> =
                    Arc::new(Mutex::new(OrchDisplayState {
                        tasks: std::collections::HashMap::new(),
                    }));
                // Set after tool_call_completed; consumed before the next
                // non-tool event to insert a blank line separator.
                let needs_blank = Arc::new(AtomicBool::new(false));

                // Build tool defs only when client tools are enabled. When
                // disabled the CLI sends no `tools` field, the model has no
                // local tools to call, and the tool-execution branches in
                // this loop simply never fire.
                let tool_defs: Vec<_> = if config.enable_client_tools {
                    tools::client_tool_definitions()
                } else {
                    Vec::new()
                };
                let tool_defs_arg: Option<&[_]> = if config.enable_client_tools {
                    Some(&tool_defs)
                } else {
                    None
                };
                let mut tool_loop_error: Option<anyhow::Error> = None;
                let mut final_text = String::new();
                let mut did_compact = false;
                let mut auto_compact_count: u32 = 0;

                // --- Update grouping state (persists across tool_loop iterations) ---
                struct UpdateContext {
                    file_path: String,
                    snapshot: Option<String>,
                    shell_calls: Vec<ShellCallDetail>,
                    commands_used: Vec<String>,
                    start_time: std::time::Instant,
                }

                /// Finalize an active UpdateContext: compute diff, display,
                /// record DisplayEvent.
                fn finalize_update(
                    ctx: UpdateContext,
                    turn_events: &Arc<Mutex<Vec<DisplayEvent>>>,
                ) {
                    let new_content = std::fs::read_to_string(&ctx.file_path).unwrap_or_default();
                    let old_content = ctx.snapshot.as_deref().unwrap_or("");
                    let (diff_text, lines_added, lines_removed) =
                        tools::compute_diff(old_content, &new_content);
                    let duration = ctx.start_time.elapsed();

                    // Header: "Updated 1 file"
                    let header = tools::format_tool_group_header("Update", 1);
                    println!(
                        "{} {}",
                        "●"
                            .with(random_bullet_color())
                            .attribute(crossterm::style::Attribute::Bold),
                        header.themed(AuraStyle::Primary),
                    );

                    // File path
                    println!(
                        "{} {}",
                        "├─".themed(AuraStyle::Connector),
                        ctx.file_path.as_str().themed(AuraStyle::Muted),
                    );

                    if ctx.shell_calls.is_empty() {
                        println!(
                            "{} {}",
                            "└─".themed(AuraStyle::Connector),
                            "No changes made".themed(AuraStyle::Muted),
                        );
                    } else {
                        // Summary before diff
                        tools::print_update_summary(lines_added, lines_removed, "└─");
                        tools::print_update_diff(&diff_text, 10);
                    }
                    println!();

                    if let Ok(mut events) = turn_events.lock() {
                        events.push(DisplayEvent::FileUpdate {
                            file_path: ctx.file_path,
                            commands_used: ctx.commands_used,
                            shell_calls: ctx.shell_calls,
                            diff_text,
                            lines_added,
                            lines_removed,
                            duration,
                        });
                    }
                }

                let mut active_update: Option<UpdateContext> = None;
                // Shared flag so streaming callbacks can suppress Shell display
                // when the LLM is inside an Update group.
                let in_update_group = Arc::new(AtomicBool::new(false));

                // Approval poster: HTTP mode can POST decisions to the
                // server's /v1/approvals/{id} ingress; standalone mode
                // has no HTTP server to POST to.
                let approval_poster = match backend {
                    Backend::Http(http) => Some(crate::api::approval::ApprovalPoster::new(
                        Arc::new(config.clone()),
                        http.api_url().clone(),
                    )),
                    #[cfg(feature = "standalone-cli")]
                    Backend::Direct(_) => None,
                };

                // In-process approval registry: standalone mode resolves
                // conversational approvals directly via the shared registry.
                #[cfg(feature = "standalone-cli")]
                let pending_approvals: Option<aura::hitl::PendingApprovals> = match backend {
                    Backend::Http(_) => None,
                    Backend::Direct(d) => Some(d.pending_approvals()),
                };

                // Tool execution loop: send request → process stream → if tool calls,
                // execute locally and send results back → repeat until text response.
                let turn_status = crate::ui::terminal_status::working();
                'tool_loop: loop {
                    let chat_session_id = session_name_of_conversation(
                        &config,
                        &conv_store,
                        &fallback_session_uuid,
                        crate::api::session::SessionKind::Chat,
                    )?;
                    if backend
                        .as_http()
                        .is_some_and(|http| http.runtime_client().is_some())
                    {
                        crate::ui::session_watch::set_claimed_by_this_cli(true);
                    }
                    let result = rt.block_on(async {
                        let mut handler = ReplStreamHandler {
                            pending_args: pending_args.clone(),
                            turn_events: turn_events.clone(),
                            live_reasoning: live_reasoning.clone(),
                            live_worker_reasoning: live_worker_reasoning.clone(),
                            worker_reasoning_seen: worker_reasoning_seen.clone(),
                            session_info_seen: session_info_seen.clone(),
                            stop_flag: stop_flag.clone(),
                            anim_cleared: anim_cleared.clone(),
                            cancel: cancel_flag.clone(),
                            post_tool_wave: post_tool_wave.clone(),
                            input_buf: input_buf.clone(),
                            orch_state: orch_state.clone(),
                            needs_blank: needs_blank.clone(),
                            in_update_group: in_update_group.clone(),
                            approval_poster: approval_poster.clone(),
                            live_run_approvals: None,
                            #[cfg(feature = "standalone-cli")]
                            pending_approvals: pending_approvals.clone(),
                            turn_context_peak: 0,
                            run_notes: run_notes.clone(),
                            // The turn records what it reports on the
                            // status line as it comes.
                            readings: Arc::default(),
                        };
                        backend
                            .stream_chat(
                                conversation.messages(),
                                tool_defs_arg,
                                &chat_session_id,
                                turn_liveness,
                                cancel_for_stream.clone(),
                                &mut handler,
                            )
                            .await
                    });
                    crate::ui::session_watch::set_claimed_by_this_cli(false);
                    // Once a run has gone on the conversation's session, watch
                    // the session to see who claims it.
                    if let Some(http) = backend.as_http()
                        && let Some(client) = http.runtime_client()
                        && let Some(session) = http.session_of_last_run()
                    {
                        let read_through = http.read_through_of_last_run();
                        crate::ui::session_watch::watch(client, session, read_through, None);
                        if let Some(event) = read_through {
                            crate::ui::session_watch::note_conversation_read_through(event);
                        }
                    }

                    // Close any live reasoning blocks left open by the stream
                    // (e.g., reasoning was the last thing the model emitted
                    // before the stream ended without a usage/tool event).
                    flush_live_reasoning(&live_reasoning);
                    flush_all_worker_reasoning(&live_worker_reasoning);

                    // The window and MCP tally the status line now holds belong
                    // to the selected model; remember which one so /resume can
                    // tell whether they still apply.
                    if session_info_seen.load(Ordering::Relaxed)
                        && let Some(store) = &conv_store
                    {
                        store.save_turn_model(get_selected_model().as_deref());
                    }

                    // Check for cancellation. What the run answered before it
                    // stopped goes into the conversation, marked as cancelled.
                    if cancel_flag.load(Ordering::Relaxed) {
                        match &result {
                            Ok(
                                StreamResult::TextResponse(text)
                                | StreamResult::ToolCalls { text, .. },
                            ) => final_text.clone_from(text),
                            Err(e) => {
                                if let Some(failure) = crate::api::client::turn_failure(e) {
                                    final_text.clone_from(&failure.partial_answer);
                                }
                            }
                        }
                        break 'tool_loop;
                    }

                    match result {
                        Ok(StreamResult::TextResponse(text)) => {
                            // Check for auto-compaction trigger (context pressure).
                            // Occupancy is bounded by the window, so it is
                            // judged as a fill fraction; without a
                            // window-relative reading there is no pressure to
                            // act on.
                            let under_pressure = fresh_context_fill_ratio()
                                .is_some_and(|fill| fill >= AUTO_COMPACT_FILL);
                            if under_pressure
                                && text.contains(
                                    "My tools returned more data than I can work with at once",
                                )
                            {
                                auto_compact_count += 1;

                                if auto_compact_count <= 2 {
                                    // Auto-compact and retry
                                    let removed = conversation.compact();

                                    // Stop any running animations
                                    if let Ok(mut guard) = post_tool_wave.lock()
                                        && let Some((ptw_anim, _)) = guard.take()
                                    {
                                        ptw_anim.finish();
                                    }
                                    if !anim_cleared.load(Ordering::Relaxed) {
                                        if let Some(a) = anim.take() {
                                            a.finish();
                                        }
                                        anim_cleared.store(true, Ordering::Relaxed);
                                    }
                                    erase_input_frame();

                                    println!(
                                        "{} {}",
                                        "●"
                                            .with(random_bullet_color())
                                            .attribute(crossterm::style::Attribute::Bold),
                                        "Auto-compacting context"
                                            .attribute(crossterm::style::Attribute::Bold),
                                    );
                                    println!(
                                        "{} Context limit reached — removed {} messages ({} tokens in context)",
                                        "└─".themed(AuraStyle::Connector),
                                        removed,
                                        get_context_tokens(),
                                    );
                                    println!();

                                    if let Ok(mut events) = turn_events.lock() {
                                        events.push(DisplayEvent::Compacted {
                                            messages_removed: removed,
                                        });
                                    }
                                    did_compact = true;

                                    // Restart thinking animation and retry with compacted context
                                    let (new_anim, new_stop) = WaveAnimation::start(
                                        "Thinking",
                                        vec![],
                                        input_buf.clone(),
                                        Some(cancel_flag.clone()),
                                    );
                                    drop(new_stop);
                                    if let Ok(mut guard) = post_tool_wave.lock() {
                                        *guard = Some((new_anim, stop_flag.clone()));
                                    }
                                    prepare_input_line(&input_buf, Some(&cancel_flag));

                                    continue 'tool_loop;
                                } else {
                                    // 3rd attempt: history-free fallback
                                    // Compact client-side one more time
                                    let removed = conversation.compact();

                                    if let Ok(mut guard) = post_tool_wave.lock()
                                        && let Some((ptw_anim, _)) = guard.take()
                                    {
                                        ptw_anim.finish();
                                    }
                                    if !anim_cleared.load(Ordering::Relaxed) {
                                        if let Some(a) = anim.take() {
                                            a.finish();
                                        }
                                        anim_cleared.store(true, Ordering::Relaxed);
                                    }
                                    erase_input_frame();

                                    println!(
                                        "{} {}",
                                        "●"
                                            .with(random_bullet_color())
                                            .attribute(crossterm::style::Attribute::Bold),
                                        "Auto-compacting context (recovery mode)"
                                            .attribute(crossterm::style::Attribute::Bold),
                                    );
                                    println!(
                                        "{} Removed {} more messages. Sending minimal recovery request.",
                                        "└─".themed(AuraStyle::Connector),
                                        removed,
                                    );
                                    println!();

                                    if let Ok(mut events) = turn_events.lock() {
                                        events.push(DisplayEvent::Compacted {
                                            messages_removed: removed,
                                        });
                                    }
                                    did_compact = true;

                                    // Send a minimal history-free message so the LLM can recover
                                    conversation.add_assistant(&text);
                                    conversation.add_user(
                                        "The conversation context was too large so it has been \
                                         compacted automatically. Please continue where you left off."
                                    );

                                    // Restart animation and retry
                                    let (new_anim, new_stop) = WaveAnimation::start(
                                        "Thinking",
                                        vec![],
                                        input_buf.clone(),
                                        Some(cancel_flag.clone()),
                                    );
                                    drop(new_stop);
                                    if let Ok(mut guard) = post_tool_wave.lock() {
                                        *guard = Some((new_anim, stop_flag.clone()));
                                    }
                                    prepare_input_line(&input_buf, Some(&cancel_flag));

                                    continue 'tool_loop;
                                }
                            }

                            final_text = text;
                            break 'tool_loop;
                        }
                        Ok(StreamResult::ToolCalls {
                            text,
                            tool_calls,
                            server_results,
                        }) => {
                            // Stop any running animations before tool execution
                            if let Ok(mut guard) = post_tool_wave.lock()
                                && let Some((ptw_anim, _)) = guard.take()
                            {
                                ptw_anim.finish();
                            }
                            if !anim_cleared.load(Ordering::Relaxed) {
                                if let Some(a) = anim.take() {
                                    a.finish();
                                }
                                anim_cleared.store(true, Ordering::Relaxed);
                            }
                            erase_input_frame();

                            // Convert AccumulatedToolCalls to ToolCallInfo for history
                            let tool_call_infos: Vec<ToolCallInfo> = tool_calls
                                .iter()
                                .map(|tc| ToolCallInfo {
                                    id: tc.id.clone(),
                                    call_type: "function".to_string(),
                                    function: crate::api::types::FunctionCallInfo {
                                        name: tc.name.clone(),
                                        arguments: tc.arguments.clone(),
                                    },
                                })
                                .collect();

                            // Add assistant message with tool calls to history
                            let text_content = if text.is_empty() { None } else { Some(text) };
                            conversation
                                .add_assistant_with_tool_calls(text_content, tool_call_infos);

                            // Execute each tool call, collecting info for grouped display
                            let mut batch_tools: Vec<(
                                String,
                                String,
                                String,
                                std::time::Duration,
                            )> = Vec::new();
                            for tc in &tool_calls {
                                // Special handling for CompactContext — needs direct
                                // access to conversation and event_log
                                if tc.name == "CompactContext" {
                                    let removed = conversation.compact();
                                    let result_msg = format!(
                                        "Context compacted: removed {} messages. \
                                         Conversation history has been pruned to the most \
                                         recent half. The system prompt is preserved.",
                                        removed
                                    );

                                    println!(
                                        "{} {}",
                                        "●"
                                            .with(random_bullet_color())
                                            .attribute(crossterm::style::Attribute::Bold),
                                        "CompactContext()".themed(AuraStyle::Primary),
                                    );
                                    println!(
                                        "{} {}",
                                        "└─".themed(AuraStyle::Connector),
                                        result_msg.as_str().themed(AuraStyle::Muted),
                                    );

                                    if let Ok(mut events) = turn_events.lock() {
                                        events.push(DisplayEvent::Compacted {
                                            messages_removed: removed,
                                        });
                                    }
                                    did_compact = true;

                                    conversation.add_tool_result(&tc.id, &tc.name, &result_msg);
                                    continue;
                                }

                                // --- Update tool grouping ---
                                if tc.name == "Update" {
                                    // Finalize any previous active Update
                                    if let Some(prev) = active_update.take() {
                                        finalize_update(prev, &turn_events);
                                    }

                                    let args: serde_json::Value =
                                        serde_json::from_str(&tc.arguments).unwrap_or_default();
                                    let file_path =
                                        args["file_path"].as_str().unwrap_or("?").to_string();

                                    // Show what we're about to do before asking permission
                                    let display =
                                        tools::format_tool_call_display(&tc.name, &tc.arguments);
                                    println!(
                                        "{} {}",
                                        "●"
                                            .with(random_bullet_color())
                                            .attribute(crossterm::style::Attribute::Bold),
                                        display.themed(AuraStyle::Primary),
                                    );

                                    // Check permissions for Update
                                    let perm = permissions.check(&tc.name, &tc.arguments);
                                    match perm {
                                        crate::permissions::PermissionResult::Denied(reason) => {
                                            in_update_group.store(false, Ordering::Relaxed);
                                            eprintln!(
                                                "  {}",
                                                reason.as_str().themed(AuraStyle::Warning)
                                            );
                                            let rules = permissions.describe_rules();
                                            let denied_msg = tools::permission_denied_message(
                                                &tc.name,
                                                &reason,
                                                rules.as_deref(),
                                            );
                                            conversation.add_tool_result(
                                                &tc.id,
                                                &tc.name,
                                                &denied_msg,
                                            );
                                            continue;
                                        }
                                        crate::permissions::PermissionResult::Prompt => {
                                            if !permissions
                                                .prompt_tool_permission(&tc.name, &tc.arguments)
                                            {
                                                in_update_group.store(false, Ordering::Relaxed);
                                                let reason = "denied by user".to_string();
                                                let rules = permissions.describe_rules();
                                                let denied_msg = tools::permission_denied_message(
                                                    &tc.name,
                                                    &reason,
                                                    rules.as_deref(),
                                                );
                                                conversation.add_tool_result(
                                                    &tc.id,
                                                    &tc.name,
                                                    &denied_msg,
                                                );
                                                continue;
                                            }
                                        }
                                        crate::permissions::PermissionResult::Allowed => {}
                                    }

                                    // Snapshot the file
                                    let snapshot = std::fs::read_to_string(&file_path).ok();

                                    active_update = Some(UpdateContext {
                                        file_path,
                                        snapshot,
                                        shell_calls: Vec::new(),
                                        commands_used: Vec::new(),
                                        start_time: std::time::Instant::now(),
                                    });

                                    let result_msg = format!(
                                        "Update context started for {}. Use Shell calls to make changes.",
                                        active_update.as_ref().unwrap().file_path
                                    );
                                    conversation.add_tool_result(&tc.id, &tc.name, &result_msg);
                                    continue;
                                }

                                // --- Shell within an active Update group ---
                                if tc.name == "Shell" && active_update.is_some() {
                                    // Run the full permission check — Update
                                    // approval does not implicitly trust
                                    // arbitrary Shell commands. The user must
                                    // allow each command (or pattern)
                                    // explicitly.
                                    let shell_perm = permissions.check("Shell", &tc.arguments);
                                    match shell_perm {
                                        crate::permissions::PermissionResult::Denied(reason) => {
                                            eprintln!(
                                                "  {}",
                                                reason.as_str().themed(AuraStyle::Warning)
                                            );
                                            let rules = permissions.describe_rules();
                                            let denied_msg = tools::permission_denied_message(
                                                "Shell",
                                                &reason,
                                                rules.as_deref(),
                                            );
                                            conversation.add_tool_result(
                                                &tc.id,
                                                &tc.name,
                                                &denied_msg,
                                            );
                                            continue;
                                        }
                                        crate::permissions::PermissionResult::Prompt => {
                                            // Show the Shell call so the user
                                            // has context for what they're
                                            // approving — display is normally
                                            // suppressed inside Update groups.
                                            let display = tools::format_tool_call_display(
                                                &tc.name,
                                                &tc.arguments,
                                            );
                                            println!(
                                                "{} {}",
                                                "●"
                                                    .with(random_bullet_color())
                                                    .attribute(crossterm::style::Attribute::Bold),
                                                display.themed(AuraStyle::Primary),
                                            );
                                            if !permissions
                                                .prompt_tool_permission(&tc.name, &tc.arguments)
                                            {
                                                let reason = "denied by user".to_string();
                                                let rules = permissions.describe_rules();
                                                let denied_msg = tools::permission_denied_message(
                                                    "Shell",
                                                    &reason,
                                                    rules.as_deref(),
                                                );
                                                conversation.add_tool_result(
                                                    &tc.id,
                                                    &tc.name,
                                                    &denied_msg,
                                                );
                                                continue;
                                            }
                                        }
                                        crate::permissions::PermissionResult::Allowed => {}
                                    }

                                    let start = std::time::Instant::now();
                                    let tool_result = tools::execute_tool("Shell", &tc.arguments)
                                        .unwrap_or_else(|e| format!("Error: {e}"));
                                    let duration = start.elapsed();

                                    // Record in the update context
                                    let cmd_name = tools::extract_command_name(&tc.arguments);
                                    let args_val: serde_json::Value =
                                        serde_json::from_str(&tc.arguments).unwrap_or_default();
                                    let full_cmd =
                                        args_val["command"].as_str().unwrap_or("").to_string();

                                    if let Some(ref mut ctx) = active_update {
                                        if !cmd_name.is_empty()
                                            && !ctx.commands_used.contains(&cmd_name)
                                        {
                                            ctx.commands_used.push(cmd_name.clone());
                                        }
                                        ctx.shell_calls.push(ShellCallDetail {
                                            command_name: cmd_name,
                                            full_command: full_cmd,
                                            result: tool_result.clone(),
                                            duration,
                                        });
                                    }

                                    // Add result to conversation (LLM needs feedback)
                                    conversation.add_tool_result(&tc.id, &tc.name, &tool_result);
                                    // Suppress display — grouped under Update
                                    continue;
                                }

                                // --- Non-Update, non-grouped tools ---

                                // If there's an active Update and we hit a non-Shell tool,
                                // finalize the Update first.
                                if let Some(prev) = active_update.take() {
                                    finalize_update(prev, &turn_events);
                                    in_update_group.store(false, Ordering::Relaxed);
                                }

                                // For non-local tools (server-side), use the cached result
                                // from aura.tool_complete events instead of executing locally.
                                // Display was already shown from on_tool_complete callback.
                                if !tools::is_local_tool(&tc.name) {
                                    let result = match server_results.get(&tc.id).cloned() {
                                        Some(r) => r,
                                        None => {
                                            eprintln!(
                                                "{} {}",
                                                "└─".themed(AuraStyle::Warning),
                                                format!(
                                                    "no result for server tool '{}' — server did not stream output (set AURA_CUSTOM_EVENTS=true)",
                                                    tc.name
                                                )
                                                .themed(AuraStyle::Warning),
                                            );
                                            tools::missing_server_result_message(&tc.name)
                                        }
                                    };
                                    conversation.add_tool_result(&tc.id, &tc.name, &result);
                                    continue;
                                }

                                // Show the tool call if permission will be prompted,
                                // so the user has context for what they're approving.
                                let perm = permissions.check(&tc.name, &tc.arguments);
                                if matches!(perm, crate::permissions::PermissionResult::Prompt) {
                                    let display =
                                        tools::format_tool_call_display(&tc.name, &tc.arguments);
                                    println!(
                                        "{} {}",
                                        "●"
                                            .with(random_bullet_color())
                                            .attribute(crossterm::style::Attribute::Bold),
                                        display.themed(AuraStyle::Primary),
                                    );
                                }

                                // Execute the tool (with permission check)
                                let start = std::time::Instant::now();
                                let tool_result = match perm {
                                    crate::permissions::PermissionResult::Allowed => {
                                        tools::execute_tool(&tc.name, &tc.arguments)
                                            .unwrap_or_else(|e| format!("Error: {e}"))
                                    }
                                    crate::permissions::PermissionResult::Denied(reason) => {
                                        eprintln!(
                                            "  {}",
                                            reason.as_str().themed(AuraStyle::Warning)
                                        );
                                        let rules = permissions.describe_rules();
                                        tools::permission_denied_message(
                                            &tc.name,
                                            &reason,
                                            rules.as_deref(),
                                        )
                                    }
                                    crate::permissions::PermissionResult::Prompt => {
                                        if permissions
                                            .prompt_tool_permission(&tc.name, &tc.arguments)
                                        {
                                            tools::execute_tool(&tc.name, &tc.arguments)
                                                .unwrap_or_else(|e| format!("Error: {e}"))
                                        } else {
                                            let reason = "denied by user".to_string();
                                            let rules = permissions.describe_rules();
                                            tools::permission_denied_message(
                                                &tc.name,
                                                &reason,
                                                rules.as_deref(),
                                            )
                                        }
                                    }
                                };
                                let duration = start.elapsed();

                                // Record DisplayEvent for expand/replay
                                let parsed_args: BTreeMap<String, serde_json::Value> =
                                    serde_json::from_str(&tc.arguments).unwrap_or_default();
                                if let Ok(mut events) = turn_events.lock() {
                                    events.push(DisplayEvent::ToolCall {
                                        tool_name: tc.name.clone(),
                                        arguments: parsed_args,
                                        duration,
                                        result: Some(tool_result.clone()),
                                    });
                                }

                                // Collect for grouped summary display
                                let display_name =
                                    tools::extract_tool_display_name(&tc.name, &tc.arguments);
                                batch_tools.push((
                                    tc.name.clone(),
                                    display_name,
                                    tc.arguments.clone(),
                                    duration,
                                ));

                                // Add tool result to conversation history
                                conversation.add_tool_result(&tc.id, &tc.name, &tool_result);
                            }

                            // Print summaries for batch of local tools
                            if !batch_tools.is_empty() {
                                #[allow(clippy::type_complexity)]
                                let mut groups: Vec<(
                                    String,
                                    Vec<String>,
                                    Option<String>,
                                    Option<std::time::Duration>,
                                )> = Vec::new();
                                for (name, display, args, dur) in &batch_tools {
                                    if let Some(group) =
                                        groups.iter_mut().find(|(n, _, _, _)| n == name)
                                    {
                                        group.1.push(display.clone());
                                    } else {
                                        groups.push((
                                            name.clone(),
                                            vec![display.clone()],
                                            Some(args.clone()),
                                            Some(*dur),
                                        ));
                                    }
                                }
                                for (name, displays, first_args, first_duration) in &groups {
                                    if displays.len() == 1 {
                                        let args_str = first_args.as_deref().unwrap_or("{}");
                                        let args_map: std::collections::BTreeMap<
                                            String,
                                            serde_json::Value,
                                        > = serde_json::from_str(args_str).unwrap_or_default();
                                        crate::ui::prompt::print_tool_call_summary(
                                            name,
                                            &args_map,
                                            *first_duration,
                                        );
                                    } else {
                                        // Multiple calls: grouped summary
                                        let header =
                                            tools::format_tool_group_header(name, displays.len());
                                        tools::print_tool_group(&header, displays, false);
                                    }
                                    println!();
                                }
                            }

                            // Restart thinking animation for next iteration
                            let (new_anim, new_stop) = WaveAnimation::start(
                                "Thinking",
                                vec![],
                                input_buf.clone(),
                                Some(cancel_flag.clone()),
                            );
                            // The new animation has its own internal stop flag.
                            // Callbacks will stop it via ptw_anim.finish(), not stop_flag.
                            drop(new_stop);
                            // Store the new animation so it gets cleaned up properly
                            if let Ok(mut guard) = post_tool_wave.lock() {
                                *guard = Some((new_anim, stop_flag.clone()));
                            }
                            prepare_input_line(&input_buf, Some(&cancel_flag));

                            // Continue the tool loop
                            continue 'tool_loop;
                        }
                        Err(e) => {
                            tool_loop_error = Some(e);
                            break 'tool_loop;
                        }
                    }
                }
                drop(turn_status);

                // Hide cursor for final rendering; drain any remaining keystrokes
                let _ = execute!(io::stdout(), cursor::Hide);
                if let Ok(mut buf) = input_buf.lock() {
                    drain_stdin(&mut buf);
                }

                // Clear thinking animation if still running
                if !anim_cleared.load(Ordering::Relaxed) {
                    if let Some(a) = anim.take() {
                        a.finish();
                    }
                } else {
                    drop(anim);
                }

                // Stop post-tool thinking animation if still running
                if let Ok(mut guard) = post_tool_wave.lock()
                    && let Some((ptw_anim, _)) = guard.take()
                {
                    ptw_anim.finish();
                }

                // Erase any remaining input frame before printing
                erase_input_frame();
                print_run_notes(&run_notes);

                // Finalize any active Update group when the tool loop ends
                if let Some(ctx) = active_update.take() {
                    finalize_update(ctx, &turn_events);
                    in_update_group.store(false, Ordering::Relaxed);
                }

                // Drain per-turn tool/usage events into the global event log
                if let Ok(mut events) = turn_events.lock() {
                    let drained: Vec<_> = events.drain(..).collect();
                    extend_display_events(drained);
                }

                // If compaction happened this turn, trim event_log to match.
                // We must adjust event_log_turn_start since drain shifts indices.
                let event_log_turn_start = if did_compact {
                    with_event_log_mut(|log| {
                        let half = log.len() / 2;
                        log.drain(..half);
                        // The turn's events were appended at the old tail which is now
                        // shifted back by `half`. Clamp so we don't go negative or OOB.
                        event_log_turn_start.saturating_sub(half).min(log.len())
                    })
                } else {
                    event_log_turn_start
                };

                let was_cancelled = cancel_flag.load(Ordering::Relaxed);
                // The prompt whose start the server refused because a run
                // is going on the session.
                let mut prompt_refused_as_busy: Option<String> = None;
                let mut prompt_refused_for_agent: Option<PromptRefusedForAgent> = None;
                crate::ui::state::IS_TURN_DETACHED.store(false, Ordering::Relaxed);
                let detached_run = backend
                    .as_http()
                    .and_then(crate::backend::http::HttpBackend::take_detached_run);

                // Turn outcome telemetry, paired 1:1 with the started event.
                // Success = the turn produced a response without erroring or
                // being cancelled. No latency, model, or content is recorded.
                telemetry.capture(aura_telemetry::events::ChatRequestCompleted {
                    success: !was_cancelled && tool_loop_error.is_none(),
                });

                if let Some(run) = detached_run {
                    // The run keeps going without this CLI. Its turn is taken
                    // out of the conversation and the view. The whole turn,
                    // prompt and answer, comes back once the run ends and the
                    // prompt shows it.
                    println!(
                        "{} {}",
                        "●"
                            .with(random_bullet_color())
                            .attribute(crossterm::style::Attribute::Bold),
                        "Detached: the run goes on".attribute(crossterm::style::Attribute::Bold),
                    );
                    let next = if crate::ui::state::is_quit_pending() {
                        match (
                            &conv_store,
                            backend
                                .as_http()
                                .and_then(crate::backend::http::HttpBackend::session_of_last_run),
                        ) {
                            (Some(_), _) => {
                                "resume this conversation to read its answer".to_owned()
                            }
                            (None, Some(session)) => {
                                format!("/attach {session} to read its answer")
                            }
                            (None, None) => "attach to its session to read its answer".to_owned(),
                        }
                    } else {
                        crate::ui::session_watch::show_once_ended(run);
                        "its answer is shown here once it ends".to_owned()
                    };
                    crate::ui::session_watch::note_detached_run_of_this_cli(run.run_id);
                    println!(
                        "{} {}",
                        "└─".themed(AuraStyle::Connector),
                        next.themed(AuraStyle::Muted),
                    );
                    println!();
                    with_event_log_mut(|log| log.truncate(event_log_turn_start));
                    conversation.pop_last_user();
                } else if was_cancelled {
                    // The partial answer is drawn as an answer is, above the
                    // cancellation, since the conversation keeps it.
                    if !final_text.is_empty() {
                        push_display_event(render_answer(&final_text));
                    }
                    // Display cancellation message in the Thinking style
                    println!(
                        "{} {}",
                        "●"
                            .with(random_bullet_color())
                            .attribute(crossterm::style::Attribute::Bold),
                        "Interrupted (user requested)".attribute(crossterm::style::Attribute::Bold),
                    );
                    println!(
                        "{} {}",
                        "└─".themed(AuraStyle::Connector),
                        "what should AURA do next?".themed(AuraStyle::Muted),
                    );
                    println!();
                    push_display_event(DisplayEvent::Cancelled);
                    conversation
                        .add_assistant(&crate::api::run_reply::cancelled_answer(&final_text));
                } else if let Some(mismatch) = tool_loop_error
                    .as_ref()
                    .and_then(crate::api::client::agent_mismatch)
                {
                    // The turn is taken back. Its prompt waits for the user
                    // to choose an agent, below.
                    with_event_log_mut(|log| log.truncate(event_log_turn_start));
                    conversation.pop_last_user();
                    prompt_refused_for_agent = Some(PromptRefusedForAgent {
                        prompt: prompt_as_typed(&input, turn_liveness),
                        mismatch,
                    });
                } else if tool_loop_error
                    .as_ref()
                    .is_some_and(crate::api::client::is_refused_as_session_busy)
                {
                    // The turn is taken back. Its prompt waits for the run
                    // going on the session, below.
                    with_event_log_mut(|log| log.truncate(event_log_turn_start));
                    conversation.pop_last_user();
                    // The prompt is echoed again once it is sent, after the
                    // runs it waits for.
                    erase_rows_above(rows_of_prompt_echo);
                    prompt_refused_as_busy = Some(prompt_as_typed(&input, turn_liveness));
                } else if let Some(failure) = tool_loop_error
                    .as_ref()
                    .and_then(crate::api::client::turn_failure)
                {
                    // The run failed or was cancelled after the server
                    // accepted it, or the turn's read stopped before the
                    // run's ending. What the
                    // turn read of the answer is drawn as an answer is, above
                    // the error, and the conversation keeps both.
                    let partial_answer = failure.partial_answer.trim();
                    if !partial_answer.is_empty() {
                        push_display_event(render_answer(partial_answer));
                    }
                    let error = failure.cause.error_message();
                    crate::ui::event_replay::print_error(&error);
                    push_display_event(DisplayEvent::Error(error.into_owned()));
                    conversation.add_assistant(&failure.answer_for_history());
                } else if let Some(e) = tool_loop_error {
                    println!(
                        "{} {}",
                        "●"
                            .with(random_bullet_color())
                            .attribute(crossterm::style::Attribute::Bold),
                        "Error".themed(AuraStyle::Error),
                    );
                    if crate::api::client::is_model_error(&e) {
                        let hint = match get_selected_model() {
                            Some(m) => format!(
                                "The model \"{}\" is not available. Use /model to select a valid model.",
                                m,
                            ),
                            None => {
                                "No model is configured. Use /model to select a model.".to_string()
                            }
                        };
                        eprintln!(
                            "{} {}",
                            "└─".themed(AuraStyle::Connector),
                            hint.as_str().themed(AuraStyle::Warning),
                        );
                        push_display_event(DisplayEvent::Error(hint.clone()));
                        conversation.add_assistant(&format!("[Error: {}]", hint));
                    } else {
                        eprintln!(
                            "{} {}",
                            "└─".themed(AuraStyle::Connector),
                            format!("{:#}", e).themed(AuraStyle::Warning),
                        );
                        push_display_event(DisplayEvent::Error(format!("{:#}", e)));
                        conversation.add_assistant(&format!("[Error: {}]", e));
                    }
                } else {
                    if !final_text.is_empty() {
                        // Only run the LLM title-gen path for multi-line responses
                        // when the user has opted in. For single-line responses the
                        // bullet line carries the response itself and the body is
                        // empty — no separate title is generated.
                        let is_multi_line = final_text.trim().contains('\n');

                        let (summary, usage, displayed_text) = if is_multi_line
                            && config.enable_final_response_summary
                        {
                            let (summarize_anim, _) = WaveAnimation::start(
                                "Thinking",
                                vec![],
                                input_buf.clone(),
                                Some(cancel_flag.clone()),
                            );
                            prepare_input_line(&input_buf, Some(&cancel_flag));

                            let summary_session_id = session_name_of_conversation(
                                &config,
                                &conv_store,
                                &fallback_session_uuid,
                                crate::api::session::SessionKind::Summary,
                            );
                            let summarize_result = summary_session_id
                                .map_err(anyhow::Error::from)
                                .and_then(|id| rt.block_on(backend.summarize(&final_text, &id)));

                            summarize_anim.finish();
                            erase_input_frame();

                            let (s, u) = if cancel_flag.load(Ordering::Relaxed) {
                                ("Response".to_string(), None)
                            } else {
                                summarize_result.unwrap_or_else(|error| {
                                    eprintln!("warning: could not summarize response: {error}");
                                    ("Response".to_string(), None)
                                })
                            };
                            (s, u, final_text.clone())
                        } else {
                            let (first, rest) =
                                crate::api::session::split_first_line_summary(&final_text);
                            (first, None, rest)
                        };

                        if let Some((prompt_tokens, completion_tokens)) = usage {
                            set_status_bar_tokens(prompt_tokens, completion_tokens);
                            push_display_event(DisplayEvent::Usage {
                                prompt_tokens,
                                completion_tokens,
                                cache_read_input_tokens: None,
                                cache_creation_input_tokens: None,
                            });
                        }

                        push_display_event(DisplayEvent::AssistantResponse {
                            summary: summary.clone(),
                            text: displayed_text.clone(),
                        });

                        if !summary.is_empty() {
                            render_summary(&summary);
                        }
                        if !displayed_text.is_empty() {
                            println!();
                            render_markdown(&displayed_text);
                        }
                        println!();
                    }

                    conversation.add_assistant(&final_text);

                    // Nudge on the next turn once the context is filling up.
                    if let Some(usage) = fresh_context_window_usage()
                        && should_nudge_at_fill(usage.fill(), &mut compact_nudge_armed)
                    {
                        compact_hint = Some(usage);
                    }
                }

                // Auto-save conversation after each turn
                if let Some(ref store) = conv_store {
                    let expanded = is_expanded_output();
                    with_event_log(|log| {
                        store.save_all(conversation.messages(), log, expanded);
                        // Append new usage events from this turn to the usage JSONL
                        for event in &log[event_log_turn_start..] {
                            if let DisplayEvent::Usage {
                                prompt_tokens,
                                completion_tokens,
                                cache_read_input_tokens,
                                cache_creation_input_tokens,
                            } = event
                            {
                                let cache_usage =
                                    match (cache_read_input_tokens, cache_creation_input_tokens) {
                                        (None, None) => None,
                                        (read, creation) => {
                                            Some((read.unwrap_or(0), creation.unwrap_or(0)))
                                        }
                                    };
                                store.append_usage(
                                    *prompt_tokens,
                                    *completion_tokens,
                                    cache_usage,
                                    get_selected_model().as_deref(),
                                );
                            }
                        }
                    });
                }

                // The session's agent is not the one the prompt was sent
                // with. The user picks one, and the prompt is sent again
                // with it.
                if let Some(refused) = prompt_refused_for_agent
                    && let Some(http) = backend.as_http()
                {
                    set_processing(false);
                    let tried_agent = get_selected_model();
                    let choice = commands::ask_agent_after_mismatch(
                        &refused.mismatch,
                        tried_agent.as_deref(),
                    );
                    println!();
                    match choice {
                        // The session's agent becomes the selected model.
                        Some(commands::AgentAfterMismatch::SessionAgent) => {
                            let session_agent = refused.mismatch.session_agent;
                            if let Some(store) = &conv_store {
                                store.save_model(&session_agent);
                            }
                            set_selected_model(Some(session_agent));
                            http.check_agent_on_every_start();
                        }
                        // The next start goes unchecked, which switches the
                        // session to the agent the prompt was sent with.
                        Some(commands::AgentAfterMismatch::TriedAgent) => {
                            http.skip_agent_check_on_next_start();
                        }
                        None => {}
                    }
                    initial_input = refused.prompt;
                    auto_submit = choice.is_some();
                    is_refused_prompt_still_shown = auto_submit;
                    redraw_input_frame();
                    continue;
                }

                // A run went on the session that the watch had not noted
                // before the prompt was sent, for example while its stream
                // was reconnecting. The prompt waits for that run and every
                // run before it that the conversation has not read, as a
                // prompt waits for the runs the watch noted.
                if let Some(prompt) = prompt_refused_as_busy
                    && let Some(http) = backend.as_http()
                    && let Some(session) = session_of_conversation(&conv_store)
                {
                    set_processing(false);
                    let read_after = crate::ui::session_watch::conversation_read_through(&session);
                    let mut followed = follow_runs_of_other_clients(
                        rt,
                        http,
                        &input_buf,
                        &session,
                        FollowStart::AfterConversation(read_after),
                        ReasonToFollow::QueuedPrompt(prompt.clone()),
                    );
                    add_turns_of_other_clients(&mut followed, &mut conversation, &conv_store);
                    let InputAfterFollowing::Lines(lines) =
                        input_after_following(WaitingInput::QueuedPrompt(prompt), &followed.end)
                    else {
                        exit_reason = aura_telemetry::events::ExitReason::Quit;
                        break;
                    };
                    WaitingLine {
                        text: initial_input,
                        is_submitted: auto_submit,
                    } = waiting_lines.next_line_after_adding(lines);
                    continue;
                }

                // Drain any chars typed during rendering, then check for queued input
                if let Ok(mut buf) = input_buf.lock() {
                    drain_stdin(&mut buf);
                }
                let queued = take_queued_input();

                if !queued.is_empty() {
                    if was_cancelled || compact_hint.is_some() {
                        // Pre-fill readline so user can confirm/edit
                        // (also don't auto-submit when compact hint is pending,
                        // so the user can see the LLM's response first)
                        initial_input = queued;
                        auto_submit = false;
                    } else {
                        // Auto-submit the queued input
                        initial_input = queued;
                        auto_submit = true;
                    }
                    // Discard any leftover un-submitted chars
                    if let Ok(mut buf) = input_buf.lock() {
                        buf.clear();
                    }
                } else {
                    // No queued input — capture leftover chars for readline
                    initial_input = input_buf.lock().map(|b| b.clone()).unwrap_or_default();
                }

                // Done processing — restore status bar to token counts / default
                set_processing(false);

                // Run any command deferred from mid-stream input through the
                // same registry dispatch the prompt uses.
                // The commands typed after the first, and then the input that
                // waited, go on the input line once the first is handled.
                let mut pending_commands = take_pending_commands().into_iter();
                if let Some(pending) = pending_commands.next() {
                    let mut lines: Vec<WaitingLine> =
                        pending_commands.map(WaitingLine::command).collect();
                    if !initial_input.is_empty() {
                        lines.push(WaitingLine {
                            text: std::mem::take(&mut initial_input),
                            is_submitted: std::mem::take(&mut auto_submit),
                        });
                    }
                    waiting_lines.add(lines);
                    let mut ctx = CommandContext {
                        conversation: &mut conversation,
                        conv_store: &mut conv_store,
                        input_reader: &mut input_reader,
                        telemetry,
                        rt,
                        backend,
                    };
                    match (pending.command.handler)(&mut ctx, &pending.args) {
                        CommandOutcome::Exit => {
                            exit_reason = aura_telemetry::events::ExitReason::Quit;
                            break;
                        }
                        CommandOutcome::Reinject(new_input) => {
                            waiting_lines = WaitingLines::default();
                            initial_input = new_input;
                            continue;
                        }
                        CommandOutcome::Handled(_) => {
                            WaitingLine {
                                text: initial_input,
                                is_submitted: auto_submit,
                            } = waiting_lines.next_line();
                            continue;
                        }
                        CommandOutcome::Attach(session, mode) => match attach_to_session(
                            rt,
                            backend,
                            &input_buf,
                            session,
                            mode,
                            &config,
                            &mut conversation,
                            &mut conv_store,
                        ) {
                            InputAfterFollowing::Quit => {
                                exit_reason = aura_telemetry::events::ExitReason::Quit;
                                break;
                            }
                            InputAfterFollowing::Lines(lines) => {
                                WaitingLine {
                                    text: initial_input,
                                    is_submitted: auto_submit,
                                } = waiting_lines.next_line_after_adding(lines);
                                continue;
                            }
                        },
                        CommandOutcome::ResumeFromServer(session) => match resume_from_server(
                            rt,
                            backend,
                            &input_buf,
                            session,
                            &config,
                            &mut conversation,
                            &mut conv_store,
                            &mut input_reader,
                        ) {
                            InputAfterFollowing::Quit => {
                                exit_reason = aura_telemetry::events::ExitReason::Quit;
                                break;
                            }
                            InputAfterFollowing::Lines(lines) => {
                                WaitingLine {
                                    text: initial_input,
                                    is_submitted: auto_submit,
                                } = waiting_lines.next_line_after_adding(lines);
                                continue;
                            }
                        },
                        // A detached send is queued like a message, not
                        // deferred. If one lands here, put it back on the
                        // input line to send.
                        CommandOutcome::SendDetached(prompt) => {
                            waiting_lines = WaitingLines::default();
                            initial_input = format!("/send-detached {prompt}");
                            continue;
                        }
                    }
                }

                // Frame is the last thing in the output
                redraw_input_frame();
            }
            Err(ReadlineError::Eof) => {
                // Ctrl-D — exit immediately
                let _ = execute!(io::stdout(), cursor::MoveUp(1));
                exit_reason = aura_telemetry::events::ExitReason::Eof;
                break;
            }
            Err(ReadlineError::Interrupted) => {
                // Ctrl-C — require double-press within 5 s to quit
                if handle_ctrlc() {
                    let _ = execute!(io::stdout(), cursor::MoveUp(1));
                    exit_reason = aura_telemetry::events::ExitReason::Interrupt;
                    break;
                }
                // First press: erase old frame and redraw with hint visible.
                // After Interrupted, rustyline left cursor one row below the
                // text end (same as Enter). Navigate to the frame's last input
                // row so erase_input_frame's contract is satisfied.
                move_to_frame_end_after_readline();
                erase_input_frame();
                redraw_input_frame();
                continue;
            }
            Err(err) => {
                let _ = execute!(io::stdout(), cursor::Hide);
                let _ = execute!(io::stdout(), cursor::MoveUp(1));
                erase_input_frame();
                eprintln!("Input error: {}", err);
                exit_reason = aura_telemetry::events::ExitReason::Error;
                break;
            }
        }
    }

    telemetry_lifecycle.finish(exit_reason);

    // Save conversation on exit, or delete if conversation was never started.
    // A conversation kept on the server was started once a run went on its
    // session, which the CLI then watches, even when the run left it as a
    // detached run.
    let is_conversation_started = conv_store.as_ref().is_some_and(|store| {
        store.save_or_delete(&conversation)
            || store
                .server_session()
                .is_some_and(|session| crate::ui::session_watch::watched_session() == Some(session))
    });
    if let Some(ref store) = conv_store {
        // Save any partially-typed input so it can be restored on resume
        let pending = LAST_READLINE_INPUT
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        store.save_pending_input(&pending);
    }

    if let Some(ref path) = history_path {
        if let Some(parent) = std::path::Path::new(path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = input_reader.save_history(path);
    }

    erase_input_frame();
    cleanup_terminal();

    // Print resume hint if the conversation had content
    if let Some(ref store) = conv_store
        && is_conversation_started
    {
        let short_id = crate::repl::conversations::short_conversation_id(&store.uuid);
        println!(
            "Resume this conversation with: {} {}",
            "aura --resume".themed(AuraStyle::Identifier),
            short_id.themed(AuraStyle::Identifier),
        );
    }

    println!();
    Ok(())
}

/// Coordinates REPL telemetry ordering while leaving input handling and
/// exit-reason selection in `run_repl`.
struct ReplTelemetryLifecycle<'a> {
    telemetry: &'a aura_telemetry::TelemetryHandle,
    started_event: aura_telemetry::events::CliSessionStarted,
    consent_pending: bool,
}

impl<'a> ReplTelemetryLifecycle<'a> {
    fn new(
        telemetry: &'a aura_telemetry::TelemetryHandle,
        started_event: aura_telemetry::events::CliSessionStarted,
        consent_pending: bool,
    ) -> Self {
        if matches!(telemetry.state(), aura_telemetry::TelemetryState::Enabled) {
            telemetry.capture(started_event.clone());
        }
        Self {
            telemetry,
            started_event,
            consent_pending,
        }
    }

    /// Process the first submitted chat message, returning whether the newly
    /// enabled preference should be persisted by the caller.
    fn on_first_message(&mut self) -> bool {
        if !self.consent_pending {
            return false;
        }
        self.consent_pending = false;

        match consent_on_first_message(&self.telemetry.state()) {
            FirstMessageConsent::EnableAndCapture => {
                self.telemetry.enable();
                self.telemetry.capture(self.started_event.clone());
                true
            }
            FirstMessageConsent::CaptureOnly => {
                self.telemetry.capture(self.started_event.clone());
                false
            }
            FirstMessageConsent::Skip => false,
        }
    }

    /// Attempt the concluding event only while consent remains Enabled.
    /// Runtime opt-out therefore suppresses it even if start was captured.
    fn finish(&self, exit_reason: aura_telemetry::events::ExitReason) {
        if matches!(
            self.telemetry.state(),
            aura_telemetry::TelemetryState::Enabled
        ) {
            self.telemetry
                .capture(aura_telemetry::events::CliSessionEnded { exit_reason });
        }
    }
}

/// Prints the notes a run left, as dim lines, and clears them.
/// The note under the echo of a prompt sent detached.
const DETACHED_TURN_NOTE: &str =
    "sent detached: Esc or quitting leaves the run going; /stop cancels it";

/// How many terminal rows `print_note` takes for the given note.
fn rows_of_note(note: &str) -> u16 {
    use unicode_width::UnicodeWidthStr;
    let (width, _) = crate::ui::state::term_size();
    let rows = format!("· {note}")
        .width()
        .div_ceil(usize::from(width.max(1)))
        .max(1);
    u16::try_from(rows).unwrap_or(u16::MAX)
}

/// Erases the given number of rows above the cursor, and what is below them.
fn erase_rows_above(rows: u16) {
    if rows == 0 {
        return;
    }
    let _ = execute!(
        io::stdout(),
        cursor::MoveUp(rows),
        cursor::MoveToColumn(0),
        crossterm::terminal::Clear(crossterm::terminal::ClearType::FromCursorDown)
    );
}

fn print_run_notes(run_notes: &Mutex<Vec<String>>) {
    print_notes(&take_run_notes(run_notes));
}

fn take_run_notes(run_notes: &Mutex<Vec<String>>) -> Vec<String> {
    run_notes
        .lock()
        .map(|mut notes| std::mem::take(&mut *notes))
        .unwrap_or_default()
}

fn print_notes(notes: &[String]) {
    if notes.is_empty() {
        return;
    }
    for note in notes {
        session_notes::print_note(note);
    }
    println!();
}

/// The notes on a watched session read between its runs, such as lifecycle
/// events and gaps.
#[derive(Default)]
struct WatchIdleHandler {
    notes: Vec<String>,
}

impl WatchIdleHandler {
    /// Prints the given note above the frame [`SessionReading`] draws, and
    /// keeps it for a replay to draw again.
    fn print_note(&mut self, note: String) {
        {
            let _term = lock_term();
            erase_input_frame();
            session_notes::print_note(&note);
            redraw_input_frame();
        }
        self.notes.push(note);
    }

    /// The notes printed since the last call, as display events.
    fn take_notes(&mut self) -> impl Iterator<Item = DisplayEvent> {
        std::mem::take(&mut self.notes)
            .into_iter()
            .map(DisplayEvent::SessionNote)
    }
}

impl StreamHandler for WatchIdleHandler {
    fn on_lifecycle_event(&mut self, event: &aura_events::run::SessionEvent) {
        if let Some(note) = session_notes::lifecycle_note(event, session_notes::NoteScope::Watch) {
            self.print_note(note);
        }
    }

    fn on_session_gap(&mut self, resumed_at: u64) {
        self.print_note(session_notes::gap_note(resumed_at));
    }
}

/// Standard output held back while the ended runs of a session are read,
/// to be drawn at once afterwards.
struct CatchUp {
    quiet_output: crate::ui::quiet_output::QuietOutput,
}

impl CatchUp {
    /// `None` where standard output cannot be sent nowhere. The runs are
    /// then drawn as they are read.
    fn begin() -> Option<Self> {
        crate::ui::quiet_output::QuietOutput::begin().map(|quiet_output| Self { quiet_output })
    }

    /// Puts standard output back and draws the given events below what the
    /// screen showed before the catch-up began.
    fn draw(self, display_events: &[DisplayEvent]) {
        drop(self.quiet_output);
        let _term = lock_term();
        erase_input_frame();
        crate::ui::event_replay::replay_display_events_below_output(display_events);
        redraw_input_frame();
    }
}

/// What reading a session's runs through its newest one gave.
struct RunsThroughNewest {
    /// The prompt and answer of each run read to its ending.
    turns: Vec<(String, String)>,
    /// What the runs drew, and the notes between them, in order.
    display_events: Vec<DisplayEvent>,
    /// What the runs reported for the status line, the newest of each.
    readings: crate::ui::status_bar::ConversationReadings,
    /// Whether the reading got through the newest run's ending.
    is_caught_up: bool,
}

/// Reads the session's runs through the given newest run.
///
/// The runs that had ended when the reading began are read out of sight and
/// drawn at once. The run going on then, if any, is drawn as it is read,
/// and the approvals it still waits on are answered with the given
/// answering, if there is one.
fn read_runs_through_newest(
    rt: &Runtime,
    follow: &mut crate::api::session_follow::SessionFollow,
    reading: &SessionReading,
    input_buf: &Arc<Mutex<String>>,
    newest_run: aura_events::RunId,
    live_run: Option<aura_events::RunId>,
    live_run_approvals: Option<&crate::api::approval::LiveRunApprovals>,
) -> RunsThroughNewest {
    let mut idle = WatchIdleHandler::default();
    let mut catch_up = CatchUp::begin();
    let mut turns = Vec::new();
    let mut display_events = Vec::new();
    let mut readings = crate::ui::status_bar::ConversationReadings::default();
    let is_caught_up = loop {
        let next = rt.block_on(follow.next_run_up_to(newest_run, &reading.cancel, &mut idle));
        display_events.extend(idle.take_notes());
        let run = match next {
            Some(NextRunUpTo::Started(run)) => run,
            // A gap took the rest of the newest run, its ending included.
            Some(NextRunUpTo::LastRunOver) => break true,
            None => break false,
        };
        if Some(run.run_id) == live_run
            && let Some(catch_up) = catch_up.take()
        {
            catch_up.draw(&display_events);
        }
        let run_id = run.run_id;
        let prompt = run.prompt.clone();
        // Only the run going on can still wait on an approval.
        let approvals = live_run_approvals
            .filter(|_| Some(run.run_id) == live_run)
            .cloned();
        crate::ui::terminal_status::quiet(Some(run.run_id) != live_run);
        let read = reading.read_run(rt, follow, run, input_buf, approvals);
        crate::ui::terminal_status::quiet(false);
        display_events.extend(read.display_events);
        readings.update_with(read.readings);
        if !matches!(read.stop, ReadStop::RunEnded | ReadStop::RunEndingLost) {
            break false;
        }
        if let Some(prompt) = prompt
            && !read.answer_for_history.is_empty()
        {
            turns.push((prompt, read.answer_for_history));
        }
        if run_id == newest_run {
            break true;
        }
    };
    if let Some(catch_up) = catch_up {
        catch_up.draw(&display_events);
    }
    RunsThroughNewest {
        turns,
        display_events,
        readings,
        is_caught_up,
    }
}

/// Which keys stop a [`SessionReading`] early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadingStopsOn {
    /// Esc, or Ctrl-C once.
    EscOrCtrlC,
    /// Only quitting (Ctrl-C twice). Esc does what it does at the prompt.
    Quitting,
}

/// Shows the runs of a session as it reads them, and reads the keys that
/// can stop it.
struct SessionReading {
    cancel: Arc<AtomicBool>,
    is_reading: Arc<AtomicBool>,
    /// Held by the one thread that reads the keyboard: the key reader
    /// between runs, and the run being rendered while it renders.
    keyboard: Arc<Mutex<()>>,
    key_reader: Option<thread::JoinHandle<()>>,
}

impl SessionReading {
    /// Prints the given title for the session, and the hint under it if
    /// there is one. Then starts reading keys.
    fn begin(
        input_buf: &Arc<Mutex<String>>,
        title: &str,
        session: &aura_events::SessionId,
        hint: Option<&str>,
        stops_on: ReadingStopsOn,
    ) -> Self {
        println!(
            "{} {} {}",
            "●"
                .with(random_bullet_color())
                .attribute(crossterm::style::Attribute::Bold),
            title.attribute(crossterm::style::Attribute::Bold),
            session.as_str().themed(AuraStyle::Muted),
        );
        if let Some(hint) = hint {
            println!(
                "{} {}",
                "└─".themed(AuraStyle::Connector),
                hint.themed(AuraStyle::Muted),
            );
        }
        println!();

        if let Ok(mut buf) = input_buf.lock() {
            buf.clear();
        }
        set_noncanonical_noecho();
        set_processing(true);
        crate::ui::state::CTRLC_STOPS_WATCHING
            .store(stops_on == ReadingStopsOn::EscOrCtrlC, Ordering::Relaxed);
        crate::ui::state::IS_ESC_IGNORED
            .store(stops_on == ReadingStopsOn::Quitting, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        // Between runs, no animation reads the keyboard. This thread reads
        // it instead, to catch the key that stops the reading. While a run
        // renders, its animation reads the keyboard and this thread waits,
        // so the two never take the input line and the terminal at once.
        let is_reading = Arc::new(AtomicBool::new(true));
        let keyboard = Arc::new(Mutex::new(()));
        let key_reader = {
            let is_reading = is_reading.clone();
            let cancel = cancel.clone();
            let input_buf = input_buf.clone();
            let keyboard = keyboard.clone();
            thread::spawn(move || {
                while is_reading.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
                    // The keyboard is let go before the sleep, so a run
                    // about to render can take it.
                    let stop_pressed = match keyboard.lock() {
                        Ok(_keyboard) => input_buf
                            .lock()
                            .map(|mut buf| drain_stdin(&mut buf))
                            .unwrap_or(false),
                        Err(_) => return,
                    };
                    if stop_pressed {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            })
        };
        // Keep the frame drawn between runs. The status rows then stay at the
        // bottom, and the closing line has a frame to erase.
        redraw_input_frame();
        Self {
            cancel,
            is_reading,
            keyboard,
            key_reader: Some(key_reader),
        }
    }

    /// Renders the given run the way a turn renders, in place of the frame
    /// drawn between runs. Stops when the run ends or the reading is stopped.
    ///
    /// The approvals the run still waits on are answered here when the
    /// answering is given. Without it they are left to the session's
    /// claimant.
    fn read_run(
        &self,
        rt: &Runtime,
        follow: &mut crate::api::session_follow::SessionFollow,
        run: crate::api::session_follow::RunStart,
        input_buf: &Arc<Mutex<String>>,
        live_run_approvals: Option<crate::api::approval::LiveRunApprovals>,
    ) -> RunAsRead {
        // The run's animation reads the keyboard while it renders, so the
        // key reader waits until it is done.
        let _keyboard = self.keyboard.lock();
        erase_input_frame();
        let read = watch_run(rt, follow, run, input_buf, &self.cancel, live_run_approvals);
        redraw_input_frame();
        read
    }

    /// Whether Esc or Ctrl-C stopped the reading.
    fn was_stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Stops reading keys and prints the given closing line, if any.
    ///
    /// Returns what was typed and not yet sent, for the next prompt. A
    /// message or command queued meanwhile is left for the caller.
    fn finish(mut self, input_buf: &Arc<Mutex<String>>, closing: Option<&str>) -> String {
        self.is_reading.store(false, Ordering::Relaxed);
        if let Some(key_reader) = self.key_reader.take() {
            let _ = key_reader.join();
        }
        crate::ui::state::CTRLC_STOPS_WATCHING.store(false, Ordering::Relaxed);
        crate::ui::state::IS_ESC_IGNORED.store(false, Ordering::Relaxed);
        let typed = input_buf
            .lock()
            .map(|mut buf| std::mem::take(&mut *buf))
            .unwrap_or_default();
        erase_input_frame();
        if let Some(closing) = closing {
            println!(
                "{} {}",
                "└─".themed(AuraStyle::Connector),
                closing.themed(AuraStyle::Muted),
            );
            println!();
        }
        set_processing(false);
        redraw_input_frame();
        typed
    }
}

/// `/attach`: watches the session or takes control of it, as the given mode
/// asks.
///
/// Quitting while it reads another client's run quits the CLI. Otherwise
/// the prompt comes back with what was typed meanwhile, after a command
/// typed meanwhile runs.
#[allow(clippy::too_many_arguments)]
fn attach_to_session(
    rt: &Runtime,
    backend: &Backend,
    input_buf: &Arc<Mutex<String>>,
    session: aura_events::SessionId,
    mode: registry::AttachMode,
    config: &AppConfig,
    conversation: &mut ConversationHistory,
    conv_store: &mut Option<ConversationStore>,
) -> InputAfterFollowing {
    match mode {
        registry::AttachMode::Watch => {
            watch_session(rt, backend, input_buf, session, conversation, conv_store)
        }
        registry::AttachMode::Control => take_control_of_session(
            rt,
            backend,
            input_buf,
            session,
            SessionAdoption::TakingControl,
            config,
            conversation,
            conv_store,
        ),
    }
}

/// `--resume` or `/resume` of a conversation kept on the server: reads it
/// back from its session and puts its prompts in the input history.
#[allow(clippy::too_many_arguments)]
fn resume_from_server(
    rt: &Runtime,
    backend: &Backend,
    input_buf: &Arc<Mutex<String>>,
    session: aura_events::SessionId,
    config: &AppConfig,
    conversation: &mut ConversationHistory,
    conv_store: &mut Option<ConversationStore>,
    input_reader: &mut rustyline::Editor<input_reader::AuraHelper, rustyline::history::FileHistory>,
) -> InputAfterFollowing {
    let input = take_control_of_session(
        rt,
        backend,
        input_buf,
        session.clone(),
        SessionAdoption::Resuming,
        config,
        conversation,
        conv_store,
    );
    // A resume that did not make the session the conversation leaves the
    // conversation as it was, so the status line names that one again.
    if session_of_conversation(conv_store).as_ref() != Some(&session) {
        show_session_of_conversation(backend, conversation, conv_store);
        update_status_bar();
    }
    commands::load_input_history_from_conversation(conversation, input_reader);
    input
}

/// `/attach` to watch: renders each run of the session as it comes, the
/// way a turn renders.
///
/// Reading starts at the start of what the server holds. It goes on until
/// Esc or Ctrl-C, or until the server ends the stream. Nothing joins the
/// conversation.
///
/// The status rows stay at the bottom the whole time, under a border and a
/// hint where the input box would be. Keys other than Esc and Ctrl-C are
/// ignored.
///
/// When the watch ends, the CLI returns to the conversation it was on
/// ([`return_to_conversation`]). Returns what goes on the input line.
fn watch_session(
    rt: &Runtime,
    backend: &Backend,
    input_buf: &Arc<Mutex<String>>,
    session: aura_events::SessionId,
    conversation: &mut ConversationHistory,
    conv_store: &Option<ConversationStore>,
) -> InputAfterFollowing {
    let Some(http) = backend.as_http() else {
        println!("/attach needs HTTP mode (--api-url).");
        redraw_input_frame();
        return InputAfterFollowing::unsent(String::new());
    };
    let opened = rt.block_on(http.follow_session(session.clone(), ObserverRole::Watcher));
    let mut follow = match opened {
        Ok(follow) => follow,
        Err(error) => {
            println!("{}", format!("error: {error}").themed(AuraStyle::Muted));
            redraw_input_frame();
            return InputAfterFollowing::unsent(String::new());
        }
    };
    // What the watch reads shows on its own, and the status line names the
    // watched session, until the view is put back.
    let conversation_view =
        crate::ui::conversation_view::ConversationView::put_aside_and_start_blank();
    crate::ui::state::set_shown_session(Some(crate::ui::state::ShownSession::MaybeOnServer(
        session.clone(),
    )));
    crate::ui::state::IS_WATCHING_SESSION.store(true, Ordering::Relaxed);
    let _ = execute!(io::stdout(), cursor::Hide);
    // The hint for Esc sits at the bottom, where the input box would be.
    let reading = SessionReading::begin(
        input_buf,
        "Watching",
        &session,
        None,
        ReadingStopsOn::EscOrCtrlC,
    );
    // The runs so far are drawn at once, then the watch follows new ones.
    let newest_runs = rt
        .block_on(http.session(&session))
        .ok()
        .and_then(|summary| {
            Some((
                summary.current_run.or(summary.last_run)?,
                summary.current_run,
            ))
        });
    let is_caught_up = newest_runs.is_none_or(|(newest_run, live_run)| {
        read_runs_through_newest(
            rt,
            &mut follow,
            &reading,
            input_buf,
            newest_run,
            live_run,
            None,
        )
        .is_caught_up
    });
    let mut idle = WatchIdleHandler::default();
    while is_caught_up && let Some(run) = rt.block_on(follow.next_run(&reading.cancel, &mut idle)) {
        let read = reading.read_run(rt, &mut follow, run, input_buf, None);
        if !matches!(read.stop, ReadStop::RunEnded | ReadStop::RunEndingLost) {
            break;
        }
    }
    drop(follow);
    let closing = if reading.was_stopped() {
        "Stopped watching"
    } else {
        "The server ended the session's stream"
    };
    // The watch's frame has the same rows as the input frame. With the flag
    // off, `finish` erases it as an input frame.
    crate::ui::state::IS_WATCHING_SESSION.store(false, Ordering::Relaxed);
    // A watch reads no keys but Esc and Ctrl-C, so nothing was typed.
    let _ = reading.finish(input_buf, Some(closing));
    return_to_conversation(
        rt,
        backend,
        input_buf,
        conversation_view,
        conversation,
        conv_store,
    )
}

/// Returns to the conversation the CLI was on before `/attach` watched
/// another session.
///
/// The conversation is shown below what the watch showed, so the watch
/// stays in the scrollback.
///
/// A conversation that shows a prompt (sent from this process, or resumed)
/// is replayed from what this CLI holds of it. Then, if the CLI follows the
/// conversation's session, the runs other clients started there meanwhile
/// are read from the server and join the conversation. The read starts
/// after the first event of the first run the conversation does not have.
///
/// A conversation with nothing sent yet is shown the way a newly opened
/// CLI shows it.
///
/// Returns what goes on the input line.
fn return_to_conversation(
    rt: &Runtime,
    backend: &Backend,
    input_buf: &Arc<Mutex<String>>,
    conversation_view: crate::ui::conversation_view::ConversationView,
    conversation: &mut ConversationHistory,
    conv_store: &Option<ConversationStore>,
) -> InputAfterFollowing {
    // The watch is over, so what it read of the session is saved now.
    crate::api::session_history::save_sessions_read();
    erase_input_frame();
    if !conversation_view.shows_a_prompt() {
        // As at startup: the banner, the agent's overview and its call to
        // action, a blank line, and the input frame.
        conversation_view.put_back_as_just_opened();
        if let Some(agent) = rt.block_on(backend.startup_agent_overview()) {
            crate::ui::agent_overview::print_agent_overview(&agent);
            crate::ui::agent_overview::print_startup_cta(&agent);
        }
        println!();
        redraw_input_frame();
        return InputAfterFollowing::unsent(String::new());
    }
    conversation_view.put_back_below_output();
    let runs = runs_of_other_clients_to_show(rt, backend, conv_store);
    let (Some((session, first_run)), Some(http)) = (runs, backend.as_http()) else {
        redraw_input_frame();
        return InputAfterFollowing::unsent(String::new());
    };
    let mut followed = follow_runs_of_other_clients(
        rt,
        http,
        input_buf,
        &session,
        FollowStart::Run(first_run),
        ReasonToFollow::StartedAtThePrompt(String::new()),
    );
    add_turns_of_other_clients(&mut followed, conversation, conv_store);
    input_after_following(
        WaitingInput::TypedLine(followed.on_input_line),
        &followed.end,
    )
}

/// How far `/attach` to control read the session it takes over.
enum ControlReading {
    /// Read through the session's newest run, which has ended.
    CaughtUp,
    /// Did not reach the end of the newest run: quitting stopped the
    /// reading, or the stream ended.
    CutShort,
}

/// Why the CLI reads a session's runs to make the session its
/// conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionAdoption {
    /// `/attach` to take control of another client's session.
    TakingControl,
    /// `--resume` or `/resume` of a conversation kept on the server.
    Resuming,
}

/// Makes the session this conversation, so the next prompts run on it:
/// `/attach` to control takes another client's session over, and
/// `--resume` or `/resume` reads back a conversation kept on the server.
///
/// The session's id must be `cs_` and 32 hex digits, so a prompt can start a
/// run on it. Taking control attaches as the session's claimant, so if
/// another client claims the session, the attach is refused.
///
/// The session's stream is read from the start of what the server holds.
/// Each run renders as `/attach` to watch renders it, through the session's
/// newest run. A run still going is followed to its ending. Esc does
/// nothing, since the run may be another client's. Only quitting stops the
/// reading, and the run goes on. A command typed meanwhile acts as if the
/// reading had been instant: `/stop` stops the run going on the session,
/// and other commands and a prompt sent meanwhile go once the session is
/// the conversation.
///
/// The conversation is then rebuilt from each run's prompt and answer, and
/// the session's agent becomes the selected model. From then on the
/// session's id names the session the prompts run on
/// ([`session_name_of_conversation`]).
///
/// Returns what goes on the input line: the commands typed meanwhile, then
/// a prompt sent meanwhile, which is sent once the session is the
/// conversation, or the text typed.
#[allow(clippy::too_many_arguments)]
fn take_control_of_session(
    rt: &Runtime,
    backend: &Backend,
    input_buf: &Arc<Mutex<String>>,
    session: aura_events::SessionId,
    reason: SessionAdoption,
    config: &AppConfig,
    conversation: &mut ConversationHistory,
    conv_store: &mut Option<ConversationStore>,
) -> InputAfterFollowing {
    let refuse = |why: String| {
        println!("{}", format!("error: {why}").themed(AuraStyle::Muted));
        redraw_input_frame();
        input_after_following(WaitingInput::TypedLine(String::new()), &FollowEnd::Stopped)
    };
    let Some(http) = backend.as_http() else {
        return refuse("/attach needs HTTP mode (--api-url).".to_owned());
    };
    if !crate::api::runtime::starts_run_on(&session) {
        return refuse(super::commands::why_session_is_watch_only(&session));
    }
    let summary = match rt.block_on(http.session(&session)) {
        Ok(summary) => summary,
        Err(error) => {
            let cause = ReadOnlyCause::of_failed_read(&error);
            if reason == SessionAdoption::Resuming
                && let Some(cause) = cause
                && let Some(typed) = resume_from_saved_copy(
                    rt,
                    http,
                    input_buf,
                    &session,
                    cause,
                    config,
                    conversation,
                    conv_store,
                )
            {
                // The saved copy is read-only, so a prompt sent meanwhile
                // cannot go.
                return input_after_following(WaitingInput::TypedLine(typed), &FollowEnd::Stopped);
            }
            // With no copy saved on this machine, there is nothing to show
            // of a session the server no longer has.
            return match cause {
                Some(ReadOnlyCause::SessionNotFound) => refuse(format!(
                    "remote session {session} is not available: the server does not have it"
                )),
                _ => refuse(error.to_string()),
            };
        }
    };
    // Taking control reads as the session's claimant, so another client's
    // claim refuses it. Resuming only reads.
    let (role, title) = match reason {
        SessionAdoption::TakingControl => (ObserverRole::Claimant, "Taking control of"),
        SessionAdoption::Resuming => (ObserverRole::Watcher, "Resuming"),
    };
    // With no run going, the wait is only the reading of the ended runs.
    let hint = match (summary.current_run, reason) {
        (None, _) => "reading what the session holds",
        (Some(_), SessionAdoption::TakingControl) => {
            "the session is yours once its newest run ends"
        }
        (Some(_), SessionAdoption::Resuming) => "the prompt comes back once its newest run ends",
    };
    let opened = rt.block_on(http.follow_session(session.clone(), role));
    let mut follow = match opened {
        Ok(follow) => follow,
        Err(RuntimeApiError::SessionClaimed { .. }) => {
            return refuse(format!(
                "another client controls {session}; /attach and [w]atch to follow it instead"
            ));
        }
        Err(error) => return refuse(error.to_string()),
    };

    // The session's runs are read onto a blank view, kept if the session
    // becomes the conversation and dropped if it does not.
    let conversation_view =
        crate::ui::conversation_view::ConversationView::put_aside_and_start_blank();
    // The session's runs may be another client's, so Esc neither stops
    // them nor stops reading them.
    let reading = SessionReading::begin(
        input_buf,
        title,
        &session,
        Some(hint),
        ReadingStopsOn::Quitting,
    );
    // Taking control claims the session with presence, so this CLI answers
    // the approvals of the run going on. Resuming only reads, and leaves them
    // to the session's claimant.
    let live_run_approvals = match (reason, http.runtime_client()) {
        (SessionAdoption::TakingControl, Some(runtime)) => {
            Some(crate::api::approval::LiveRunApprovals::new(
                crate::api::approval::ApprovalPoster::new(
                    Arc::new(config.clone()),
                    http.api_url().clone(),
                ),
                runtime,
                session.clone(),
            ))
        }
        _ => None,
    };
    // Only quitting stops the reading. A run going on goes on, unless
    // `/stop` is typed meanwhile.
    let take_up = http.runtime_client().map(|client| {
        crate::ui::mid_stream::SessionBeingTakenUp {
            session: session.clone(),
            client,
            runtime: rt.handle().clone(),
        }
        .begin()
    });
    let runs_read = match summary.current_run.or(summary.last_run) {
        None => RunsThroughNewest {
            turns: Vec::new(),
            display_events: Vec::new(),
            readings: crate::ui::status_bar::ConversationReadings::default(),
            is_caught_up: true,
        },
        Some(newest_run) => read_runs_through_newest(
            rt,
            &mut follow,
            &reading,
            input_buf,
            newest_run,
            summary.current_run,
            live_run_approvals.as_ref(),
        ),
    };
    drop(take_up);
    let (control_reading, end) = if runs_read.is_caught_up {
        (ControlReading::CaughtUp, FollowEnd::RunEnded)
    } else {
        (ControlReading::CutShort, FollowEnd::Stopped)
    };
    let read_through = follow.last_seen();
    drop(follow);
    // Once the session is the conversation, print nothing more, since the
    // status line names it. When it isn't, say why.
    let closing = match control_reading {
        ControlReading::CutShort => {
            // A command typed meanwhile waited to run on the session, which
            // is not the conversation, so it is not run on the conversation
            // either. Quitting still quits.
            crate::ui::state::drop_pending_commands_that_do_not_quit();
            conversation_view.put_back();
            Some(
                "Stopped before the session's newest run; your conversation is unchanged"
                    .to_owned(),
            )
        }
        ControlReading::CaughtUp => {
            // The session is now the conversation, so the conversation's
            // old view goes.
            drop(conversation_view);
            http.check_agent_on_every_start();
            adopt_session(
                &session,
                &summary.agent,
                runs_read,
                config,
                conversation,
                conv_store,
            );
            // Watch the session from here on, to see who claims it and
            // which runs other clients start on it.
            if let Some(newest_run) = summary.current_run.or(summary.last_run) {
                crate::ui::session_watch::note_run_in_conversation(newest_run);
            }
            if let Some(client) = http.runtime_client() {
                crate::ui::session_watch::watch(client, session.clone(), read_through, None);
            }
            None
        }
    };
    let typed = reading.finish(input_buf, closing.as_deref());
    // Once the session is the conversation, a prompt sent meanwhile goes on
    // it. When the reading was cut short, it goes back on the input line.
    input_after_following(WaitingInput::TypedLine(typed), &end)
}

/// `--resume` or `/resume` of a session that the server does not have or
/// that cannot be read because the server is unreachable: shows the copy
/// of the session saved on this machine and makes the session the
/// conversation, as a resume does. The session is then read-only for the
/// given cause, until its watch finds it on the server.
///
/// The saved runs are drawn at once, as a resume draws the runs that had
/// ended. A saved run without its ending is drawn as far as it was saved,
/// and gives the conversation no turn.
///
/// Returns what was typed meanwhile, for the next prompt. `None`, with
/// nothing shown, when no run of the session was saved.
#[allow(clippy::too_many_arguments)]
fn resume_from_saved_copy(
    rt: &Runtime,
    http: &crate::backend::http::HttpBackend,
    input_buf: &Arc<Mutex<String>>,
    session: &aura_events::SessionId,
    cause: ReadOnlyCause,
    config: &AppConfig,
    conversation: &mut ConversationHistory,
    conv_store: &mut Option<ConversationStore>,
) -> Option<String> {
    let client = http.runtime_client()?;
    let events = crate::api::session_events::SessionEventStream::saved_copy(
        client.clone(),
        session.clone(),
    )?;
    let newest = crate::api::session_history::newest_run_read(session)?;
    let mut follow = crate::api::session_follow::SessionFollow::new(events);
    // The saved copy always becomes the conversation, so its runs are read
    // onto a blank view that is kept.
    let conversation_view =
        crate::ui::conversation_view::ConversationView::put_aside_and_start_blank();
    let reading = SessionReading::begin(
        input_buf,
        "Resuming",
        session,
        Some("reading the copy saved on this machine"),
        ReadingStopsOn::Quitting,
    );
    let runs_read = read_runs_through_newest(
        rt,
        &mut follow,
        &reading,
        input_buf,
        newest.run_id,
        None,
        None,
    );
    let read_through = follow.last_seen();
    drop(follow);
    // The session is now the conversation, so the conversation's old view
    // goes.
    drop(conversation_view);
    http.check_agent_on_every_start();
    adopt_session(
        session,
        &newest.agent,
        runs_read,
        config,
        conversation,
        conv_store,
    );
    crate::ui::session_watch::note_run_in_conversation(newest.run_id);
    crate::ui::session_watch::watch(client, session.clone(), read_through, Some(cause));
    let closing = format!(
        "read-only: {}; prompts are not sent until the server has the session again",
        cause.describe()
    );
    Some(reading.finish(input_buf, Some(&closing)))
}

/// Hides the cursor and moves it to the frame's last input row, where
/// [`erase_input_frame`] expects it. `readline` leaves the cursor one row
/// below the end of the text.
fn move_to_frame_end_after_readline() {
    let _ = execute!(io::stdout(), cursor::Hide);
    let rows_down = i32::from(frame_lines()) - 1 - i32::from(text_lines());
    if rows_down >= 0 {
        let _ = execute!(
            io::stdout(),
            cursor::MoveDown(u16::try_from(rows_down).unwrap_or(u16::MAX))
        );
    } else {
        let _ = execute!(
            io::stdout(),
            cursor::MoveUp(u16::try_from(-rows_down).unwrap_or(u16::MAX))
        );
    }
}

/// Why the REPL follows the runs other clients started on its session.
enum ReasonToFollow {
    /// A prompt waiting for the runs.
    QueuedPrompt(String),
    /// The runs took over the prompt. Holds the text typed there.
    StartedAtThePrompt(String),
}

/// How following other clients' runs ended.
enum FollowEnd {
    /// The session's newest run ended, or there was none to wait for.
    RunEnded,
    /// Following stopped before then.
    Stopped,
}

/// What waited while other clients' runs were followed.
enum WaitingInput {
    /// A prompt sent to the session, which waited for the runs.
    QueuedPrompt(String),
    /// Text on the input line, not sent.
    TypedLine(String),
}

/// What the input line holds once other clients' runs were followed.
enum InputAfterFollowing {
    Quit,
    /// The lines that go on the input line, one after another.
    Lines(Vec<WaitingLine>),
}

impl InputAfterFollowing {
    /// The given text on the input line, not sent.
    fn unsent(line: String) -> Self {
        if line.is_empty() {
            return Self::Lines(Vec::new());
        }
        Self::Lines(vec![WaitingLine {
            text: line,
            is_submitted: false,
        }])
    }
}

/// A line that waits to go on the input line.
#[derive(Debug, PartialEq, Eq)]
struct WaitingLine {
    text: String,
    /// Whether the line is sent once it is on the input line.
    is_submitted: bool,
}

impl WaitingLine {
    /// The line of the given command, sent once it is on the input line.
    fn command(pending: crate::repl::registry::PendingCommand) -> Self {
        Self {
            text: format!("{} {}", pending.command.name, pending.args)
                .trim_end()
                .to_owned(),
            is_submitted: true,
        }
    }
}

/// The lines that wait to go on the input line, in order.
#[derive(Default)]
struct WaitingLines(std::collections::VecDeque<WaitingLine>);

impl WaitingLines {
    /// Puts the given lines behind the lines waiting.
    fn add(&mut self, lines: Vec<WaitingLine>) {
        self.0.extend(lines);
    }

    /// Takes the next line for the input line. With no line waiting, the
    /// input line is empty.
    fn next_line(&mut self) -> WaitingLine {
        self.0.pop_front().unwrap_or(WaitingLine {
            text: String::new(),
            is_submitted: false,
        })
    }

    /// Puts the given lines behind the lines waiting, then takes the next
    /// line for the input line.
    fn next_line_after_adding(&mut self, lines: Vec<WaitingLine>) -> WaitingLine {
        self.add(lines);
        self.next_line()
    }
}

/// The input line once other clients' runs were followed, from what waited
/// for them and what was typed while they were shown.
fn input_after_following(waiting: WaitingInput, end: &FollowEnd) -> InputAfterFollowing {
    input_from_what_waited(waiting, end, take_pending_commands(), take_queued_input())
}

/// The commands typed while the runs were shown, such as `/stop` or
/// `/clear`, run first, in the order they were typed, and what waited then
/// goes on the input line unsent, since a command may change what to send.
/// Quitting quits.
///
/// Without one, a prompt queued while the runs were shown takes the place
/// of what waited. A prompt is sent once the newest run ended, and typed
/// text goes back on the input line unsent.
fn input_from_what_waited(
    waiting: WaitingInput,
    end: &FollowEnd,
    pending: Vec<crate::repl::registry::PendingCommand>,
    queued: String,
) -> InputAfterFollowing {
    if pending
        .iter()
        .any(crate::repl::registry::PendingCommand::quits)
    {
        return InputAfterFollowing::Quit;
    }
    let (text, is_prompt) = match waiting {
        _ if !queued.is_empty() => (queued, true),
        WaitingInput::QueuedPrompt(prompt) => (prompt, true),
        WaitingInput::TypedLine(typed) => (typed, false),
    };
    let is_submitted = pending.is_empty() && is_prompt && matches!(end, FollowEnd::RunEnded);
    let mut lines: Vec<WaitingLine> = pending.into_iter().map(WaitingLine::command).collect();
    if !text.is_empty() {
        lines.push(WaitingLine { text, is_submitted });
    }
    InputAfterFollowing::Lines(lines)
}

/// What following other clients' runs left.
struct FollowedRuns {
    end: FollowEnd,
    /// The runs followed to their ending.
    ended_runs: Vec<RunId>,
    /// The prompt and answer of each run followed to its ending. The
    /// answer is empty for a run that ended without one.
    turns: Vec<(String, String)>,
    /// What the runs followed to their ending drew, and the notes between
    /// them, in order.
    display_events: Vec<DisplayEvent>,
    /// What is on the input line.
    on_input_line: String,
    /// The run whose following was stopped before its ending.
    unfinished_run: Option<AcceptedRun>,
    /// The last event of the session the conversation has read.
    read_through: Option<SessionEventRef>,
}

/// A prompt whose start the server refused because the session's newest
/// run is by another agent than the one the prompt was sent with.
struct PromptRefusedForAgent {
    /// The prompt as it is typed to send again.
    prompt: String,
    /// The agent of the session's newest run, and how it came to differ.
    mismatch: crate::api::runtime::AgentMismatch,
}

/// The given prompt as it is typed to send again: a prompt sent detached
/// keeps its `/send-detached`.
fn prompt_as_typed(prompt: &str, liveness: aura_events::run::LivenessPolicy) -> String {
    if liveness == aura_events::run::LivenessPolicy::Continue {
        format!("/send-detached {prompt}")
    } else {
        prompt.to_owned()
    }
}

/// Where following other clients' runs starts.
#[derive(Clone, Copy, Debug)]
enum FollowStart {
    /// At the given run, read from its `Accepted`.
    Run(AcceptedRun),
    /// After the given event, the last one the conversation has read. With
    /// none, at the start of what the server holds.
    AfterConversation(Option<SessionEventRef>),
}

/// Renders the runs other clients started on the session, from the given
/// start through the session's newest run. A run this CLI sent detached is
/// rendered alone.
///
/// Each run renders the way `/attach` to watch renders it. Esc or Ctrl-C
/// stops following a run this CLI sent detached. For another client's run,
/// only quitting stops it.
///
/// A queued prompt is queued like a prompt typed during a turn. Text typed
/// at the prompt stays on the input line.
///
/// The runs are not this CLI's, so stopping does not cancel them.
fn follow_runs_of_other_clients(
    rt: &Runtime,
    http: &crate::backend::http::HttpBackend,
    input_buf: &Arc<Mutex<String>>,
    session: &aura_events::SessionId,
    start: FollowStart,
    reason: ReasonToFollow,
) -> FollowedRuns {
    let typed = match &reason {
        ReasonToFollow::QueuedPrompt(_) => String::new(),
        ReasonToFollow::StartedAtThePrompt(typed) => typed.clone(),
    };
    let (read_after, first_run) = match start {
        FollowStart::Run(run) => (Some(run.accepted_event), Some(run)),
        FollowStart::AfterConversation(read_after) => (read_after, None),
    };
    let opened = rt.block_on(async {
        let summary = http.session(session).await?;
        let live_run = summary.current_run;
        let newest_run = live_run
            .or(summary.last_run)
            .or(first_run.map(|run| run.run_id));
        let follow = http
            .follow_session_after(session.clone(), read_after)
            .await?;
        Ok::<_, RuntimeApiError>((follow, newest_run, live_run))
    });
    let (mut follow, newest_run, live_run) = match opened {
        Ok((follow, Some(newest_run), live_run)) => (follow, newest_run, live_run),
        // The session has no run to follow. A queued prompt goes back on
        // the input line rather than being sent again at once.
        Ok((_, None, _)) => {
            redraw_input_frame();
            return FollowedRuns {
                end: FollowEnd::Stopped,
                ended_runs: Vec::new(),
                turns: Vec::new(),
                display_events: Vec::new(),
                on_input_line: typed,
                unfinished_run: None,
                read_through: None,
            };
        }
        Err(error) => {
            println!("{}", format!("error: {error}").themed(AuraStyle::Muted));
            redraw_input_frame();
            return FollowedRuns {
                end: FollowEnd::Stopped,
                ended_runs: Vec::new(),
                turns: Vec::new(),
                display_events: Vec::new(),
                on_input_line: typed,
                unfinished_run: first_run,
                read_through: None,
            };
        }
    };
    let is_prompt_queued = matches!(reason, ReasonToFollow::QueuedPrompt(_));
    // The first run may be one this CLI sent detached and stopped reading.
    // It is shown here once it ends, under its own title. Esc stops
    // following it, so the follow ends with it, and other clients' runs
    // after it are followed next under theirs. Followed from the
    // conversation's place, the newest run is the one that may be this
    // CLI's.
    let run_to_title = first_run.map_or(newest_run, |run| run.run_id);
    let is_detached_run_of_this_cli =
        crate::ui::session_watch::is_detached_run_of_this_cli(run_to_title);
    let last_run_to_read = if is_detached_run_of_this_cli {
        run_to_title
    } else {
        newest_run
    };
    // Esc stops following a run this CLI started. Another client's run is
    // followed until it ends, and Esc does what it does at the prompt.
    let (title, hint, stops_on) = match (reason, is_detached_run_of_this_cli) {
        (ReasonToFollow::QueuedPrompt(prompt), true) => {
            crate::ui::state::set_queued_input(prompt);
            (
                "Queued behind your detached run on",
                "your prompt is sent when it ends; Esc or Ctrl-C to stop waiting",
                ReadingStopsOn::EscOrCtrlC,
            )
        }
        (ReasonToFollow::QueuedPrompt(prompt), false) => {
            crate::ui::state::set_queued_input(prompt);
            (
                "Queued behind another client's run on",
                "your prompt is sent when it ends",
                ReadingStopsOn::Quitting,
            )
        }
        (ReasonToFollow::StartedAtThePrompt(_), true) => (
            "Your detached run on",
            "Esc or Ctrl-C to stop following it; the run goes on",
            ReadingStopsOn::EscOrCtrlC,
        ),
        (ReasonToFollow::StartedAtThePrompt(_), false) => (
            "Another client's run on",
            "a prompt you send now goes once it ends",
            ReadingStopsOn::Quitting,
        ),
    };
    let reading = SessionReading::begin(input_buf, title, session, Some(hint), stops_on);
    if let Ok(mut buf) = input_buf.lock() {
        buf.push_str(&typed);
    }
    let mut ended_runs = Vec::new();
    let mut turns = Vec::new();
    let mut display_events = Vec::new();
    let mut idle = WatchIdleHandler::default();
    let mut is_last_ended = false;
    let mut unfinished_run = first_run;
    while let Some(next) =
        rt.block_on(follow.next_run_up_to(last_run_to_read, &reading.cancel, &mut idle))
    {
        display_events.extend(idle.take_notes());
        let started = match next {
            NextRunUpTo::Started(started) => started,
            // A gap took the rest of the last run, its ending included.
            NextRunUpTo::LastRunOver => {
                ended_runs.push(last_run_to_read);
                is_last_ended = true;
                unfinished_run = None;
                break;
            }
        };
        let run_id = started.run_id;
        let prompt = started.prompt.clone();
        crate::ui::terminal_status::quiet(Some(run_id) != live_run);
        let read = reading.read_run(rt, &mut follow, started, input_buf, None);
        crate::ui::terminal_status::quiet(false);
        let is_ended = matches!(read.stop, ReadStop::RunEnded | ReadStop::RunEndingLost);
        if is_ended {
            ended_runs.push(run_id);
            display_events.extend(read.display_events);
        }
        if is_ended && let Some(prompt) = prompt {
            turns.push((prompt, read.answer_for_history));
        }
        if run_id == last_run_to_read || !is_ended {
            is_last_ended = is_ended && run_id == last_run_to_read;
            unfinished_run = if is_ended {
                None
            } else {
                first_run
                    .filter(|run| run.run_id == run_id)
                    .or_else(|| follow.accepted_run(run_id))
            };
            break;
        }
    }
    let (end, closing) = match (is_last_ended, is_prompt_queued) {
        (true, true) => (FollowEnd::RunEnded, "The run ended; sending your prompt"),
        (true, false) => (FollowEnd::RunEnded, "The run ended"),
        (false, _) if !reading.was_stopped() => {
            (FollowEnd::Stopped, "The server ended the session's stream")
        }
        (false, true) => (FollowEnd::Stopped, "Stopped waiting; the run goes on"),
        (false, false) => (FollowEnd::Stopped, "Stopped following; the run goes on"),
    };
    // The follow showed the session's notes as far as it read.
    if let Some(last_seen) = follow.last_seen() {
        crate::ui::session_watch::drop_notes_through(last_seen.seq);
    }
    // The conversation has read the session up to the run it stopped
    // following, which is read whole once it ends. A run stopped before its
    // `Accepted` was read leaves the conversation where it was.
    let read_through = match (unfinished_run, is_last_ended) {
        (Some(run), _) => Some(run.accepted_event),
        (None, false) if ended_runs.is_empty() => read_after,
        (None, _) => follow.last_seen(),
    };
    let on_input_line = reading.finish(input_buf, Some(closing));
    // Another client's run may have changed the session's agent since
    // `/model` picked one, so the next start is checked again and asks
    // before switching the session.
    if !ended_runs.is_empty() || unfinished_run.is_some() {
        http.check_agent_after_other_run();
    }
    FollowedRuns {
        end,
        ended_runs,
        turns,
        display_events,
        on_input_line,
        unfinished_run,
        read_through,
    }
}

/// The runs other clients started on the conversation's server session
/// that this CLI has not shown yet.
///
/// Returns the session and the first of those runs, the first run the
/// session watch noted.
///
/// A prompt waits for these runs, so it is never sent before the
/// conversation has them. When the server says another client's run is
/// going that the watch has not noted yet, the watch is given a moment to
/// read its start.
fn runs_of_other_clients_to_show(
    rt: &Runtime,
    backend: &Backend,
    conv_store: &Option<ConversationStore>,
) -> Option<(aura_events::SessionId, AcceptedRun)> {
    let http = backend.as_http()?;
    http.runtime_client()?;
    let session =
        session_of_conversation(conv_store).or_else(crate::ui::session_watch::watched_session)?;
    let first_unshown_run = || {
        crate::ui::session_watch::take_first_unshown_run_of_another_client()
            .filter(|(watched, _)| *watched == session)
            .map(|(_, run)| (session.clone(), run))
    };
    if let Some(first) = first_unshown_run() {
        return Some(first);
    }
    let summary = rt.block_on(http.session(&session)).ok()?;
    let run = summary.current_run?;
    if http.stopped_run() == Some(run)
        || crate::ui::session_watch::is_shown_once_ended(run)
        || crate::ui::session_watch::is_in_conversation(run)
    {
        return None;
    }
    let waited_since = std::time::Instant::now();
    while waited_since.elapsed() < WATCH_CATCH_UP {
        std::thread::sleep(WATCH_CATCH_UP / 20);
        if let Some(first) = first_unshown_run() {
            return Some(first);
        }
    }
    None
}

/// Adds the followed turns of other clients to the conversation and saves
/// it, so the next prompt is sent with them.
///
/// A run whose following was stopped is shown again once it ends, so its
/// turn can join too.
fn add_turns_of_other_clients(
    followed: &mut FollowedRuns,
    conversation: &mut ConversationHistory,
    conv_store: &Option<ConversationStore>,
) {
    for run in &followed.ended_runs {
        crate::ui::session_watch::note_run_in_conversation(*run);
    }
    if let Some(run) = followed.unfinished_run {
        crate::ui::session_watch::show_once_ended(run);
    }
    if let Some(event) = followed.read_through {
        crate::ui::session_watch::note_conversation_read_through(event);
    }
    if followed.turns.is_empty() && followed.display_events.is_empty() {
        return;
    }
    for (prompt, answer) in followed.turns.drain(..) {
        // A run that finished with no text gives the history no turn. The
        // view still shows what it drew.
        if answer.is_empty() {
            continue;
        }
        conversation.add_user(&prompt);
        conversation.add_assistant(&answer);
    }
    extend_display_events(std::mem::take(&mut followed.display_events));
    if let Some(store) = conv_store {
        with_event_log(|log| store.save_all(conversation.messages(), log, is_expanded_output()));
    }
}

/// Makes the given session this CLI's conversation, kept on the server.
///
/// The current conversation is saved, or deleted if it never started, as
/// `/clear` does. The conversation's id is the session's, so its turns run
/// on the session.
///
/// A run with no answer has no turn here, like a cancelled turn.
fn adopt_session(
    session: &aura_events::SessionId,
    agent: &str,
    runs_read: RunsThroughNewest,
    config: &AppConfig,
    conversation: &mut ConversationHistory,
    conv_store: &mut Option<ConversationStore>,
) {
    let store = ConversationStore::kept_on_server(session);
    if let Some(current) = conv_store.as_ref()
        && current.uuid != store.uuid
    {
        current.save_or_delete(conversation);
    }
    let mut history = ConversationHistory::new(config.system_prompt.as_deref());
    for (prompt, answer) in &runs_read.turns {
        history.add_user(prompt);
        history.add_assistant(answer);
    }
    clear_display_events();
    extend_display_events(runs_read.display_events);
    *conversation = history;
    crate::ui::status_bar::take_up_conversation(Some(agent.to_owned()), &runs_read.readings);
    *conv_store = Some(store);
    set_stream_conv_dir(None);
    crate::ui::state::set_shown_session(Some(crate::ui::state::ShownSession::MaybeOnServer(
        session.clone(),
    )));
}

/// The server session the conversation's runs go on, if there is a
/// conversation.
fn session_of_conversation(
    conv_store: &Option<ConversationStore>,
) -> Option<aura_events::SessionId> {
    conv_store.as_ref()?.server_session()
}

/// Sets the session the status line shows (runtime API path
/// only).
///
/// The server has no session until a run starts on it, so a new
/// conversation's session shows as new until its first prompt. A session
/// named in `AURA_EXTRA_HEADERS` may already be in use, so it never shows
/// as new.
pub(crate) fn show_session_of_conversation(
    backend: &Backend,
    conversation: &ConversationHistory,
    conv_store: &Option<ConversationStore>,
) {
    use crate::ui::state::ShownSession;
    let session = backend
        .as_http()
        .filter(|http| http.runtime_client().is_some())
        .and_then(|http| {
            let id = session_of_conversation(conv_store)
                .or_else(|| http.session_from_headers())
                .or_else(|| {
                    let conversation_id = conv_store.as_ref()?.uuid.clone();
                    aura_events::SessionId::new(conversation_id)
                        .ok()
                        .map(aura_events::SessionId::from_name)
                })?;
            // A run has gone on the session once the CLI watches it.
            let is_new = http.session_from_headers().is_none()
                && crate::ui::session_watch::watched_session().as_ref() != Some(&id)
                && !with_event_log(|log| {
                    ConversationStore::is_started(conversation.messages(), log)
                });
            Some(if is_new {
                ShownSession::NotOnServerYet(id)
            } else {
                ShownSession::MaybeOnServer(id)
            })
        });
    crate::ui::state::set_shown_session(session);
}

/// `/stop`: cancels the run going on the conversation's server session.
/// Leaving a detached run never cancels it, so `/stop` is how to stop one.
pub(crate) fn stop_run_of_conversation(
    rt: &Runtime,
    backend: &Backend,
    conv_store: &Option<ConversationStore>,
) {
    let say = |text: String| println!("{}", text.themed(AuraStyle::Muted));
    let Some(http) = backend.as_http() else {
        say("/stop needs HTTP mode (--api-url).".to_owned());
        return;
    };
    let session = session_of_conversation(conv_store)
        .or_else(crate::ui::session_watch::watched_session)
        .or_else(|| http.session_from_headers());
    let Some(session) = session else {
        say("No run has gone on this conversation's session yet.".to_owned());
        return;
    };
    // The session `AURA_EXTRA_HEADERS` locks this CLI to has no run going
    // before any run goes on it, since the server does not have it yet.
    match rt.block_on(http.cancel_run_going_on(&session)) {
        Ok(Some(run)) => {
            crate::ui::session_notes::print_note(&format!("asked the server to stop run {run}"))
        }
        Ok(None) => say(format!("No run is going on {session}.")),
        Err(error) => say(format!(
            "error: the run going on {session} could not be stopped: {error}"
        )),
    }
}

/// The name of the session that the conversation's requests of the given
/// kind go on. In order, it is:
/// - the server session the conversation's runs go on, so a resumed
///   conversation keeps its session
/// - else the session `x-chat-session-id` in `AURA_EXTRA_HEADERS` names, if
///   it names one
/// - else the conversation's own id, or the given id when there is no
///   conversation
///
/// While the header is set, a conversation on a different server session
/// is not resumed (`conflict_with_session_name_from_headers`).
fn session_name_of_conversation(
    config: &AppConfig,
    conv_store: &Option<ConversationStore>,
    id_without_conversation: &str,
    kind: crate::api::session::SessionKind,
) -> Result<aura_events::SessionId, aura_events::InvalidSessionId> {
    match session_of_conversation(conv_store) {
        Some(session) => crate::api::session::resolve_chat_session_id(&[], session.as_str(), kind),
        None => crate::api::session::resolve_chat_session_id(
            &config.extra_headers,
            conv_store
                .as_ref()
                .map_or(id_without_conversation, |store| store.uuid.as_str()),
            kind,
        ),
    }
}

/// Renders one run of a watched session: its prompt, then its events as a
/// turn renders them, then its answer. Returns what stopped the read, and
/// the answer.
fn watch_run(
    rt: &Runtime,
    follow: &mut crate::api::session_follow::SessionFollow,
    run: crate::api::session_follow::RunStart,
    input_buf: &Arc<Mutex<String>>,
    cancel: &Arc<AtomicBool>,
    live_run_approvals: Option<crate::api::approval::LiveRunApprovals>,
) -> RunAsRead {
    let prompt_shown = run
        .prompt
        .clone()
        .unwrap_or_else(|| "(the run had started before the stream joined it)".to_owned());
    print_user_echo(&prompt_shown);
    println!();
    let _working = crate::ui::terminal_status::working();
    // The handler records some of what it draws in the event log and the
    // rest in the turn's events. Both are taken back below, so the run's
    // display events stay together and in order.
    let log_length_before_run = with_event_log(<[DisplayEvent]>::len);
    let turn_events: Arc<Mutex<Vec<DisplayEvent>>> = Arc::new(Mutex::new(Vec::new()));
    crate::ui::prompt::clear_agent_reasoning();
    crate::ui::prompt::reset_orch_tools();
    crate::ui::prompt::clear_turn_notices();

    let live_reasoning: Arc<Mutex<Option<LiveReasoning>>> = Arc::new(Mutex::new(None));
    let live_worker_reasoning: LiveWorkerReasoningMap =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let run_notes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let readings = Arc::new(Mutex::new(
        crate::ui::status_bar::ConversationReadings::default(),
    ));
    let anim_cleared = Arc::new(AtomicBool::new(false));
    #[allow(clippy::type_complexity)]
    let post_tool_wave: Arc<Mutex<Option<(WaveAnimation, Arc<AtomicBool>)>>> =
        Arc::new(Mutex::new(None));
    let (anim, stop_flag) =
        WaveAnimation::start("Thinking", vec![], input_buf.clone(), Some(cancel.clone()));
    prepare_input_line(input_buf, Some(cancel));

    let mut handler = ReplStreamHandler {
        pending_args: Arc::new(Mutex::new(std::collections::HashMap::new())),
        turn_events: turn_events.clone(),
        live_reasoning: live_reasoning.clone(),
        live_worker_reasoning: live_worker_reasoning.clone(),
        worker_reasoning_seen: Arc::new(AtomicBool::new(false)),
        session_info_seen: Arc::new(AtomicBool::new(false)),
        stop_flag,
        anim_cleared: anim_cleared.clone(),
        cancel: cancel.clone(),
        post_tool_wave: post_tool_wave.clone(),
        input_buf: input_buf.clone(),
        orch_state: Arc::new(Mutex::new(OrchDisplayState {
            tasks: std::collections::HashMap::new(),
        })),
        needs_blank: Arc::new(AtomicBool::new(false)),
        in_update_group: Arc::new(AtomicBool::new(false)),
        approval_poster: live_run_approvals
            .as_ref()
            .map(|approvals| approvals.poster().clone()),
        live_run_approvals,
        #[cfg(feature = "standalone-cli")]
        pending_approvals: None,
        turn_context_peak: 0,
        run_notes: run_notes.clone(),
        readings: readings.clone(),
    };
    let (reply, stop) = rt.block_on(follow.read_run(run.run_id, cancel, &mut handler));
    drop(handler);

    flush_live_reasoning(&live_reasoning);
    flush_all_worker_reasoning(&live_worker_reasoning);
    if anim_cleared.load(Ordering::Relaxed) {
        drop(anim);
    } else {
        anim.finish();
    }
    if let Ok(mut guard) = post_tool_wave.lock()
        && let Some((post_tool_anim, _)) = guard.take()
    {
        post_tool_anim.finish();
    }
    erase_input_frame();
    let notes = take_run_notes(&run_notes);
    print_notes(&notes);

    let mut display_events = vec![DisplayEvent::UserInput(prompt_shown)];
    display_events.extend(with_event_log_mut(|log| {
        log.split_off(log_length_before_run.min(log.len()))
    }));
    if let Ok(mut events) = turn_events.lock() {
        display_events.append(&mut events);
    }
    display_events.extend(notes.into_iter().map(DisplayEvent::SessionNote));

    display_events.extend(render_run_answer(&reply));
    RunAsRead {
        stop,
        answer_for_history: reply.answer_for_history(),
        display_events,
        readings: readings
            .lock()
            .map(|mut readings| std::mem::take(&mut *readings))
            .unwrap_or_default(),
    }
}

/// Draws an answer as a turn draws it: its first line as the summary, then
/// the rest as markdown. Returns the display event that draws it again.
fn render_answer(answer: &str) -> DisplayEvent {
    let (summary, text) = crate::api::session::split_first_line_summary(answer);
    if !summary.is_empty() {
        render_summary(&summary);
    }
    if !text.is_empty() {
        println!();
        render_markdown(&text);
    }
    println!();
    DisplayEvent::AssistantResponse { summary, text }
}

/// Draws what a run answered, then its error if it failed, as a turn draws
/// them. Returns the display events that draw them again.
fn render_run_answer(reply: &crate::api::run_reply::RunReply) -> Vec<DisplayEvent> {
    let mut display_events = Vec::new();
    let text = reply.text().trim();
    if !text.is_empty() {
        display_events.push(render_answer(text));
    }
    if let Some(aura_events::run::RunEnding::Failed { error }) = reply.ending() {
        crate::ui::event_replay::print_error(error);
        display_events.push(DisplayEvent::Error(error.clone()));
    }
    display_events
}

/// A run as [`watch_run`] read it.
struct RunAsRead {
    stop: ReadStop,
    /// What the run gives the conversation's history.
    answer_for_history: String,
    /// What the run drew, for a replay to draw again.
    display_events: Vec<DisplayEvent>,
    /// What the run reported for the status line.
    readings: crate::ui::status_bar::ConversationReadings,
}

/// Streaming event handler for the interactive REPL: drives the live
/// "Thinking" animation, tool-call rendering, reasoning blocks, and the
/// orchestrator task tree. State is shared via `Arc` so each turn's stream
/// mutates the same terminal-display state the REPL reads between turns.
struct ReplStreamHandler {
    pending_args:
        Arc<Mutex<std::collections::HashMap<String, BTreeMap<String, serde_json::Value>>>>,
    turn_events: Arc<Mutex<Vec<DisplayEvent>>>,
    live_reasoning: Arc<Mutex<Option<LiveReasoning>>>,
    live_worker_reasoning: LiveWorkerReasoningMap,
    /// Set once the stream delivers an `aura.orchestrator.worker_reasoning`
    /// event; gates dropping the per-delta `aura.reasoning` worker mirror.
    worker_reasoning_seen: Arc<AtomicBool>,
    /// Whether this request's stream has reported `aura.session_info`.
    session_info_seen: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    anim_cleared: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    #[allow(clippy::type_complexity)]
    post_tool_wave: Arc<Mutex<Option<(WaveAnimation, Arc<AtomicBool>)>>>,
    input_buf: Arc<Mutex<String>>,
    orch_state: Arc<Mutex<OrchDisplayState>>,
    needs_blank: Arc<AtomicBool>,
    in_update_group: Arc<AtomicBool>,
    /// HTTP client for POSTing approval decisions. `None` in standalone
    /// mode (no HTTP ingress endpoint to POST to).
    approval_poster: Option<crate::api::approval::ApprovalPoster>,
    /// The answering of the approvals of a session's live run read from the
    /// run's start.
    live_run_approvals: Option<crate::api::approval::LiveRunApprovals>,
    /// In-process approval registry for standalone (direct) mode. When set,
    /// conversational approvals are resolved locally via
    /// `PendingApprovals::resolve()` instead of an HTTP POST.
    #[cfg(feature = "standalone-cli")]
    pending_approvals: Option<aura::hitl::PendingApprovals>,
    /// Largest context size any `aura.tool_usage` reported this request.
    turn_context_peak: u64,
    /// Notes on what happened to the run.
    run_notes: Arc<Mutex<Vec<String>>>,
    /// What the run reported for the status line.
    readings: Arc<Mutex<crate::ui::status_bar::ConversationReadings>>,
}

impl ReplStreamHandler {
    /// Renumber handler-owned row records (task headers, live reasoning
    /// bodies) after a tree-gap insertion moved rows at/below `shift.at`
    /// down. The statically-tracked records were already renumbered by
    /// `commit_tree_gap`.
    fn apply_tree_shift(&self, shift: &crate::ui::orchestrator::TreeShift) {
        if let Ok(mut os) = self.orch_state.lock() {
            for info in os.tasks.values_mut() {
                if info.header_line_num >= shift.at {
                    info.header_line_num += shift.by;
                }
            }
        }
        if let Ok(mut guard) = self.live_worker_reasoning.lock() {
            for state in guard.values_mut() {
                if state.body_line_num >= shift.at {
                    state.body_line_num += shift.by;
                }
            }
        }
        if let Ok(mut guard) = self.live_reasoning.lock()
            && let Some(state) = guard.as_mut()
        {
            if state.body_line_num >= shift.at {
                state.body_line_num += shift.by;
            }
            if state.open_row_line_num >= shift.at {
                state.open_row_line_num += shift.by;
            }
        }
    }

    /// Apply one `aura.orchestrator.worker_reasoning` delta to its task's
    /// live block, opening the block (a `└─ ● Reasoning` tree entry with an
    /// in-place-updated body row) on the task's first chunk. Concurrent
    /// tasks each own an entry in `live_worker_reasoning`, so interleaved
    /// deltas update separate rows instead of tearing down a shared block.
    fn on_worker_reasoning(&mut self, val: &serde_json::Value) {
        let content = val.get("content").and_then(|v| v.as_str()).unwrap_or("");
        if content.is_empty() {
            return;
        }
        let task_id = match val.get("task_id") {
            Some(serde_json::Value::Number(n)) => n.to_string(),
            Some(serde_json::Value::String(s)) => s.clone(),
            _ => return,
        };
        let worker_id = val
            .get("worker_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let need_init = match self.live_worker_reasoning.lock() {
            Ok(g) => !g.contains_key(&task_id),
            Err(_) => return,
        };
        if need_init {
            // A live top-level block assumes nothing prints below its body
            // rows (its extension path appends at the scrollback bottom) —
            // close it before this block prints tree rows.
            flush_live_reasoning(&self.live_reasoning);

            // Same stop-anim/erase-frame dance as `on_reasoning`: opening
            // the block prints scrollback rows.
            let had_ptw = if let Ok(mut guard) = self.post_tool_wave.lock() {
                if let Some((ptw_anim, _)) = guard.take() {
                    ptw_anim.finish();
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !had_ptw && !self.anim_cleared.load(Ordering::Relaxed) {
                stop_and_clear_animation(&self.stop_flag);
                self.anim_cleared.store(true, Ordering::Relaxed);
            }

            let fields: BTreeMap<String, serde_json::Value> = match val.as_object() {
                Some(obj) => obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                None => BTreeMap::new(),
            };
            let mut new_state = LiveReasoning {
                agent_id: worker_id.clone(),
                parent_agent_id: Some("coordinator".to_string()),
                task_id: Some(task_id.clone()),
                combined: String::new(),
                fields,
                started: false,
                body_line_num: 0,
                body_line_text: String::new(),
                open_row_line_num: 0,
                open_row_text_start: 0,
                is_worker: true,
            };
            let tree_shift = {
                let _term = lock_term();
                erase_input_frame();
                open_worker_reasoning_block(&mut new_state, &task_id, &worker_id)
            };
            // The new block's own rows carry post-gap numbers; shifting the
            // map before inserting it renumbers only the other tasks' rows.
            if let Some(shift) = tree_shift {
                self.apply_tree_shift(&shift);
            }
            let (wave_anim, wave_stop) = {
                let _term = lock_term();
                WaveAnimation::start(
                    "Thinking",
                    vec![],
                    self.input_buf.clone(),
                    Some(self.cancel.clone()),
                )
            };
            if let Ok(mut guard) = self.post_tool_wave.lock() {
                *guard = Some((wave_anim, wave_stop));
            }
            prepare_input_line(&self.input_buf, Some(&self.cancel));
            if let Ok(mut guard) = self.live_worker_reasoning.lock() {
                guard.insert(task_id.clone(), new_state);
            }
        }

        if let Ok(mut guard) = self.live_worker_reasoning.lock() {
            let Some(state) = guard.get_mut(&task_id) else {
                return;
            };
            let _term = lock_term();
            apply_reasoning_chunk(state, content);
            // Keep `ORCH_LAST_TOOL_LINES` in sync so the next tool's
            // connector upgrade redraws the body with the latest content.
            let body = worker_reasoning_body_for_terminal(&state.body_line_text);
            crate::ui::orchestrator::update_orch_last_tool_duration_text(&task_id, &body);
        }
    }
}

impl StreamHandler for ReplStreamHandler {
    // on_token / on_tool_start stay no-ops (trait defaults): text is
    // accumulated silently and the animation keeps running until a later
    // event needs to display.

    fn on_lifecycle_event(&mut self, event: &aura_events::run::SessionEvent) {
        if let Some(note) = session_notes::lifecycle_note(event, session_notes::NoteScope::Turn)
            && let Ok(mut notes) = self.run_notes.lock()
        {
            notes.push(note);
        }
    }

    fn on_session_gap(&mut self, resumed_at: u64) {
        if let Ok(mut notes) = self.run_notes.lock() {
            notes.push(session_notes::gap_note(resumed_at));
        }
    }

    fn on_tool_requested(
        &mut self,
        tool_id: &str,
        tool_name: &str,
        args: &BTreeMap<String, serde_json::Value>,
    ) {
        // Record args for later pairing with on_tool_complete
        if let Ok(mut map) = self.pending_args.lock() {
            map.insert(tool_id.to_string(), args.clone());
        }
        // Track Update grouping flag for the execution loop
        if tool_name == "Update" {
            self.in_update_group.store(true, Ordering::Relaxed);
        } else if tool_name != "Shell" || !self.in_update_group.load(Ordering::Relaxed) {
            // Non-Shell (or Shell outside Update) clears the flag
            if tool_name != "Shell" {
                self.in_update_group.store(false, Ordering::Relaxed);
            }
        }
    }

    fn on_tool_complete(
        &mut self,
        tool_id: &str,
        tool_name: &str,
        duration: std::time::Duration,
        result: Option<&str>,
    ) {
        flush_live_reasoning(&self.live_reasoning);
        // Stop animation: prefer ptw (later iterations), fall back
        // to initial animation (first iteration).
        let had_ptw = if let Ok(mut guard) = self.post_tool_wave.lock() {
            if let Some((ptw_anim, _)) = guard.take() {
                ptw_anim.finish();
                true
            } else {
                false
            }
        } else {
            false
        };
        if !had_ptw && !self.anim_cleared.load(Ordering::Relaxed) {
            stop_and_clear_animation(&self.stop_flag);
            self.anim_cleared.store(true, Ordering::Relaxed);
        }
        // Show server-side tool result
        {
            let _term = lock_term();
            erase_input_frame();
            let args = self
                .pending_args
                .lock()
                .ok()
                .and_then(|mut map| map.remove(tool_id))
                .unwrap_or_default();
            if is_expanded_output() {
                print_tool_call_expanded(tool_name, &args, duration, result);
            } else {
                crate::ui::prompt::print_tool_call_summary(tool_name, &args, Some(duration));
                println!();
            }
            if let Ok(mut events) = self.turn_events.lock() {
                events.push(DisplayEvent::ToolCall {
                    tool_name: tool_name.to_string(),
                    arguments: args,
                    duration,
                    result: result.map(|s| s.to_string()),
                });
            }
        }
        // Start "Thinking" animation to fill gap until next event
        let (wave_anim, wave_stop) = {
            let _term = lock_term();
            WaveAnimation::start(
                "Thinking",
                vec![],
                self.input_buf.clone(),
                Some(self.cancel.clone()),
            )
        };
        if let Ok(mut guard) = self.post_tool_wave.lock() {
            *guard = Some((wave_anim, wave_stop));
        }
        prepare_input_line(&self.input_buf, Some(&self.cancel));
    }

    fn on_tool_usage(&mut self, prompt_tokens: u64, completion_tokens: u64) {
        // Each tool-turn call re-sends the whole context, so its input+output
        // is the provider's exact figure for context size at that point.
        self.turn_context_peak = self
            .turn_context_peak
            .max(prompt_tokens + completion_tokens);
        set_mid_turn_context_estimate(self.turn_context_peak);
        update_status_bar();
    }

    fn on_usage(
        &mut self,
        prompt_tokens: u64,
        completion_tokens: u64,
        cache_usage: Option<(u64, u64)>,
    ) {
        set_status_bar_tokens(prompt_tokens, completion_tokens);
        if let Some((cache_read, _)) = cache_usage {
            crate::ui::status_bar::add_status_bar_cached_tokens(cache_read);
        }
        update_status_bar();
        if let Ok(mut events) = self.turn_events.lock() {
            events.push(DisplayEvent::Usage {
                prompt_tokens,
                completion_tokens,
                cache_read_input_tokens: cache_usage.map(|(read, _)| read),
                cache_creation_input_tokens: cache_usage.map(|(_, creation)| creation),
            });
        }
    }

    fn on_context_usage(
        &mut self,
        context_tokens: u64,
        response_tokens: u64,
        context_window: Option<u64>,
        agent_id: &str,
    ) {
        // Orchestration workers report their own sub-context; only the
        // conversation-level agent's occupancy belongs on the status bar, and
        // worker completion order is nondeterministic. The display event has
        // no agent id and a replay applies every entry to the meter, so only
        // the conversation agent's reading is recorded.
        if agent_id != CONVERSATION_AGENT_ID {
            return;
        }
        set_context_window_usage(context_tokens, response_tokens, context_window);
        update_status_bar();
        if let Ok(mut readings) = self.readings.lock() {
            readings.note_context_usage(context_tokens, response_tokens, context_window);
        }
        if let Ok(mut events) = self.turn_events.lock() {
            events.push(DisplayEvent::ContextUsage {
                context_tokens,
                response_tokens,
                context_window,
            });
        }
    }

    fn on_reasoning(
        &mut self,
        content: &str,
        agent_id: &str,
        fields: &BTreeMap<String, serde_json::Value>,
    ) {
        if content.is_empty() {
            return;
        }

        let parent_agent_id = fields
            .get("parent_agent_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        // Worker deltas (parent_agent_id set) are rendered per-task from
        // `aura.orchestrator.worker_reasoning`, which precedes this mirror
        // on the wire and carries the task_id that demultiplexes concurrent
        // workers. Drop the mirror so each delta renders once. A server
        // that emits only the mirror never sets the flag, and the legacy
        // single-block path below still renders its worker reasoning.
        if parent_agent_id.is_some() && self.worker_reasoning_seen.load(Ordering::Relaxed) {
            return;
        }

        // Switching agents closes the previous block.
        let agent_changed = match self.live_reasoning.lock() {
            Ok(g) => g.as_ref().is_some_and(|s| s.agent_id != agent_id),
            Err(_) => false,
        };
        if agent_changed {
            flush_live_reasoning(&self.live_reasoning);
        }

        // Initialize the live block on the first chunk.
        let need_init = match self.live_reasoning.lock() {
            Ok(g) => g.is_none(),
            Err(_) => return,
        };
        if need_init {
            let is_worker = parent_agent_id.is_some();
            let task_id = if is_worker {
                self.orch_state.lock().ok().and_then(|os| {
                    os.tasks
                        .iter()
                        .find(|(_, info)| info.worker_id == agent_id)
                        .map(|(tid, _)| tid.clone())
                })
            } else {
                None
            };
            // No matching task means we can't insert
            // into the tree — fall back to top-level
            // rendering so the reasoning isn't lost.
            let effective_worker = is_worker && task_id.is_some();

            // Stop the running animation and erase
            // the input frame BEFORE printing any
            // new scrollback rows — both top-level
            // (`open_top_level_reasoning_block`) and
            // worker (`open_worker_reasoning_block`
            // → `register_orch_reasoning_in_tree`)
            // emit `println!` rows. If we skip this,
            // the println lands at the InputLine
            // and the old anim/frame rows above are
            // left stale in scrollback (the doubled
            // "● Thinking" + duplicate body bug).
            let had_ptw = if let Ok(mut guard) = self.post_tool_wave.lock() {
                if let Some((ptw_anim, _)) = guard.take() {
                    ptw_anim.finish();
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !had_ptw && !self.anim_cleared.load(Ordering::Relaxed) {
                stop_and_clear_animation(&self.stop_flag);
                self.anim_cleared.store(true, Ordering::Relaxed);
            }

            let mut new_state = LiveReasoning {
                agent_id: agent_id.to_string(),
                parent_agent_id: parent_agent_id.clone(),
                task_id: task_id.clone(),
                combined: String::new(),
                fields: fields.clone(),
                started: false,
                body_line_num: 0,
                body_line_text: String::new(),
                open_row_line_num: 0,
                open_row_text_start: 0,
                is_worker: effective_worker,
            };
            let tree_shift = {
                let _term = lock_term();
                erase_input_frame();
                if effective_worker {
                    let tid = task_id.as_deref().unwrap_or("");
                    open_worker_reasoning_block(&mut new_state, tid, agent_id)
                } else {
                    open_top_level_reasoning_block(&mut new_state, agent_id);
                    None
                }
            };
            if let Some(shift) = tree_shift {
                self.apply_tree_shift(&shift);
            }
            // Restart the Thinking spinner so it
            // stays visible while reasoning chunks
            // stream in. `WaveAnimation::start`
            // prints the anim overlay BELOW the
            // body row, so the `MoveUp(3)` tick and
            // the `(total_sb + 3) - body_line_num`
            // in-place body rewrite both target
            // rows below the body — body is safe.
            let (wave_anim, wave_stop) = {
                let _term = lock_term();
                WaveAnimation::start(
                    "Thinking",
                    vec![],
                    self.input_buf.clone(),
                    Some(self.cancel.clone()),
                )
            };
            if let Ok(mut guard) = self.post_tool_wave.lock() {
                *guard = Some((wave_anim, wave_stop));
            }
            prepare_input_line(&self.input_buf, Some(&self.cancel));
            if let Ok(mut guard) = self.live_reasoning.lock() {
                *guard = Some(new_state);
            }
        }

        // For top-level reasoning, decide whether this chunk completes a
        // row BEFORE we update state: printing the completed rows halts and
        // restarts the animation, which needs the live_reasoning lock free.
        let completes_rows = self.live_reasoning.lock().is_ok_and(|guard| {
            guard.as_ref().is_some_and(|state| {
                if state.is_worker {
                    return false;
                }
                let mut text = state.body_line_text.clone();
                text.push_str(content);
                let (rows, _) =
                    rows_from_open_row(&text, state.open_row_text_start, reasoning_row_width());
                rows.len() > 1
            })
        });

        if completes_rows {
            // Halt anim, print the completed rows and the open row below
            // them in scrollback, restart anim. Same halt-restart shape as
            // `tool_call_started`; the spinner pauses only for the print.
            let had_ptw = if let Ok(mut guard) = self.post_tool_wave.lock() {
                if let Some((ptw_anim, _)) = guard.take() {
                    ptw_anim.finish();
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !had_ptw && !self.anim_cleared.load(Ordering::Relaxed) {
                stop_and_clear_animation(&self.stop_flag);
                self.anim_cleared.store(true, Ordering::Relaxed);
            }
            if let Ok(mut guard) = self.live_reasoning.lock()
                && let Some(state) = guard.as_mut()
            {
                let _term = lock_term();
                erase_input_frame();
                state.combined.push_str(content);
                state.body_line_text.push_str(content);
                print_reasoning_rows_from_open_row(state);
            }
            let (wave_anim, wave_stop) = {
                let _term = lock_term();
                WaveAnimation::start(
                    "Thinking",
                    vec![],
                    self.input_buf.clone(),
                    Some(self.cancel.clone()),
                )
            };
            if let Ok(mut guard) = self.post_tool_wave.lock() {
                *guard = Some((wave_anim, wave_stop));
            }
            prepare_input_line(&self.input_buf, Some(&self.cancel));
            return;
        }

        if let Ok(mut guard) = self.live_reasoning.lock() {
            let Some(state) = guard.as_mut() else {
                return;
            };
            let _term = lock_term();
            apply_reasoning_chunk(state, content);
            if state.is_worker {
                // Keep `ORCH_LAST_TOOL_LINES` in sync
                // so the next tool's upgrade redraws
                // the body with the latest content.
                if let Some(tid) = state.task_id.clone() {
                    let body = worker_reasoning_body_for_terminal(&state.body_line_text);
                    crate::ui::orchestrator::update_orch_last_tool_duration_text(&tid, &body);
                }
            }
        }
    }

    fn on_raw_event(&mut self, event_name: &str, event_data: &str) {
        push_sse_event(event_name, event_data);
        if event_name == event_names::TOOL_START
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(event_data)
            && let Some(tool_id) = val.get("tool_id").and_then(|v| v.as_str())
            && let Some(token) = val.get("progress_token")
            && !token.is_null()
        {
            crate::ui::prompt::record_tool_progress_token(tool_id, &token.to_string());
        }
    }

    fn on_orchestrator_event(&mut self, event_name: &str, val: &serde_json::Value) {
        record_session_event(event_name, val);
        if let Ok(mut readings) = self.readings.lock() {
            readings.note_event(event_name, val);
        }
        if event_name == event_names::SESSION_INFO {
            self.session_info_seen.store(true, Ordering::Relaxed);
            update_status_bar();
            return;
        }

        // Per-turn MCP connection status. Surfaced three ways:
        //  1. The `mcp` status line segment (connected/total tally).
        //  2. Persistent status notices below the status line, rendered when
        //     this turn's frame is redrawn at turn end (data-only).
        //  3. Immediately in the scrollback, so the user can react — e.g. stop
        //     a doomed run — without waiting for the turn to finish.
        if event_name == event_names::MCP_STATUS {
            let notices = crate::api::mcp_status::notices_from_event(val);
            if notices.is_empty() {
                return;
            }

            // (2) Persistent status section.
            for notice in &notices {
                // Prefixes are padded so message text aligns
                // ("error:   " / "warning: ").
                let (style, line) = match notice {
                    McpNotice::Error(message) => (AuraStyle::Error, format!("error:   {message}")),
                    McpNotice::Warning(message) => {
                        (AuraStyle::Warning, format!("warning: {message}"))
                    }
                };
                crate::ui::prompt::add_turn_notice(style, line);
            }

            // (3) Immediate scrollback line(s). Mirror the on_tool_complete
            // dance: stop the spinner, print above the frame, then restart
            // "Thinking" so feedback continues until the next event/response.
            let had_ptw = if let Ok(mut guard) = self.post_tool_wave.lock() {
                guard.take().map(|(a, _)| a.finish()).is_some()
            } else {
                false
            };
            if !had_ptw && !self.anim_cleared.load(Ordering::Relaxed) {
                stop_and_clear_animation(&self.stop_flag);
                self.anim_cleared.store(true, Ordering::Relaxed);
            }
            {
                let _term = lock_term();
                erase_input_frame();
                for notice in &notices {
                    let (style, label, message) = match notice {
                        McpNotice::Error(message) => (AuraStyle::Error, "Error", message),
                        McpNotice::Warning(message) => (AuraStyle::Warning, "Warning", message),
                    };
                    // Theme the whole line, not just the marker/label.
                    let line = format!("⏺ {label} - {message}");
                    println!("{}", line.themed(style));
                    crate::ui::prompt::increment_orch_scrollback();
                }
                println!();
                crate::ui::prompt::increment_orch_scrollback();
            }
            let (wave_anim, wave_stop) = {
                let _term = lock_term();
                WaveAnimation::start(
                    "Thinking",
                    vec![],
                    self.input_buf.clone(),
                    Some(self.cancel.clone()),
                )
            };
            if let Ok(mut guard) = self.post_tool_wave.lock() {
                *guard = Some((wave_anim, wave_stop));
            }
            prepare_input_line(&self.input_buf, Some(&self.cancel));
            return;
        }

        // Handle aura.progress — prefer to attach the
        // message to the active orchestrator tool whose
        // progress_token matches; fall back to the
        // global "Thinking" sub-line when there's no
        // active tool to attach it to (single-agent
        // mode, or progress for a tool we never saw a
        // tool_start for).
        //
        // These transient events (progress, worker_phase,
        // non-orchestrator-prefixed) update
        // the spinner sub-line or task header in-place —
        // they don't add to scrollback, so they must NOT
        // flush the live reasoning block. Flushing here
        // would slice multi-chunk reasoning into multiple
        // `● Reasoning - <agent>` blocks every time a
        // worker phase changes.
        if event_name == event_names::PROGRESS {
            if let Some(message) = val.get("message").and_then(|v| v.as_str()) {
                let token = val.get("progress_token").map(|t| t.to_string());
                let attached = token
                    .as_deref()
                    .map(|t| crate::ui::prompt::set_orch_tool_progress_by_token(t, message))
                    .unwrap_or(false);
                if !attached {
                    crate::ui::prompt::set_agent_reasoning(message);
                }
            }
            return;
        }

        // Reflect the worker's current phase
        // (`Planning`/`Executing`/`Analyzing`) in the
        // task header. Overwrites in-place; the
        // task_completed handler later replaces this
        // with `done`.
        if event_name == event_names::WORKER_PHASE {
            let task_id = val.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
            let phase = val.get("phase").and_then(|v| v.as_str()).unwrap_or("");
            if task_id.is_empty() || phase.is_empty() {
                return;
            }
            let mut chars = phase.chars();
            let phase_label: String = match chars.next() {
                Some(c) => c.to_uppercase().chain(chars).collect(),
                None => return,
            };
            let header_info = if let Ok(os) = self.orch_state.lock() {
                os.tasks
                    .get(task_id)
                    .map(|t| (t.header_line_num, t.worker_id.clone()))
            } else {
                None
            };
            if let Some((header_line, worker_id)) = header_info {
                crate::ui::prompt::overwrite_orch_task_header(
                    header_line,
                    task_id,
                    &worker_id,
                    &phase_label,
                );
            }
            return;
        }

        // Scratchpad savings ride in on the base `aura.scratchpad_usage`
        // event (not orchestrator-namespaced), so handle it here, before the
        // orchestrator-prefix guard below. Accumulate into the status bar and
        // record a DisplayEvent for history replay.
        if event_name == event_names::SCRATCHPAD_USAGE {
            let tokens_intercepted = val
                .get("tokens_intercepted")
                .or_else(|| val.get("data").and_then(|d| d.get("tokens_intercepted")))
                .and_then(|f| f.as_u64())
                .unwrap_or(0);
            let tokens_extracted = val
                .get("tokens_extracted")
                .or_else(|| val.get("data").and_then(|d| d.get("tokens_extracted")))
                .and_then(|f| f.as_u64())
                .unwrap_or(0);
            crate::ui::prompt::add_scratchpad_usage(tokens_intercepted, tokens_extracted);
            update_status_bar_unlocked();
            push_display_event(DisplayEvent::OrchestratorScratchpadSavings {
                tokens_intercepted,
                tokens_extracted,
            });
            return;
        }

        // Everything below acts only on `aura.orchestrator.*` events; bail
        // out for anything else (e.g. session_info).
        if !event_name.starts_with("aura.orchestrator.") {
            return;
        }
        crate::ui::prompt::mark_orchestrated();
        if let Ok(mut readings) = self.readings.lock() {
            readings.note_orchestrated();
        }

        // Worker reasoning deltas carry the `task_id` that demultiplexes
        // concurrent same-wave workers, so orchestrated runs render from
        // this event (each task streams into its own tree row) and
        // `on_reasoning` drops the per-delta `aura.reasoning` mirror the
        // server emits right after it. Handled above the frame machinery:
        // chunks after a block's first are in-place row rewrites that must
        // not disturb the input frame.
        if event_name == event_names::WORKER_REASONING {
            self.worker_reasoning_seen.store(true, Ordering::Relaxed);
            self.on_worker_reasoning(val);
            return;
        }

        // Non-printable orch subs (synthesizing and any
        // future no-print subs) need their side effects but
        // must NOT disturb the input frame mid-reasoning.
        // Handle them inline and bail out before the
        // `erase_input_frame` machinery runs.
        if !orch_event_prints_scrollback(event_name) {
            if event_name == event_names::SYNTHESIZING {
                crate::ui::prompt::clear_agent_reasoning();
                push_display_event(DisplayEvent::OrchestratorSynthesizing);
            }
            return;
        }

        // Past this point: event_name is in
        // `orch_event_prints_scrollback`, so close the
        // live reasoning block before the event lands.
        // The block's trailing blank (committed in
        // `open_top_level_reasoning_block`) is the
        // separator — no extra println needed here.
        let _ = flush_live_reasoning(&self.live_reasoning);

        // Stop current animation
        let had_ptw = if let Ok(mut guard) = self.post_tool_wave.lock() {
            if let Some((ptw_anim, _)) = guard.take() {
                ptw_anim.finish();
                true
            } else {
                false
            }
        } else {
            false
        };
        if !had_ptw && !self.anim_cleared.load(Ordering::Relaxed) {
            stop_and_clear_animation(&self.stop_flag);
            self.anim_cleared.store(true, Ordering::Relaxed);
        }
        {
            let _term = lock_term();
            erase_input_frame();

            // Emit a deferred blank line from a previous
            // tool_call_completed — but only if this event
            // isn't another tool starting directly after.
            if self.needs_blank.swap(false, Ordering::Relaxed)
                && event_name != event_names::TOOL_CALL_STARTED
            {
                println!();
                crate::ui::prompt::increment_orch_scrollback();
            }

            // Helpers
            let get_str = |v: &serde_json::Value, field: &str| -> String {
                let f = v
                    .get(field)
                    .or_else(|| v.get("data").and_then(|d| d.get(field)));
                match f {
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(serde_json::Value::Number(n)) => n.to_string(),
                    Some(serde_json::Value::Bool(b)) => b.to_string(),
                    _ => String::new(),
                }
            };
            let get_u64 = |v: &serde_json::Value, field: &str| -> u64 {
                v.get(field)
                    .or_else(|| v.get("data").and_then(|d| d.get(field)))
                    .and_then(|f| f.as_u64())
                    .unwrap_or(0)
            };
            let fields: BTreeMap<String, serde_json::Value> = match val.as_object() {
                Some(obj) => obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                None => BTreeMap::new(),
            };
            let parse_args =
                |v: &serde_json::Value| -> Option<serde_json::Map<String, serde_json::Value>> {
                    v.get("arguments")
                        .or_else(|| v.get("data").and_then(|d| d.get("arguments")))
                        .and_then(|a| match a {
                            serde_json::Value::Object(obj) => Some(obj.clone()),
                            serde_json::Value::String(s) => serde_json::from_str(s).ok(),
                            _ => None,
                        })
                };

            // Per-orchestrator-entity bullet color. Keyed by task_id
            // (or `__orchestrator__` for coordinator-level events:
            // plan_created, synthesizing, iteration_complete).
            // Resolved through the active theme — switching themes
            // repaints automatically; no colors are persisted.
            let event_task_id = get_str(val, "task_id");
            let color_key: String = if !event_task_id.is_empty() {
                event_task_id.clone()
            } else {
                "__orchestrator__".to_string()
            };
            let bullet_color = task_color_for(&color_key);

            match event_name {
                event_names::PLAN_CREATED => {
                    let goal = get_str(val, "goal");
                    // New plan resets reasoning
                    crate::ui::prompt::clear_agent_reasoning();
                    println!(
                        "{} {}",
                        "●"
                            .with(bullet_color)
                            .attribute(crossterm::style::Attribute::Bold),
                        format!("Plan - {goal}").attribute(crossterm::style::Attribute::Bold),
                    );
                    crate::ui::prompt::increment_orch_scrollback();
                    if is_expanded_output() {
                        // Count lines that print_fields_tree will emit
                        let field_lines = fields
                            .values()
                            .map(|v| {
                                if let serde_json::Value::Object(obj) = v {
                                    1 + obj.len()
                                } else {
                                    1
                                }
                            })
                            .sum::<usize>();
                        print_fields_tree(&fields);
                        for _ in 0..field_lines {
                            crate::ui::prompt::increment_orch_scrollback();
                        }
                    }
                    println!();
                    crate::ui::prompt::increment_orch_scrollback();
                    push_display_event(DisplayEvent::OrchestratorPlanCreated { goal, fields });
                }
                event_names::TASK_STARTED => {
                    let worker_id = get_str(val, "worker_id");
                    let task_id = get_str(val, "task_id");
                    let description = get_str(val, "description");
                    // Bullet color resolved per-task at render time —
                    // `task_color_for(&task_id)` returns the color the
                    // generic block (above) already computed via
                    // `bullet_color`, so reuse that directly.
                    crate::ui::prompt::set_agent_reasoning(&description);
                    let header_line = crate::ui::prompt::current_orch_scrollback();
                    println!(
                        "{} {} {} {}",
                        "●"
                            .with(bullet_color)
                            .attribute(crossterm::style::Attribute::Bold),
                        format!("Task {task_id}").attribute(crossterm::style::Attribute::Bold),
                        "-".themed(AuraStyle::Muted),
                        format!("Worker: {worker_id}").themed(AuraStyle::Muted),
                    );
                    crate::ui::prompt::increment_orch_scrollback();
                    // No blank line – tool calls follow directly
                    crate::ui::orchestrator::note_orch_task_tree_end(&task_id);
                    if let Ok(mut os) = self.orch_state.lock() {
                        os.tasks.insert(
                            task_id.clone(),
                            OrchTaskInfo {
                                header_line_num: header_line,
                                worker_id: worker_id.clone(),
                                tools: Vec::new(),
                            },
                        );
                    }
                    push_display_event(DisplayEvent::OrchestratorTaskStarted {
                        worker_id,
                        task_id,
                        description,
                        fields,
                    });
                }
                event_names::TOOL_CALL_STARTED => {
                    let tool_name = get_str(val, "tool_name");
                    let tool_initiator_id = get_str(val, "tool_initiator_id");
                    let tool_call_id = get_str(val, "tool_call_id");
                    let task_id_str = get_str(val, "task_id");
                    // This task's reasoning stretch is over — close its live
                    // block (other tasks' blocks keep streaming) so the
                    // DisplayEvent lands before the tool's in replay order.
                    flush_worker_reasoning_for_task(&self.live_worker_reasoning, &task_id_str);
                    let display_name = snake_to_pascal_case(&tool_name);
                    let args_obj = parse_args(val);
                    let args_summary = args_obj.as_ref()
                                            .map(|obj| {
                                                obj.iter()
                                                    .filter(|(k, v)| {
                                                        !k.starts_with('_')
                                                            && !matches!(v, serde_json::Value::Null)
                                                            && !matches!(v, serde_json::Value::String(s) if s.is_empty() || s == "null")
                                                    })
                                                    .take(3)
                                                    .map(|(k, v)| {
                                                        let val_str = match v {
                                                            serde_json::Value::String(s) => {
                                                                if s.chars().count() > 20 {
                                                                    let prefix: String = s.chars().take(17).collect();
                                                                    format!("\"{prefix}...\"")
                                                                } else {
                                                                    format!("\"{s}\"")
                                                                }
                                                            }
                                                            other => {
                                                                let s = other.to_string();
                                                                if s.chars().count() > 20 {
                                                                    let prefix: String = s.chars().take(17).collect();
                                                                    format!("{prefix}...")
                                                                } else {
                                                                    s
                                                                }
                                                            }
                                                        };
                                                        format!("{k}: {val_str}")
                                                    })
                                                    .collect::<Vec<_>>()
                                                    .join(", ")
                                            })
                                            .unwrap_or_default();
                    let reasoning = args_obj
                        .as_ref()
                        .and_then(|obj| obj.get("_aura_reasoning").and_then(|v| v.as_str()));
                    // Set reasoning in the Thinking animation sub-line
                    if let Some(text) = reasoning {
                        crate::ui::prompt::set_agent_reasoning(text);
                    }
                    // Print tool line indented under the task with live duration
                    let tool_display = format!("{display_name}({args_summary})");
                    // Use tool_call_id as primary key, fall back to tool_initiator_id
                    let match_id = if !tool_call_id.is_empty() {
                        &tool_call_id
                    } else {
                        &tool_initiator_id
                    };
                    // Coordinator-owned calls carry the conversation's id as
                    // their worker and belong to no task: render at the top
                    // level, outside any task tree.
                    if get_str(val, "worker_id") == CONVERSATION_AGENT_ID {
                        crate::ui::orchestrator::register_orch_top_level_tool(
                            match_id,
                            &tool_display,
                            std::time::Instant::now(),
                            &fields,
                        );
                    } else {
                        let tree_shift = crate::ui::prompt::register_orch_tool(
                            match_id,
                            &task_id_str,
                            &tool_display,
                            std::time::Instant::now(),
                            &fields,
                        );
                        if let Some(shift) = tree_shift {
                            self.apply_tree_shift(&shift);
                        }
                    }
                    // Track tool under its task
                    if let Ok(mut os) = self.orch_state.lock() {
                        if let Some(task) = os.tasks.get_mut(&task_id_str) {
                            task.tools.push(tool_display);
                        } else if let Some(task) = os.tasks.get_mut(&tool_initiator_id) {
                            task.tools.push(tool_display);
                        }
                    }
                    push_display_event(DisplayEvent::OrchestratorToolCallStarted {
                        tool_name,
                        tool_initiator_id,
                        fields,
                    });
                }
                event_names::TOOL_CALL_COMPLETED => {
                    let tool_name = get_str(val, "tool_name");
                    let tool_initiator_id = get_str(val, "tool_initiator_id");
                    let tool_call_id = get_str(val, "tool_call_id");
                    let duration_ms_val = val
                        .get("duration_ms")
                        .or_else(|| val.get("data").and_then(|d| d.get("duration_ms")))
                        .and_then(|v| v.as_u64());
                    let result_text = val
                        .get("result")
                        .or_else(|| val.get("data").and_then(|d| d.get("result")))
                        .and_then(|v| v.as_str());
                    // Use tool_call_id as primary key, fall back to tool_initiator_id
                    let match_id = if !tool_call_id.is_empty() {
                        &tool_call_id
                    } else {
                        &tool_initiator_id
                    };
                    // Finalize tool display (solid color + completed duration + live result lines in /expand)
                    crate::ui::prompt::finalize_orch_tool(match_id, duration_ms_val, result_text);
                    self.needs_blank.store(true, Ordering::Relaxed);
                    push_display_event(DisplayEvent::OrchestratorToolCallCompleted {
                        tool_name,
                        tool_initiator_id,
                        duration_ms: duration_ms_val,
                        fields,
                    });
                }
                event_names::TASK_COMPLETED => {
                    let worker_id = get_str(val, "worker_id");
                    let task_id = get_str(val, "task_id");
                    let result = get_str(val, "result");
                    flush_worker_reasoning_for_task(&self.live_worker_reasoning, &task_id);
                    // Look up task info and overwrite the header line in-place
                    let task_info = if let Ok(mut os) = self.orch_state.lock() {
                        os.tasks.remove(&task_id)
                    } else {
                        None
                    };
                    if let Some(info) = &task_info {
                        overwrite_orch_task_header_unlocked(
                            info.header_line_num,
                            &task_id,
                            &worker_id,
                            "done",
                        );
                    }
                    crate::ui::prompt::clear_orch_task_tools(&task_id);
                    // Blank line to separate from next task
                    println!();
                    crate::ui::prompt::increment_orch_scrollback();
                    push_display_event(DisplayEvent::OrchestratorTaskCompleted {
                        worker_id,
                        task_id,
                        result,
                        fields,
                    });
                }
                // `synthesizing` / `scratchpad_usage` /
                // `worker_reasoning` are handled above
                // the frame machinery so they don't
                // disturb in-flight reasoning blocks.
                event_names::ITERATION_COMPLETE => {
                    let iteration = get_u64(val, "iteration");
                    // Phase timings. LLM-thinking time ≈ execution - tools.
                    // Durations are humanized (1.5s, 34.0s) to match the rest
                    // of the orchestrator timing display.
                    use crate::ui::orchestrator::format_orch_duration_ms;
                    let planning = format_orch_duration_ms(get_u64(val, "planning_ms"));
                    let execution = format_orch_duration_ms(get_u64(val, "execution_ms"));
                    let task_compute = format_orch_duration_ms(get_u64(val, "task_compute_ms"));
                    let tool = format_orch_duration_ms(get_u64(val, "tool_ms"));
                    let timing_line = format!(
                        "planning {planning} · execution {execution} \
                         (tools {tool}, compute {task_compute})"
                    );
                    let expanded = is_expanded_output();
                    let has_fields = expanded && !fields.is_empty();
                    // `will_replan == false` marks the terminal iteration — the one
                    // immediately followed by the final-answer bullet, which is the
                    // only transition where the frame-collapse clobber below bites.
                    let will_replan = val
                        .get("will_replan")
                        .or_else(|| val.get("data").and_then(|d| d.get("will_replan")))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    crate::ui::prompt::clear_agent_reasoning();
                    println!(
                        "{} {}",
                        "●"
                            .with(bullet_color)
                            .attribute(crossterm::style::Attribute::Bold),
                        "Iteration complete".attribute(crossterm::style::Attribute::Bold),
                    );
                    crate::ui::prompt::increment_orch_scrollback();
                    // Timing is printed before iteration so that, if the clobber
                    // below over-reaches, the more valuable timing data is the last
                    // thing to be lost.
                    println!(
                        "{} timing: {}",
                        "├─".themed(AuraStyle::Connector),
                        timing_line.as_str().themed(AuraStyle::Muted),
                    );
                    // The timing line can be long; count its wrapped rows so later
                    // frame cursor math stays aligned (unstyled text drives the
                    // width calc, no ANSI escapes).
                    crate::ui::prompt::increment_orch_scrollback_wrapped(&format!(
                        "├─ timing: {timing_line}"
                    ));
                    let iteration_connector = if has_fields { "├─" } else { "└─" };
                    println!(
                        "{} iteration: {}",
                        iteration_connector.themed(AuraStyle::Connector),
                        iteration.to_string().as_str().themed(AuraStyle::Muted),
                    );
                    crate::ui::prompt::increment_orch_scrollback();
                    if has_fields {
                        let field_lines = fields
                            .values()
                            .map(|v| {
                                if let serde_json::Value::Object(obj) = v {
                                    1 + obj.len()
                                } else {
                                    1
                                }
                            })
                            .sum::<usize>();
                        print_fields_tree(&fields);
                        for _ in 0..field_lines {
                            crate::ui::prompt::increment_orch_scrollback();
                        }
                    }
                    println!();
                    crate::ui::prompt::increment_orch_scrollback();
                    // On the terminal iteration the final-answer bullet is drawn by
                    // the input-frame collapse, whose cursor math rebuilds the frame
                    // ~2 rows too high in some terminals and paints over the last
                    // scrollback rows (eating the iteration line + the blank above).
                    // Emit a second sacrificial blank so the over-eat consumes only
                    // blanks and both summary lines survive. Live-only; `/expand`
                    // repaints from the display event with a single blank.
                    if !will_replan {
                        println!();
                        crate::ui::prompt::increment_orch_scrollback();
                    }
                    push_display_event(DisplayEvent::OrchestratorIterationComplete {
                        iteration,
                        timing_line,
                        fields,
                    });
                }
                _ => {}
            }
        } // drop _term lock

        // Restart animation
        let anim_label = if event_name == event_names::SYNTHESIZING {
            "Synthesizing"
        } else {
            "Thinking"
        };
        let (wave_anim, wave_stop) = {
            let _term = lock_term();
            WaveAnimation::start(
                anim_label,
                vec![],
                self.input_buf.clone(),
                Some(self.cancel.clone()),
            )
        };
        if let Ok(mut guard) = self.post_tool_wave.lock() {
            *guard = Some((wave_anim, wave_stop));
        }
        prepare_input_line(&self.input_buf, Some(&self.cancel));
    }

    fn on_approval_requested(&mut self, requested: &aura_events::ApprovalRequested) {
        crate::ui::terminal_status::approval_pending(&requested.decision_id);
        flush_live_reasoning(&self.live_reasoning);
        flush_all_worker_reasoning(&self.live_worker_reasoning);

        // Stop animation — same dance as on_approval_pending / on_approval_completed.
        let had_ptw = if let Ok(mut guard) = self.post_tool_wave.lock() {
            guard.take().map(|(a, _)| a.finish()).is_some()
        } else {
            false
        };
        if !had_ptw && !self.anim_cleared.load(Ordering::Relaxed) {
            stop_and_clear_animation(&self.stop_flag);
            self.anim_cleared.store(true, Ordering::Relaxed);
        }

        {
            let _term = lock_term();
            erase_input_frame();

            let line = approval_requested_line(requested);
            println!("{}", line.themed(AuraStyle::Warning));
            crate::ui::prompt::increment_orch_scrollback();
            println!();
            crate::ui::prompt::increment_orch_scrollback();
        }

        // Park with an "Awaiting approval" animation until the decision lands.
        let (wave_anim, wave_stop) = {
            let _term = lock_term();
            WaveAnimation::start(
                "Awaiting approval",
                vec![],
                self.input_buf.clone(),
                Some(self.cancel.clone()),
            )
        };
        if let Ok(mut guard) = self.post_tool_wave.lock() {
            *guard = Some((wave_anim, wave_stop));
        }
        prepare_input_line(&self.input_buf, Some(&self.cancel));
    }

    fn on_approval_pending(&mut self, pending: &aura_events::ApprovalPending) {
        crate::ui::terminal_status::approval_pending(&pending.decision_id);

        // Determine resolution path: HTTP poster (web-server mode) or
        // in-process registry (standalone mode).
        let has_poster = self.approval_poster.is_some();
        #[cfg(feature = "standalone-cli")]
        let has_registry = self.pending_approvals.is_some();
        #[cfg(not(feature = "standalone-cli"))]
        let has_registry = false;

        // A reader that does not answer the run's approvals leaves them to
        // the session's claimant. The request line and the "Awaiting
        // approval" wave already show the call waits, and the outcome is
        // drawn when it lands. The wave has to keep running until then, since
        // only an animation reads the keys that leave the run.
        if !has_poster && !has_registry {
            return;
        }
        // An approval read from a run's start may have been answered or
        // expired since. Its outcome is drawn when the read reaches it.
        if let Some(approvals) = &self.live_run_approvals {
            let is_waiting = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current()
                    .block_on(approvals.is_waiting_on(&pending.decision_id))
            });
            if !is_waiting {
                return;
            }
        }

        flush_live_reasoning(&self.live_reasoning);
        flush_all_worker_reasoning(&self.live_worker_reasoning);

        // Stop animation — same dance as on_tool_complete / on_orchestrator_event.
        let had_ptw = if let Ok(mut guard) = self.post_tool_wave.lock() {
            guard.take().map(|(a, _)| a.finish()).is_some()
        } else {
            false
        };
        if !had_ptw && !self.anim_cleared.load(Ordering::Relaxed) {
            stop_and_clear_animation(&self.stop_flag);
            self.anim_cleared.store(true, Ordering::Relaxed);
        }

        // Render the prompt and read the human's decision.
        let decision_id = pending.decision_id.clone();
        let response = {
            // The keys are taken first, since a drain going on may wait on
            // the terminal before it lets go of them.
            let _stdin_reads = crate::ui::state::lock_stdin_reads();
            let _term = lock_term();
            erase_input_frame();

            // Prompt header
            println!(
                "{}  {}",
                "⏺ Approval required".themed(AuraStyle::Warning),
                format!("(expires {})", pending.expires_at).themed(AuraStyle::Muted),
            );
            crate::ui::prompt::increment_orch_scrollback();

            // Tool name + arguments
            println!(
                "  {} {}",
                "Tool:".themed(AuraStyle::Muted),
                pending.tool_name.clone().themed(AuraStyle::Primary),
            );
            crate::ui::prompt::increment_orch_scrollback();

            let args_str = serde_json::to_string_pretty(&pending.arguments)
                .unwrap_or_else(|_| pending.arguments.to_string());
            println!("  {}", "Arguments:".themed(AuraStyle::Muted));
            crate::ui::prompt::increment_orch_scrollback();
            for line in args_str.lines() {
                println!("    {line}");
                crate::ui::prompt::increment_orch_scrollback();
            }

            // Read y/n
            eprint!("  {} ", "Approve? [y]es / [n]o".themed(AuraStyle::Warning),);
            let _ = io::stderr().flush();
            let choice = crate::permissions::read_single_key(&['y', 'n']);

            let _ = crossterm::execute!(
                io::stderr(),
                crossterm::cursor::MoveToColumn(0),
                crossterm::terminal::Clear(crossterm::terminal::ClearType::CurrentLine),
            );

            match choice {
                'y' => {
                    eprintln!("  {}", "✓ Approved".themed(AuraStyle::Success),);
                    crate::api::approval::ApprovalResponse::Approved
                }
                'n' => {
                    // Optional reason — need canonical+echo mode for
                    // line-buffered input (the REPL runs non-canonical
                    // no-echo for rustyline).
                    eprint!(
                        "  {} ",
                        "Reason (optional, Enter to skip):".themed(AuraStyle::Muted),
                    );
                    let _ = io::stderr().flush();
                    let reason = crate::permissions::read_line_with_echo();
                    let reason = reason.trim();
                    let reason = if reason.is_empty() {
                        None
                    } else {
                        Some(reason.to_string())
                    };

                    let _ = crossterm::execute!(
                        io::stderr(),
                        crossterm::cursor::MoveToColumn(0),
                        crossterm::terminal::Clear(crossterm::terminal::ClearType::CurrentLine),
                    );
                    eprintln!(
                        "  {} {}",
                        "✗ Denied".themed(AuraStyle::Error),
                        reason
                            .as_ref()
                            .map(|r| format!("— {r}"))
                            .unwrap_or_default()
                            .themed(AuraStyle::Muted),
                    );
                    crate::api::approval::ApprovalResponse::Denied { reason }
                }
                _ => unreachable!("read_single_key only returns valid chars"),
            }
        };

        // Resolve the approval: in-process registry (standalone) or HTTP POST
        // (web-server mode). Both paths post the decision fire-and-forget from
        // a spawned task.
        #[cfg(feature = "standalone-cli")]
        let resolved_locally = if let Some(ref registry) = self.pending_approvals {
            let decision = match &response {
                crate::api::approval::ApprovalResponse::Approved => {
                    aura::hitl::ApprovalDecision::Approved
                }
                crate::api::approval::ApprovalResponse::Denied { reason } => {
                    aura::hitl::ApprovalDecision::Denied {
                        reason: reason.clone(),
                    }
                }
            };
            match aura::hitl::DecisionId::parse(&decision_id) {
                Ok(id) => {
                    let registry = registry.clone();
                    // Instrument so the resolve's store/bus events stay
                    // parented to the stream's trace.
                    let resolve = tracing::Instrument::instrument(
                        async move {
                            if let Err(aura::hitl::ResolveError::NotFound) =
                                registry.resolve(&id, decision).await
                            {
                                eprintln!(
                                    "warning: approval decision was not found \
                                     (it may have already expired or been cancelled)."
                                );
                            }
                        },
                        tracing::Span::current(),
                    );
                    tokio::spawn(resolve);
                }
                Err(e) => {
                    eprintln!("error: invalid decision id '{decision_id}': {e}");
                    self.cancel.store(true, Ordering::Relaxed);
                }
            }
            true
        } else {
            false
        };
        #[cfg(not(feature = "standalone-cli"))]
        let resolved_locally = false;

        if !resolved_locally && let Some(poster) = &self.approval_poster {
            let poster = poster.clone();
            let cancel = self.cancel.clone();
            tokio::spawn(async move {
                match poster.post_decision(&decision_id, response).await {
                    Ok(crate::api::approval::PostOutcome::Accepted) => {}
                    Ok(crate::api::approval::PostOutcome::NotFound) => {
                        eprintln!(
                            "warning: approval decision was not found on the server \
                             (it may have already expired or been cancelled)."
                        );
                    }
                    Err(e) => {
                        eprintln!("error: failed to post approval decision: {e}");
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
            });
        }

        // Restart "Thinking" animation while we wait for approval_completed.
        let (wave_anim, wave_stop) = {
            let _term = lock_term();
            WaveAnimation::start(
                "Thinking",
                vec![],
                self.input_buf.clone(),
                Some(self.cancel.clone()),
            )
        };
        if let Ok(mut guard) = self.post_tool_wave.lock() {
            *guard = Some((wave_anim, wave_stop));
        }
        prepare_input_line(&self.input_buf, Some(&self.cancel));
    }

    fn on_approval_completed(&mut self, completed: &aura_events::ApprovalCompleted) {
        crate::ui::terminal_status::approval_completed(&completed.decision_id);
        flush_live_reasoning(&self.live_reasoning);
        flush_all_worker_reasoning(&self.live_worker_reasoning);

        // Stop animation.
        let had_ptw = if let Ok(mut guard) = self.post_tool_wave.lock() {
            guard.take().map(|(a, _)| a.finish()).is_some()
        } else {
            false
        };
        if !had_ptw && !self.anim_cleared.load(Ordering::Relaxed) {
            stop_and_clear_animation(&self.stop_flag);
            self.anim_cleared.store(true, Ordering::Relaxed);
        }

        {
            let _term = lock_term();
            erase_input_frame();

            let (style, line) = approval_outcome_line(&completed.outcome);
            println!("{}", line.themed(style));
            crate::ui::prompt::increment_orch_scrollback();
            println!();
            crate::ui::prompt::increment_orch_scrollback();
        }

        // Restart "Thinking" animation.
        let (wave_anim, wave_stop) = {
            let _term = lock_term();
            WaveAnimation::start(
                "Thinking",
                vec![],
                self.input_buf.clone(),
                Some(self.cancel.clone()),
            )
        };
        if let Ok(mut guard) = self.post_tool_wave.lock() {
            *guard = Some((wave_anim, wave_stop));
        }
        prepare_input_line(&self.input_buf, Some(&self.cancel));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        COMMAND_ALIASES, COMPACT_NUDGE_FILL, ReplTelemetryLifecycle, approval_outcome_line,
        approval_requested_line, command_hint, compaction_note, reasoning_rows, rows_from_open_row,
        should_nudge_at_fill,
    };
    use crate::repl::registry;
    use crate::ui::prompt::ContextWindowUsage;
    use std::num::NonZeroU64;
    use std::sync::{Arc, Mutex};

    const REASONING: &str = "The user is asking how to update so they run the version with \
        the fix.\n\nOptions:\n1. respond_directly with general knowledge about \
        upgrading. A_long_token_that_is_wider_than_any_row_would_be_split_in_the_middle_of_it_\
        when_no_space_is_found.\n   Indented   text  with   runs of  spaces.\n\n\n";

    fn texts_of(text: &str, row_width: usize) -> Vec<String> {
        reasoning_rows(text, row_width)
            .into_iter()
            .map(|row| row.text)
            .collect()
    }

    /// Streams the given chunks, each wrapped at its width, as the live
    /// body does, and returns every row it prints and the width it was
    /// printed at: each complete row once, then the open row at the end.
    fn rows_printed_while_streaming(chunks: &[(&str, usize)]) -> Vec<(String, usize)> {
        let mut text = String::new();
        let mut open_row_text_start = 0;
        let mut printed = Vec::new();
        let mut last_width = 0;
        for &(chunk, row_width) in chunks {
            text.push_str(chunk);
            let (rows, last_row_start) = rows_from_open_row(&text, open_row_text_start, row_width);
            let complete_rows = &rows[..rows.len() - 1];
            printed.extend(complete_rows.iter().map(|row| (row.clone(), row_width)));
            open_row_text_start = last_row_start;
            last_width = row_width;
        }
        let (rows, _) = rows_from_open_row(&text, open_row_text_start, last_width);
        printed.push((rows[0].clone(), last_width));
        printed
    }

    /// The text after a row wraps into the rows after it, so the live body
    /// can wrap only what follows its open row.
    #[test]
    fn the_text_after_a_row_wraps_into_the_rows_after_it() {
        for row_width in [8, 20, 33, 80] {
            let rows = reasoning_rows(REASONING, row_width);
            for (index, row) in rows.iter().enumerate().take(rows.len() - 1) {
                assert_eq!(
                    texts_of(&REASONING[row.next_row_start..], row_width),
                    texts_of(REASONING, row_width)[index + 1..],
                    "after row {index} at width {row_width}"
                );
            }
        }
    }

    /// Printing each row once, as it completes, gives the rows the whole
    /// text wraps into, however the text arrives.
    #[test]
    fn a_streamed_body_prints_the_rows_of_its_whole_text() {
        let by_char: Vec<String> = REASONING.chars().map(String::from).collect();
        let chunks: Vec<(&str, usize)> = by_char.iter().map(|c| (c.as_str(), 20)).collect();
        let printed: Vec<String> = rows_printed_while_streaming(&chunks)
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        assert_eq!(printed, texts_of(REASONING, 20));

        // One chunk that completes many rows at once prints them all.
        let printed: Vec<String> = rows_printed_while_streaming(&[(REASONING, 20)])
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        assert_eq!(printed, texts_of(REASONING, 20));
    }

    /// A resize mid-stream wraps only the text not printed yet, so no text
    /// is lost and every row fits the width it was printed at.
    #[test]
    fn a_resize_while_streaming_loses_no_text() {
        let by_char: Vec<String> = REASONING.chars().map(String::from).collect();
        for (before, after) in [(20, 60), (60, 20)] {
            let chunks: Vec<(&str, usize)> = by_char
                .iter()
                .enumerate()
                .map(|(index, c)| (c.as_str(), if index < 90 { before } else { after }))
                .collect();
            let printed = rows_printed_while_streaming(&chunks);
            for (text, row_width) in &printed {
                assert!(
                    text.chars().count() <= *row_width,
                    "{text:?} at {row_width}"
                );
            }
            let printed_text: String = printed
                .iter()
                .map(|(text, _)| text.as_str())
                .collect::<Vec<_>>()
                .join("");
            let whole_text: String = REASONING.split_whitespace().collect();
            assert_eq!(
                printed_text.split_whitespace().collect::<String>(),
                whole_text,
                "{before} then {after}"
            );
        }
    }

    #[test]
    fn compaction_note_reports_window_fill() {
        let usage = ContextWindowUsage {
            used: 150_000,
            window: NonZeroU64::new(200_000).unwrap(),
        };
        let note = compaction_note("hello", usage);
        assert!(
            note.starts_with(
                "hello\n\n[System note: The context window is 75% full (150000 of 200000 tokens)."
            ),
            "{note}"
        );
        assert!(note.contains("CompactContext"));
    }

    #[test]
    fn nudges_once_while_the_context_stays_full() {
        let mut armed = true;

        assert!(!should_nudge_at_fill(0.50, &mut armed));
        assert!(should_nudge_at_fill(COMPACT_NUDGE_FILL, &mut armed));
        // Still full on later turns — one nudge per fill-up, not one per turn.
        assert!(!should_nudge_at_fill(0.80, &mut armed));
        assert!(!should_nudge_at_fill(0.95, &mut armed));
    }

    #[test]
    fn compacting_below_the_rearm_fill_arms_the_next_nudge() {
        let mut armed = true;
        assert!(should_nudge_at_fill(0.90, &mut armed));

        // Hovering between re-arm and nudge does not re-arm.
        assert!(!should_nudge_at_fill(0.70, &mut armed));
        // A compaction drops the fill; the next fill-up nudges again.
        assert!(!should_nudge_at_fill(0.30, &mut armed));
        assert!(should_nudge_at_fill(0.78, &mut armed));
    }

    use aura_telemetry::events::{CliSessionStarted, ExitReason};
    use aura_telemetry::properties::{DeploymentMethod, OsFamily, Source};
    use aura_telemetry::{DisableReason, TelemetryConfig, TelemetryState};
    use serde_json::Value;
    use std::path::PathBuf;
    use std::time::Duration;
    use tempfile::TempDir;
    use uuid::Uuid;

    struct TelemetryFixture {
        handle: aura_telemetry::TelemetryHandle,
        log_path: PathBuf,
        _dir: TempDir,
    }

    fn telemetry_fixture(state: TelemetryState) -> TelemetryFixture {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("events.jsonl");
        let config = TelemetryConfig {
            endpoint: "http://127.0.0.1:1/no-such-host".into(),
            api_key: "phc_test".into(),
            install_id: Uuid::new_v4(),
            install_id_path: None,
            session_id: Uuid::new_v4(),
            source: Source::Cli,
            os_family: OsFamily::Linux,
            deployment_method: DeploymentMethod::Local,
            aura_version: "9.9.9-test",
            inspection_log_path: Some(log_path.clone()),
            state,
            channel_capacity: 16,
            batch_size: 16,
            flush_interval: Duration::from_secs(60),
            post_timeout: Duration::from_millis(200),
            http_client: None,
        };
        TelemetryFixture {
            handle: aura_telemetry::init(config),
            log_path,
            _dir: dir,
        }
    }

    fn session_started_event() -> CliSessionStarted {
        CliSessionStarted {
            interactive: true,
            standalone_mode: false,
            client_tools_enabled: false,
        }
    }

    fn logged_event_names(path: &PathBuf) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .map(|row| row["event"].as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn telemetry_lifecycle_enabled_at_launch_emits_started_then_ended() {
        let fixture = telemetry_fixture(TelemetryState::Enabled);
        let lifecycle =
            ReplTelemetryLifecycle::new(&fixture.handle, session_started_event(), false);

        lifecycle.finish(ExitReason::Quit);
        fixture.handle.shutdown(Duration::from_secs(2)).await;

        assert_eq!(
            logged_event_names(&fixture.log_path),
            ["cli_session_started", "cli_session_ended"]
        );
    }

    #[tokio::test]
    async fn telemetry_lifecycle_first_message_enables_and_pairs_events() {
        let fixture = telemetry_fixture(TelemetryState::Unknown);
        let mut lifecycle =
            ReplTelemetryLifecycle::new(&fixture.handle, session_started_event(), true);

        assert!(lifecycle.on_first_message());
        lifecycle.finish(ExitReason::Eof);
        fixture.handle.shutdown(Duration::from_secs(2)).await;

        assert_eq!(
            logged_event_names(&fixture.log_path),
            ["cli_session_started", "cli_session_ended"]
        );
    }

    #[tokio::test]
    async fn telemetry_lifecycle_unknown_quit_emits_nothing() {
        let fixture = telemetry_fixture(TelemetryState::Unknown);
        let lifecycle = ReplTelemetryLifecycle::new(&fixture.handle, session_started_event(), true);

        lifecycle.finish(ExitReason::Quit);
        fixture.handle.shutdown(Duration::from_secs(2)).await;

        assert!(logged_event_names(&fixture.log_path).is_empty());
    }

    #[tokio::test]
    async fn telemetry_lifecycle_disable_after_start_suppresses_ended() {
        let fixture = telemetry_fixture(TelemetryState::Enabled);
        let lifecycle =
            ReplTelemetryLifecycle::new(&fixture.handle, session_started_event(), false);

        fixture.handle.set_disabled(DisableReason::AuraDisabled);
        lifecycle.finish(ExitReason::Interrupt);
        fixture.handle.shutdown(Duration::from_secs(2)).await;

        assert_eq!(
            logged_event_names(&fixture.log_path),
            ["cli_session_started"]
        );
    }

    #[test]
    fn intercepts_every_registered_command() {
        // A command added to the registry must not slip through unhinted
        for cmd in registry::COMMANDS {
            let bare = cmd.name.strip_prefix('/').unwrap();
            assert_eq!(
                command_hint(bare),
                Some(cmd.name),
                "{} is not captured as a bare word",
                cmd.name,
            );
        }
    }

    #[test]
    fn intercepts_aliases() {
        assert_eq!(command_hint("q"), Some("/quit"));
        assert_eq!(command_hint(":q"), Some("/quit"));
        assert_eq!(command_hint(":wq"), Some("/quit"));
        assert_eq!(command_hint(":x"), Some("/quit"));
        assert_eq!(command_hint("bye"), Some("/exit"));
        assert_eq!(command_hint("logout"), Some("/exit"));
        assert_eq!(command_hint("?"), Some("/help"));
    }

    #[test]
    fn is_case_insensitive_and_trims() {
        assert_eq!(command_hint("EXIT"), Some("/exit"));
        assert_eq!(command_hint("  Quit  "), Some("/quit"));
        assert_eq!(command_hint(":Q"), Some("/quit"));
        assert_eq!(command_hint("  Model "), Some("/model"));
    }

    #[test]
    fn passes_through_real_chat_input() {
        // Slash commands are handled before this lookup, and ordinary chat
        // must never be intercepted.
        assert_eq!(command_hint("/exit"), None);
        assert_eq!(command_hint("exit the building"), None);
        assert_eq!(command_hint("how do I quit vim"), None);
        assert_eq!(command_hint("question?"), None);
        assert_eq!(command_hint(""), None);
    }

    #[test]
    fn every_alias_resolves_to_a_real_command() {
        // Guards against the alias table drifting from the registry.
        for (bare, target) in COMMAND_ALIASES {
            assert!(
                registry::lookup(target).is_some(),
                "alias {bare:?} targets unknown command {target:?}",
            );
        }
    }

    fn approval_requested(
        origin: aura_events::ApprovalOriginWire,
    ) -> aura_events::ApprovalRequested {
        aura_events::ApprovalRequested {
            decision_id: "d-1".to_string(),
            tool_name: "mock_tool".to_string(),
            tool_namespace: None,
            origin,
            scope: aura_events::AgentScopeWire::Single { session_id: None },
        }
    }

    #[test]
    fn approval_requested_line_names_tool_and_config_gate_origin() {
        let requested = approval_requested(aura_events::ApprovalOriginWire::ConfigGate {
            matched_pattern: "mock_*".to_string(),
            agent_name: "hitl-fast".to_string(),
        });
        assert_eq!(
            approval_requested_line(&requested),
            "⏸ Approval requested — mock_tool (config gate · mock_*)",
        );
    }

    #[test]
    fn approval_requested_line_handles_an_unknown_origin() {
        let requested = approval_requested(aura_events::ApprovalOriginWire::Unknown);
        assert_eq!(
            approval_requested_line(&requested),
            "⏸ Approval requested — mock_tool (unknown origin)",
        );
    }

    #[test]
    fn approval_outcome_line_handles_an_unknown_outcome() {
        let (_, line) = approval_outcome_line(&aura_events::ApprovalOutcomeWire::Unknown);
        assert_eq!(line, "⏺ Approval ? Ended (unknown outcome)");
    }

    #[test]
    fn approval_outcome_line_shows_a_cancellation_with_an_unknown_reason() {
        let (_, line) = approval_outcome_line(&aura_events::ApprovalOutcomeWire::Cancelled {
            reason: aura_events::CancelReasonWire::Unknown,
        });
        assert_eq!(line, "⏺ Approval ✗ Cancelled — Unknown");
    }

    #[test]
    fn approval_requested_line_names_agent_requested_origin() {
        let requested = approval_requested(aura_events::ApprovalOriginWire::AgentRequested {
            reason: "destructive".to_string(),
            agent_name: "hitl-fast".to_string(),
        });
        assert_eq!(
            approval_requested_line(&requested),
            "⏸ Approval requested — mock_tool (agent requested)",
        );
    }

    #[test]
    fn approval_requested_line_makes_no_route_claim() {
        // The event is route-agnostic and the conversational prompt appends
        // below this line rather than replacing it, so route-specific
        // wording (the Greptile finding on PR #616) contradicts scrollback
        // on the other route.
        for origin in [
            aura_events::ApprovalOriginWire::ConfigGate {
                matched_pattern: "mock_*".to_string(),
                agent_name: String::new(),
            },
            aura_events::ApprovalOriginWire::AgentRequested {
                reason: "destructive".to_string(),
                agent_name: String::new(),
            },
        ] {
            let line = approval_requested_line(&approval_requested(origin));
            assert!(
                !line.to_lowercase().contains("webhook"),
                "line makes a route claim: {line}",
            );
        }
    }

    /// A reply read from the given events of one run, numbered from 2.
    fn reply_of_run(payloads: Vec<serde_json::Value>) -> crate::api::run_reply::RunReply {
        use crate::test_fixtures::session_events::frame;
        const RUN: &str = "0193b1a0-0000-7000-8000-000000000001";
        let mut reply = crate::api::run_reply::RunReply::new(RUN.parse().expect("a run id"));
        for (seq, payload) in (2..).zip(payloads) {
            let message = frame(seq, Some(RUN), payload);
            let data = message
                .strip_prefix("data: ")
                .expect("an SSE data line")
                .trim_end();
            let event: aura_events::run::SessionEvent =
                serde_json::from_str(data).expect("a session event");
            reply.apply(&event, &mut crate::api::stream::NoopHandler);
        }
        reply
    }

    #[test]
    fn a_watched_run_that_failed_draws_its_error_under_its_answer() {
        use crate::api::types::DisplayEvent;
        use crate::test_fixtures::session_events::{lifecycle, started, text_delta};

        let reply = reply_of_run(vec![
            started("What is the capital of France?"),
            text_delta("Par"),
            lifecycle(serde_json::json!({
                "type": "failed", "error": "provider timed out",
                "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0,
            })),
        ]);

        let display_events = super::render_run_answer(&reply);

        let [
            DisplayEvent::AssistantResponse { summary, text },
            DisplayEvent::Error(error),
        ] = display_events.as_slice()
        else {
            panic!("the answer, then the error: {display_events:?}");
        };
        assert_eq!((summary.as_str(), text.as_str()), ("Par", ""));
        assert_eq!(error, "provider timed out");
        assert_eq!(
            reply.answer_for_history(),
            "Par\n\n[Error: provider timed out]"
        );
    }

    /// A line that waits, for comparing with the lines a follow left.
    fn waiting_line(text: &str, is_submitted: bool) -> super::WaitingLine {
        super::WaitingLine {
            text: text.to_owned(),
            is_submitted,
        }
    }

    fn lines_of(input: super::InputAfterFollowing) -> Vec<super::WaitingLine> {
        match input {
            super::InputAfterFollowing::Lines(lines) => lines,
            super::InputAfterFollowing::Quit => panic!("lines, not a quit"),
        }
    }

    #[test]
    fn a_command_typed_while_a_prompt_waited_runs_before_it() {
        use super::{FollowEnd, InputAfterFollowing, WaitingInput, input_from_what_waited};
        let pending = |name: &str, args: &str| registry::PendingCommand {
            command: registry::lookup(name).expect("a command"),
            args: args.to_owned(),
        };
        let prompt = || WaitingInput::QueuedPrompt("hello".to_owned());

        let after_clear = input_from_what_waited(
            prompt(),
            &FollowEnd::Stopped,
            vec![pending("/clear", "")],
            String::new(),
        );
        assert_eq!(
            lines_of(after_clear),
            [waiting_line("/clear", true), waiting_line("hello", false)]
        );

        let after_quit = input_from_what_waited(
            prompt(),
            &FollowEnd::Stopped,
            vec![pending("/clear", ""), pending("/quit", "")],
            String::new(),
        );
        assert!(matches!(after_quit, InputAfterFollowing::Quit));

        let after_run =
            input_from_what_waited(prompt(), &FollowEnd::RunEnded, Vec::new(), String::new());
        assert_eq!(lines_of(after_run), [waiting_line("hello", true)]);
    }

    #[test]
    fn commands_typed_while_runs_were_shown_run_in_the_order_typed() {
        use super::{FollowEnd, WaitingInput, input_from_what_waited};
        let pending = |name: &str, args: &str| registry::PendingCommand {
            command: registry::lookup(name).expect("a command"),
            args: args.to_owned(),
        };
        let after_commands = input_from_what_waited(
            WaitingInput::TypedLine(String::new()),
            &FollowEnd::RunEnded,
            vec![pending("/rename", "triage"), pending("/conversations", "")],
            "what changed?".to_owned(),
        );
        assert_eq!(
            lines_of(after_commands),
            [
                waiting_line("/rename triage", true),
                waiting_line("/conversations", true),
                waiting_line("what changed?", false),
            ]
        );
    }

    #[test]
    fn waiting_lines_go_on_the_input_line_one_after_another() {
        let mut waiting = super::WaitingLines::default();
        waiting.add(vec![waiting_line("/rename triage", true)]);
        assert_eq!(
            waiting.next_line_after_adding(vec![waiting_line("hello", true)]),
            waiting_line("/rename triage", true)
        );
        assert_eq!(waiting.next_line(), waiting_line("hello", true));
        assert_eq!(waiting.next_line(), waiting_line("", false));
    }

    #[test]
    fn text_typed_while_runs_were_shown_goes_back_on_the_input_line_unsent() {
        use super::{FollowEnd, WaitingInput, input_from_what_waited};
        let typed = || WaitingInput::TypedLine("half a prompt".to_owned());

        let after_run =
            input_from_what_waited(typed(), &FollowEnd::RunEnded, Vec::new(), String::new());
        assert_eq!(lines_of(after_run), [waiting_line("half a prompt", false)]);

        let help = registry::PendingCommand {
            command: registry::lookup("/help").expect("the /help command"),
            args: String::new(),
        };
        let after_command =
            input_from_what_waited(typed(), &FollowEnd::Stopped, vec![help], String::new());
        assert_eq!(
            lines_of(after_command),
            [
                waiting_line("/help", true),
                waiting_line("half a prompt", false)
            ]
        );

        // A prompt sent meanwhile goes once the newest run ended, as once a
        // take-control or resume has caught up.
        let after_queued = input_from_what_waited(
            typed(),
            &FollowEnd::RunEnded,
            Vec::new(),
            "a whole prompt".to_owned(),
        );
        assert_eq!(
            lines_of(after_queued),
            [waiting_line("a whole prompt", true)]
        );

        let cut_short = input_from_what_waited(
            typed(),
            &FollowEnd::Stopped,
            Vec::new(),
            "a whole prompt".to_owned(),
        );
        assert_eq!(lines_of(cut_short), [waiting_line("a whole prompt", false)]);

        let nothing_typed = input_from_what_waited(
            WaitingInput::TypedLine(String::new()),
            &FollowEnd::Stopped,
            vec![registry::PendingCommand {
                command: registry::lookup("/clear").expect("the /clear command"),
                args: String::new(),
            }],
            String::new(),
        );
        assert_eq!(lines_of(nothing_typed), [waiting_line("/clear", true)]);
    }

    /// A handler of a run that is watched, with the given answering of its
    /// approvals.
    fn handler_of_a_watched_run(
        live_run_approvals: Option<crate::api::approval::LiveRunApprovals>,
    ) -> super::ReplStreamHandler {
        super::ReplStreamHandler {
            pending_args: Arc::default(),
            turn_events: Arc::default(),
            live_reasoning: Arc::default(),
            live_worker_reasoning: Arc::default(),
            worker_reasoning_seen: Arc::default(),
            session_info_seen: Arc::default(),
            stop_flag: Arc::default(),
            anim_cleared: Arc::default(),
            cancel: Arc::default(),
            post_tool_wave: Arc::default(),
            input_buf: Arc::default(),
            orch_state: Arc::new(Mutex::new(super::OrchDisplayState {
                tasks: std::collections::HashMap::new(),
            })),
            needs_blank: Arc::default(),
            in_update_group: Arc::default(),
            approval_poster: live_run_approvals
                .as_ref()
                .map(|approvals| approvals.poster().clone()),
            live_run_approvals,
            #[cfg(feature = "standalone-cli")]
            pending_approvals: None,
            turn_context_peak: 0,
            run_notes: Arc::default(),
            readings: Arc::default(),
        }
    }

    /// Sends the handler the two events of an approval the run waits on, and
    /// tells whether an animation is running after them, which is what reads
    /// the keys while a run renders. Stops it.
    fn takes_keys_during_an_approval(handler: &mut super::ReplStreamHandler) -> bool {
        use crate::api::stream::StreamHandler;
        // Keeps the test from waiting for a key at the terminal it runs in.
        let _stdin_reads = crate::ui::state::lock_stdin_reads();
        let origin = aura_events::ApprovalOriginWire::ConfigGate {
            matched_pattern: "lookup_order".to_owned(),
            agent_name: "support".to_owned(),
        };
        let scope = aura_events::AgentScopeWire::Single { session_id: None };
        handler.on_approval_requested(&aura_events::ApprovalRequested {
            decision_id: "decision-1".to_owned(),
            tool_name: "lookup_order".to_owned(),
            tool_namespace: None,
            origin: origin.clone(),
            scope: scope.clone(),
        });
        handler.on_approval_pending(&aura_events::ApprovalPending {
            decision_id: "decision-1".to_owned(),
            tool_name: "lookup_order".to_owned(),
            tool_namespace: None,
            arguments: serde_json::json!({ "order": "A17" }),
            origin,
            scope,
            expires_at: "2026-12-30T00:00:00Z".to_owned(),
        });

        let wave = handler.post_tool_wave.lock().expect("the wave").take();
        wave.is_some_and(|(animation, stop)| {
            let running = !stop.load(std::sync::atomic::Ordering::Relaxed);
            animation.finish();
            running
        })
    }

    #[test]
    fn a_watched_run_that_waits_on_an_approval_takes_keys() {
        let mut handler = handler_of_a_watched_run(None);
        assert!(takes_keys_during_an_approval(&mut handler));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_whose_approval_was_answered_elsewhere_takes_keys() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let session = aura_events::SessionId::new("cs_0123456789abcdef0123456789abcdef")
            .expect("a session id");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let address = listener.local_addr().expect("an address");
        // The session's summary names no approval the run waits on.
        let summary = serde_json::json!({
            "session_id": session.as_str(), "agent": "support", "state": "running",
        })
        .to_string();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("a request");
            let _ = socket.read(&mut [0_u8; 4096]).await;
            let answer = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\
                 content-length: {}\r\n\r\n{summary}",
                summary.len()
            );
            let _ = socket.write_all(answer.as_bytes()).await;
        });

        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let poster = crate::api::approval::ApprovalPoster::new(
            Arc::new(config.clone()),
            crate::api::api_url::ApiUrl::parse(&config.api_url).expect("the server's URL"),
        );
        let runtime = crate::test_fixtures::runtime_client(config);
        let mut handler = handler_of_a_watched_run(Some(
            crate::api::approval::LiveRunApprovals::new(poster, runtime, session),
        ));
        assert!(takes_keys_during_an_approval(&mut handler));
        server.await.expect("the summary was read");
    }
}
