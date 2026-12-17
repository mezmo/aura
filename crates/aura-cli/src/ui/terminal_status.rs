//! Reports what the CLI is doing to the terminal, as OSC 7501:
//! `ESC ] 7501 ; state=<word>:app=aura ESC \`. Agent runtimes such as
//! herdr-core read it to show a terminal as idle, working or blocked.
//! Nothing is written outside a herdr-core terminal, or outside the REPL:
//! one-shot output stays the answer alone.

use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum State {
    Idle,
    Working,
    Done,
    /// Waiting on a person to allow or deny something.
    BlockedOnPermission,
    /// No status.
    Clear,
}

static LAST: Mutex<Option<State>> = Mutex::new(None);
/// Set while the REPL runs.
static IN_REPL: AtomicBool = AtomicBool::new(false);
/// Decisions still waiting on a person.
static PENDING_APPROVALS: Mutex<Option<HashSet<String>>> = Mutex::new(None);
/// Set by [`quiet`].
static QUIET: AtomicBool = AtomicBool::new(false);

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("HC_TERMINAL_ID").is_some_and(|id| !id.is_empty())
            && std::io::stdout().is_terminal()
    })
}

fn report(state: State) -> String {
    let fields = match state {
        State::Idle => "state=idle",
        State::Working => "state=working",
        State::Done => "state=done",
        State::BlockedOnPermission => "state=blocked:kind=permission",
        State::Clear => "state=clear",
    };
    format!("\x1b]7501;{fields}:app=aura\x1b\\")
}

/// Reports a state, unless it is the one last reported.
pub(crate) fn set(state: State) {
    if !enabled() || !IN_REPL.load(Ordering::Relaxed) || QUIET.load(Ordering::Relaxed) {
        return;
    }
    let Ok(mut last) = LAST.lock() else { return };
    if *last == Some(state) {
        return;
    }
    *last = Some(state);
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(report(state).as_bytes());
    let _ = out.flush();
}

/// Holds reports back (`true`) or lets them through again (`false`).
/// Callers hold them while reading a run that had already ended: it is
/// history, not work going on.
pub(crate) fn quiet(on: bool) {
    QUIET.store(on, Ordering::Relaxed);
}

/// Working until dropped, then done.
#[must_use]
pub(crate) fn working() -> Working {
    // A new turn or run starts with no approval waiting.
    if let Ok(mut pending) = PENDING_APPROVALS.lock() {
        *pending = None;
    }
    set(State::Working);
    Working
}

pub(crate) struct Working;

impl Drop for Working {
    fn drop(&mut self) {
        set(State::Done);
    }
}

/// Blocked on a person until dropped, then back to the state before.
#[must_use]
pub(crate) fn blocked() -> Blocked {
    let before = LAST.lock().ok().and_then(|last| *last);
    set(State::BlockedOnPermission);
    Blocked { before }
}

pub(crate) struct Blocked {
    before: Option<State>,
}

impl Drop for Blocked {
    fn drop(&mut self) {
        set(self.before.unwrap_or(State::Idle));
    }
}

/// Blocked while any approval waits on a person.
pub(crate) fn approval_pending(decision_id: &str) {
    if let Ok(mut pending) = PENDING_APPROVALS.lock() {
        pending
            .get_or_insert_default()
            .insert(decision_id.to_owned());
    }
    set(State::BlockedOnPermission);
}

/// Working again once no approval waits.
pub(crate) fn approval_completed(decision_id: &str) {
    let none_left = PENDING_APPROVALS.lock().is_ok_and(|mut pending| {
        pending.as_mut().is_none_or(|pending| {
            pending.remove(decision_id);
            pending.is_empty()
        })
    });
    if none_left {
        set(State::Working);
    }
}

/// Idle until dropped (the REPL leaves), then cleared so the terminal
/// forgets the status.
#[must_use]
pub(crate) fn session() -> Session {
    IN_REPL.store(true, Ordering::Relaxed);
    set(State::Idle);
    Session
}

pub(crate) struct Session;

impl Drop for Session {
    fn drop(&mut self) {
        quiet(false);
        set(State::Clear);
        IN_REPL.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_is_one_osc_7501_sequence_naming_the_app() {
        assert_eq!(
            report(State::Working),
            "\x1b]7501;state=working:app=aura\x1b\\"
        );
        assert_eq!(
            report(State::BlockedOnPermission),
            "\x1b]7501;state=blocked:kind=permission:app=aura\x1b\\"
        );
    }
}
