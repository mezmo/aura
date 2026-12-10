//! Ends the prompt's `readline` without a key press.
//!
//! The REPL uses this to show a run another client started while it waits
//! for input. What was typed is kept for the next prompt.
//!
//! `readline` returns only for a key, so a handoff gives it one:
//!
//! - Another thread asks for a handoff ([`ask`]) by printing through
//!   rustyline's external printer.
//! - The print makes rustyline redraw the line on its own thread and ask
//!   the hinter for a hint.
//! - There, between two waits for input, the hinter swaps the terminal on
//!   standard input for a pipe holding Ctrl-] ([`on_prompt_redrawn`]).
//! - rustyline reads that key. The key's binding puts the terminal back
//!   and interrupts `readline` ([`HandoffKey`]).
//!
//! [`after_readline`] puts the terminal back however `readline` returned,
//! and says whether it was handed off.

use std::time::{Duration, Instant};

#[cfg(unix)]
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use rustyline::history::History;
use rustyline::{Cmd, ConditionalEventHandler, Editor, Event, EventContext, RepeatCount};

use crate::repl::input_reader::AuraHelper;

/// The byte of the key that hands the prompt off: Ctrl-].
#[cfg(unix)]
const HANDOFF_BYTE: u8 = 0x1d;

/// The external printer's message: move the cursor up one row. rustyline
/// moves down a line after printing, so the prompt stays where it was.
#[cfg(unix)]
const UNSEEN_PRINT: &str = "\x1b[1A";

/// A copy of the terminal's standard input, opened by [`install`].
#[cfg(unix)]
static TERMINAL_INPUT: AtomicI32 = AtomicI32::new(-1);
/// Whether [`install`] readied the editor.
#[cfg(unix)]
static IS_INSTALLED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static PRINTER: Mutex<Option<Box<dyn rustyline::ExternalPrinter + Send>>> = Mutex::new(None);
/// The input line at the time the pending handoff was asked for.
#[cfg(unix)]
static LINE_ASKED_WITH: Mutex<Option<String>> = Mutex::new(None);
/// Whether an ask's print has not reached rustyline yet.
#[cfg(unix)]
static IS_PRINT_PENDING: AtomicBool = AtomicBool::new(false);
/// Whether standard input is the pipe rather than the terminal.
#[cfg(unix)]
static IS_INPUT_A_PIPE: AtomicBool = AtomicBool::new(false);
/// Whether the handoff key interrupted the current `readline`.
#[cfg(unix)]
static WAS_HANDED_OFF: AtomicBool = AtomicBool::new(false);

/// The input line as the hinter last saw it, and when it last changed.
static LAST_EDIT: std::sync::Mutex<Option<(String, Instant)>> = std::sync::Mutex::new(None);

/// Readies the given editor for handoffs.
///
/// Binds the handoff key, and keeps a copy of standard input and of the
/// editor's external printer. Off Unix, or without a terminal on standard
/// input, nothing is readied and [`ask`] does nothing.
pub(crate) fn install<H: History>(editor: &mut Editor<AuraHelper, H>) {
    #[cfg(unix)]
    {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            return;
        }
        let Ok(printer) = editor.create_external_printer() else {
            return;
        };
        // SAFETY: duplicating standard input, which is open.
        let terminal_input = unsafe { libc::dup(libc::STDIN_FILENO) };
        if terminal_input < 0 {
            return;
        }
        TERMINAL_INPUT.store(terminal_input, Ordering::SeqCst);
        if let Ok(mut slot) = PRINTER.lock() {
            *slot = Some(Box::new(printer));
        }
        editor.bind_sequence(
            rustyline::KeyEvent::ctrl(']'),
            rustyline::EventHandler::Conditional(Box::new(HandoffKey)),
        );
        IS_INSTALLED.store(true, Ordering::SeqCst);
    }
    #[cfg(not(unix))]
    let _ = editor;
}

/// Asks the prompt waiting in `readline` to hand off.
///
/// The handoff happens only if the input line is still the given text when
/// rustyline next draws it.
///
/// Returns whether the ask was sent. It is not sent while the hinter has
/// yet to act on an earlier ask, or while an earlier print is still being
/// sent.
///
/// The print goes from its own thread, and nothing here waits on it.
/// rustyline holds one print at a time and takes it only between keys, so
/// a print can wait. It waits through a reverse history search, for
/// example, which takes no print and draws no hint.
pub(crate) fn ask(line_typed: String) -> bool {
    #[cfg(unix)]
    {
        if !IS_INSTALLED.load(Ordering::SeqCst) {
            return false;
        }
        let Ok(mut line_asked_with) = LINE_ASKED_WITH.lock() else {
            return false;
        };
        if line_asked_with.is_some() || IS_PRINT_PENDING.swap(true, Ordering::SeqCst) {
            return false;
        }
        *line_asked_with = Some(line_typed);
        drop(line_asked_with);
        std::thread::spawn(|| {
            let is_printed = PRINTER.lock().is_ok_and(|mut printer| {
                printer
                    .as_mut()
                    .is_some_and(|printer| printer.print(UNSEEN_PRINT.to_owned()).is_ok())
            });
            if !is_printed && let Ok(mut line) = LINE_ASKED_WITH.lock() {
                *line = None;
            }
            IS_PRINT_PENDING.store(false, Ordering::SeqCst);
        });
        true
    }
    #[cfg(not(unix))]
    {
        let _ = line_typed;
        false
    }
}

/// The input line as rustyline last drew it, and how long it has gone
/// unchanged, read together.
pub(crate) fn line_and_time_since_last_edit() -> Option<(String, Duration)> {
    LAST_EDIT
        .lock()
        .ok()
        .and_then(|last| last.as_ref().map(|(line, at)| (line.clone(), at.elapsed())))
}

/// Called by the hinter each time rustyline draws the given line.
///
/// Notes when the line last changed. Then acts on a pending handoff,
/// unless the line changed since the handoff was asked for.
pub(crate) fn on_prompt_redrawn(line: &str) {
    if let Ok(mut last) = LAST_EDIT.lock()
        && last.as_ref().is_none_or(|(seen, _)| seen != line)
    {
        *last = Some((line.to_owned(), Instant::now()));
    }
    #[cfg(unix)]
    if let Some(line_asked_with) = LINE_ASKED_WITH.lock().ok().and_then(|mut line| line.take())
        && line_asked_with == line
        && !IS_INPUT_A_PIPE.load(Ordering::SeqCst)
    {
        put_handoff_key_on_input();
    }
}

/// Puts a pipe holding the handoff key in place of standard input.
#[cfg(unix)]
fn put_handoff_key_on_input() {
    let mut pipe_ends = [0; 2];
    // SAFETY: plain calls on descriptors this function opens. Standard
    // input stays open throughout, as either the pipe or the terminal.
    unsafe {
        if libc::pipe(pipe_ends.as_mut_ptr()) != 0 {
            return;
        }
        let [read_end, write_end] = pipe_ends;
        let written = libc::write(write_end, [HANDOFF_BYTE].as_ptr().cast(), 1);
        if written == 1 && libc::dup2(read_end, libc::STDIN_FILENO) >= 0 {
            IS_INPUT_A_PIPE.store(true, Ordering::SeqCst);
        }
        libc::close(read_end);
        libc::close(write_end);
    }
}

/// Puts the terminal back on standard input, if the pipe is there.
#[cfg(unix)]
fn put_terminal_back_on_input() {
    if IS_INPUT_A_PIPE.swap(false, Ordering::SeqCst) {
        // SAFETY: `TERMINAL_INPUT` is the copy `install` opened, never closed.
        unsafe { libc::dup2(TERMINAL_INPUT.load(Ordering::SeqCst), libc::STDIN_FILENO) };
    }
}

/// The handoff key's binding. Read from the pipe, the key interrupts
/// `readline`. Pressed by hand, it does nothing.
struct HandoffKey;

impl ConditionalEventHandler for HandoffKey {
    fn handle(&self, _: &Event, _: RepeatCount, _: bool, _: &EventContext) -> Option<Cmd> {
        #[cfg(unix)]
        if IS_INPUT_A_PIPE.load(Ordering::SeqCst) {
            put_terminal_back_on_input();
            WAS_HANDED_OFF.store(true, Ordering::SeqCst);
            return Some(Cmd::Interrupt);
        }
        Some(Cmd::Noop)
    }
}

/// Called after each `readline`.
///
/// Puts the terminal back on standard input, drops a handoff asked for too
/// late, and says whether `readline` was handed off.
///
/// A `readline` can reach the end of the pipe without reading the key and
/// report end of input. That counts as handed off too.
pub(crate) fn after_readline<T>(result: &rustyline::Result<T>) -> bool {
    #[cfg(unix)]
    {
        if let Ok(mut line) = LINE_ASKED_WITH.lock() {
            *line = None;
        }
        let had_pipe = IS_INPUT_A_PIPE.load(Ordering::SeqCst);
        put_terminal_back_on_input();
        let handed_off = WAS_HANDED_OFF.swap(false, Ordering::SeqCst);
        handed_off || (had_pipe && result.is_err())
    }
    #[cfg(not(unix))]
    {
        let _ = result;
        false
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Read;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// Set for the child process the test below starts.
    const IN_PSEUDO_TERMINAL: &str = "AURA_PROMPT_HANDOFF_IN_PSEUDO_TERMINAL";
    /// The line the child prints once `readline` returns.
    const RESULT_MARK: &str = "HANDOFF RESULT:";

    /// Run by the test below in a pseudo-terminal. Waits in `readline`, with
    /// text on the line, until another thread asks for a handoff.
    #[test]
    #[ignore = "run in a pseudo-terminal by readline_is_handed_off_with_no_key_press"]
    fn handoff_in_pseudo_terminal() {
        if std::env::var_os(IN_PSEUDO_TERMINAL).is_none() {
            return;
        }
        let mut editor = crate::repl::input_reader::create_input_reader()
            .expect("an editor on the pseudo-terminal");
        install(&mut editor);
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            assert!(ask("half typed".to_owned()), "the handoff is asked for");
        });
        let result = editor.readline_with_initial("> ", ("half typed", ""));
        let was_handed_off = after_readline(&result);
        let typed = crate::repl::input_reader::LAST_READLINE_INPUT
            .lock()
            .map(|line| line.clone())
            .unwrap_or_default();
        println!(
            "{RESULT_MARK} handed_off={was_handed_off} interrupted={} typed={typed:?}",
            matches!(result, Err(rustyline::error::ReadlineError::Interrupted)),
        );
    }

    #[test]
    fn readline_is_handed_off_with_no_key_press() {
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let (mut controller, mut terminal) = (-1, -1);
        // SAFETY: openpty writes the two descriptors it opens.
        let opened = unsafe {
            libc::openpty(
                &mut controller,
                &mut terminal,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                // Linux takes the size as `*const` and macOS as `*mut`.
                &raw mut size,
            )
        };
        assert_eq!(opened, 0, "a pseudo-terminal opens");
        // SAFETY: both descriptors were just opened and are owned here.
        let (controller, terminal) = unsafe {
            (
                OwnedFd::from_raw_fd(controller),
                OwnedFd::from_raw_fd(terminal),
            )
        };

        let test_name = format!(
            "{}::handoff_in_pseudo_terminal",
            module_path!()
                .split_once("::")
                .map_or(module_path!(), |(_, path)| path)
        );
        let mut child = Command::new(std::env::current_exe().expect("the test binary"))
            .args([test_name.as_str(), "--exact", "--ignored", "--nocapture"])
            .env(IN_PSEUDO_TERMINAL, "1")
            .stdin(Stdio::from(terminal.try_clone().expect("a copy")))
            .stdout(Stdio::from(terminal.try_clone().expect("a copy")))
            .stderr(Stdio::from(terminal))
            .spawn()
            .expect("the test binary starts again");

        let (sender, receiver) = mpsc::channel();
        let mut screen = std::fs::File::from(controller);
        std::thread::spawn(move || {
            let mut output = String::new();
            let mut chunk = [0u8; 4096];
            while let Ok(read) = screen.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                output.push_str(&String::from_utf8_lossy(&chunk[..read]));
                if let Some(at) = output.find(RESULT_MARK)
                    && output[at..].contains('\n')
                {
                    let line = output[at..].lines().next().unwrap_or_default().to_owned();
                    let _ = sender.send(line);
                    return;
                }
            }
        });
        let result = receiver.recv_timeout(Duration::from_secs(20));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(
            result.expect("readline returns with no key pressed"),
            format!("{RESULT_MARK} handed_off=true interrupted=true typed=\"half typed\""),
        );
    }
}
