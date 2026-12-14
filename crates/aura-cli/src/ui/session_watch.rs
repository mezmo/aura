//! Watches the server session this conversation's prompts run on.
//!
//! The watch runs in the background. It tells the status line whether a
//! client claims the session. It also notes the runs other clients start
//! there, so the REPL can show them while it waits at the prompt.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aura_events::SequenceNumber;
use aura_events::run::{
    LifecycleEvent, ObserverId, ObserverKind, SessionEvent, SessionEventPayload, SessionEventRef,
};
use aura_events::{RunId, SessionId};
use reqwest::StatusCode;

use crate::api::runtime::{ObserverRole, RuntimeApiError, RuntimeClient};
use crate::api::session_events::{SessionEventStream, SessionStreamItem, is_unreachable};
use crate::api::session_follow::AcceptedRun;
use crate::api::stream::wait_for_cancel;

/// How long the watch waits before reading the session again, after its
/// stream ends or fails to open.
const READ_AGAIN_AFTER: Duration = Duration::from_secs(2);
/// How long typed text must sit unchanged before the prompt is handed to
/// another client's run.
const HANDOFF_AFTER_TYPING_STOPS: Duration = Duration::from_secs(3);
/// How often the watch checks whether the prompt can be handed off.
const HANDOFF_CHECK_EVERY: Duration = Duration::from_millis(250);
/// How long the watch waits for the prompt to act on a handoff before
/// asking again.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(2);
/// How long the server must stay unreachable before the watched session
/// turns read-only, so a brief drop changes nothing.
const UNREACHABLE_BEFORE_READ_ONLY: Duration = Duration::from_secs(15);

/// Who claims the watched session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionClaim {
    /// This CLI's turn.
    ThisCli,
    /// Another client.
    AnotherClient,
}

/// Why the conversation's session can be read but takes no prompts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOnlyCause {
    /// The server answers, but does not have the session.
    SessionNotFound,
    /// The server cannot be reached.
    ServerUnreachable,
}

impl ReadOnlyCause {
    /// The cause in words.
    pub fn describe(self) -> &'static str {
        match self {
            ReadOnlyCause::SessionNotFound => "session not found on server",
            ReadOnlyCause::ServerUnreachable => "server unreachable",
        }
    }

    /// The cause a failed read of the session shows, if it shows one.
    ///
    /// A 404 with an error body is the server answering that it does not
    /// have the session. Other refusals say nothing about the session.
    pub fn of_failed_read(error: &RuntimeApiError) -> Option<Self> {
        match error {
            RuntimeApiError::Refused { status, .. } if *status == StatusCode::NOT_FOUND => {
                Some(ReadOnlyCause::SessionNotFound)
            }
            error if is_unreachable(error) => Some(ReadOnlyCause::ServerUnreachable),
            _ => None,
        }
    }
}

/// What the watch last heard of the watched session from the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionOnServer {
    Found,
    NotFound,
    /// The server could not be reached from the given time on.
    Unreachable {
        since: Instant,
    },
}

/// The read-only cause after the watch hears the given answer, starting
/// from the current cause.
///
/// A session that is found takes prompts again, and one the server does not
/// have is read-only at once. An unreachable server makes the session
/// read-only only once it has been unreachable for
/// [`UNREACHABLE_BEFORE_READ_ONLY`]. A session already read-only stays so,
/// and the cause becomes the unreachable server.
fn read_only_cause_after(
    current: Option<ReadOnlyCause>,
    heard: SessionOnServer,
    now: Instant,
) -> Option<ReadOnlyCause> {
    match heard {
        SessionOnServer::Found => None,
        SessionOnServer::NotFound => Some(ReadOnlyCause::SessionNotFound),
        SessionOnServer::Unreachable { since }
            if current.is_some()
                || now.saturating_duration_since(since) >= UNREACHABLE_BEFORE_READ_ONLY =>
        {
            Some(ReadOnlyCause::ServerUnreachable)
        }
        SessionOnServer::Unreachable { .. } => current,
    }
}

/// The watched session and the flag that stops the watch.
struct Watch {
    session: SessionId,
    stop: Arc<AtomicBool>,
}

static WATCH: Mutex<Option<Watch>> = Mutex::new(None);
/// How many claiming observers the watched session has.
static CLAIMANTS: AtomicUsize = AtomicUsize::new(0);
/// Whether a turn of this CLI claims the watched session.
static IS_CLAIMED_BY_THIS_CLI: AtomicBool = AtomicBool::new(false);
/// Why the watched session takes no prompts, if it takes none.
static READ_ONLY_CAUSE: Mutex<Option<ReadOnlyCause>> = Mutex::new(None);
/// What the watch knows about the watched session's runs.
static RUNS: Mutex<SessionRuns> = Mutex::new(SessionRuns::new());

/// The most runs a list filled by [`remember`] holds.
const RUNS_REMEMBERED: usize = 64;
/// The most notes the watch keeps for the prompt.
const NOTES_KEPT: usize = 32;

/// A note on the watched session for the prompt to show, such as an
/// observer coming or going.
struct NoteForThePrompt {
    /// Where the note's event is on the session's stream.
    seq: SequenceNumber,
    /// The observer the event is about.
    observer: Option<ObserverId>,
    text: String,
}

impl NoteForThePrompt {
    fn is_about_this_cli(&self) -> bool {
        self.observer
            .as_ref()
            .is_some_and(crate::api::session_events::is_observer_of_this_cli)
    }
}

/// The watch's record of the watched session's runs: this CLI's, other
/// clients', and the ones the REPL has not shown yet.
struct SessionRuns {
    /// The session the runs are on.
    session: Option<SessionId>,
    /// Runs of other clients the REPL has not shown yet, oldest first.
    unshown: VecDeque<AcceptedRun>,
    /// Runs accepted while a turn of this CLI claimed the session.
    accepted_during_turn: Vec<AcceptedRun>,
    /// Runs the conversation already has, newest last.
    in_conversation: VecDeque<RunId>,
    /// Runs the watch has seen end, newest last.
    ended: VecDeque<RunId>,
    /// A run to show only once it has ended.
    shown_once_ended: Option<RunId>,
    /// Runs this CLI sent detached and stopped reading, newest last.
    detached_by_this_cli: VecDeque<RunId>,
    /// Notes the prompt has not shown yet, oldest first.
    notes_for_the_prompt: VecDeque<NoteForThePrompt>,
    /// The last event of the session the conversation has read.
    conversation_read_through: Option<SessionEventRef>,
}

impl SessionRuns {
    const fn new() -> Self {
        Self {
            session: None,
            unshown: VecDeque::new(),
            accepted_during_turn: Vec::new(),
            in_conversation: VecDeque::new(),
            ended: VecDeque::new(),
            shown_once_ended: None,
            detached_by_this_cli: VecDeque::new(),
            notes_for_the_prompt: VecDeque::new(),
            conversation_read_through: None,
        }
    }

    /// Clears everything and starts again on the given session.
    ///
    /// The runs the conversation has are kept, since a run id is unique
    /// across sessions.
    fn start_over(&mut self, session: Option<SessionId>) {
        let in_conversation = std::mem::take(&mut self.in_conversation);
        *self = Self::new();
        self.session = session;
        self.in_conversation = in_conversation;
    }

    /// Adds a run to the unshown runs, unless the conversation has it or
    /// it is already there.
    fn add_unshown(&mut self, run: AcceptedRun) {
        if !self.in_conversation.contains(&run.run_id)
            && !self
                .unshown
                .iter()
                .any(|unshown| unshown.run_id == run.run_id)
        {
            self.unshown.push_back(run);
        }
    }

    /// Notes a run accepted on the given session.
    ///
    /// A run on another session, or one the conversation has, is skipped.
    ///
    /// While a turn of this CLI claims the session, the run waits until the
    /// turn ends ([`Self::end_turn`]). This CLI learns its own run's id only
    /// when the server answers the start, so it cannot tell its run apart yet.
    ///
    /// Otherwise the run joins the unshown runs.
    fn note_accepted(&mut self, session: &SessionId, run: AcceptedRun) {
        if self.session.as_ref() != Some(session) || self.in_conversation.contains(&run.run_id) {
            return;
        }
        if IS_CLAIMED_BY_THIS_CLI.load(Ordering::Relaxed) {
            if !self.accepted_during_turn.contains(&run) {
                self.accepted_during_turn.push(run);
            }
        } else {
            self.add_unshown(run);
        }
    }

    /// A run on the given session ended.
    fn note_ended(&mut self, session: &SessionId, run: RunId) {
        if self.session.as_ref() != Some(session) {
            return;
        }
        remember(&mut self.ended, run);
        if self.shown_once_ended == Some(run) {
            self.shown_once_ended = None;
        }
    }

    /// Notes a run the conversation has. That is this CLI's own run, or one
    /// the REPL followed to its ending.
    fn note_in_conversation(&mut self, run: RunId) {
        remember(&mut self.in_conversation, run);
        self.accepted_during_turn
            .retain(|accepted| accepted.run_id != run);
        self.unshown.retain(|unshown| unshown.run_id != run);
    }

    /// Ends this CLI's turn.
    ///
    /// Runs accepted during the turn that the conversation does not have
    /// belong to other clients, so they join the unshown runs.
    fn end_turn(&mut self) {
        for run in std::mem::take(&mut self.accepted_during_turn) {
            self.add_unshown(run);
        }
    }

    /// Queues a run to show once it ends. The REPL stopped following the
    /// run before it ended.
    ///
    /// The run goes first in line, since every run noted since started
    /// after it. A run that has already ended can be shown at once.
    fn show_once_ended(&mut self, run: AcceptedRun) {
        self.unshown.retain(|unshown| unshown.run_id != run.run_id);
        self.unshown.push_front(run);
        self.shown_once_ended = (!self.ended.contains(&run.run_id)).then_some(run.run_id);
    }

    /// Drops the unshown runs that started before a gap, since the server
    /// no longer holds their events and they cannot be shown whole.
    ///
    /// A run this CLI sent detached gets a note for the prompt.
    fn drop_runs_started_before_gap(&mut self, resumed_at: u64) {
        let (gone, kept): (VecDeque<AcceptedRun>, VecDeque<AcceptedRun>) =
            std::mem::take(&mut self.unshown)
                .into_iter()
                .partition(|run| run.accepted_event.seq.get() + 1 < resumed_at);
        self.unshown = kept;
        for run in gone {
            if self.shown_once_ended == Some(run.run_id) {
                self.shown_once_ended = None;
            }
            if !self.detached_by_this_cli.contains(&run.run_id) {
                continue;
            }
            self.keep_note_for_the_prompt(NoteForThePrompt {
                seq: SequenceNumber::try_from(resumed_at).unwrap_or(SequenceNumber::FIRST),
                observer: None,
                text: "Your detached run is no longer on the server, so its answer can't be shown."
                    .to_owned(),
            });
        }
    }

    /// Keeps a note for the prompt when an observer comes or goes, or
    /// nothing claims a run any more.
    ///
    /// Events of runs outside the conversation are skipped, because the
    /// REPL shows those notes when it follows the run.
    fn keep_note(&mut self, event: &SessionEvent) {
        if self.session.as_ref() != Some(&event.session_id)
            || event
                .run_id
                .is_some_and(|run| !self.in_conversation.contains(&run))
        {
            return;
        }
        let SessionEventPayload::Lifecycle(lifecycle) = &event.payload else {
            return;
        };
        let observer = match lifecycle {
            LifecycleEvent::ObserverAttached { observer, .. }
            | LifecycleEvent::ObserverDetached { observer, .. } => Some(observer.id.clone()),
            LifecycleEvent::ClaimsExhausted | LifecycleEvent::LivenessDecided { .. } => None,
            _ => return,
        };
        let Some(text) = crate::ui::session_notes::lifecycle_note(
            event,
            crate::ui::session_notes::NoteScope::Watch,
        ) else {
            return;
        };
        self.keep_note_for_the_prompt(NoteForThePrompt {
            seq: event.seq,
            observer,
            text,
        });
    }

    fn keep_note_for_the_prompt(&mut self, note: NoteForThePrompt) {
        if self.notes_for_the_prompt.len() == NOTES_KEPT {
            self.notes_for_the_prompt.pop_front();
        }
        self.notes_for_the_prompt.push_back(note);
    }

    /// Whether a note is waiting that is not about this CLI's own
    /// observers.
    fn has_note_to_show(&self) -> bool {
        self.notes_for_the_prompt
            .iter()
            .any(|note| !note.is_about_this_cli())
    }

    /// The run the prompt can hand off to now.
    fn run_to_hand_off_to(&self) -> Option<RunId> {
        self.unshown
            .front()
            .map(|run| run.run_id)
            .filter(|run| self.shown_once_ended != Some(*run))
    }
}

/// Adds a run to a list if it is not there yet. Drops the oldest run once
/// the list holds [`RUNS_REMEMBERED`].
fn remember(runs: &mut VecDeque<RunId>, run: RunId) {
    if runs.contains(&run) {
        return;
    }
    if runs.len() == RUNS_REMEMBERED {
        runs.pop_front();
    }
    runs.push_back(run);
}

fn with_runs<T>(change: impl FnOnce(&mut SessionRuns) -> T) -> Option<T> {
    RUNS.lock().ok().map(|mut runs| change(&mut runs))
}

/// Changes what the watch knows about the session's runs, unless the watch
/// with the given stop flag was stopped.
///
/// The flag is read under the lock, and [`watch`] and [`stop`] set it before
/// they take the lock to start over, so a watch that was replaced never
/// changes what its successor knows.
fn with_runs_of_watch<T>(
    stop: &AtomicBool,
    change: impl FnOnce(&mut SessionRuns) -> T,
) -> Option<T> {
    change_unless_stopped(&RUNS, stop, change)
}

fn change_unless_stopped<T>(
    runs: &Mutex<SessionRuns>,
    stop: &AtomicBool,
    change: impl FnOnce(&mut SessionRuns) -> T,
) -> Option<T> {
    let mut runs = runs.lock().ok()?;
    if stop.load(Ordering::Relaxed) {
        return None;
    }
    Some(change(&mut runs))
}

/// Watches the given session until [`stop`], replacing any earlier watch.
///
/// The watch reads the session after the given event, so it sees every run
/// that started since and every ending since. With none given, it reads
/// from the session's newest event.
///
/// With a cause given, the session starts read-only, until the watch finds
/// it on the server. Calling it again for the session already watched
/// changes only that.
pub fn watch(
    client: RuntimeClient,
    session: SessionId,
    read_after: Option<SessionEventRef>,
    read_only: Option<ReadOnlyCause>,
) {
    let Ok(mut watch) = WATCH.lock() else {
        return;
    };
    if watch.as_ref().is_some_and(|watch| watch.session == session) {
        if read_only.is_some() {
            set_read_only_cause(read_only);
        }
        return;
    }
    if let Some(old) = watch.take() {
        old.stop.store(true, Ordering::Relaxed);
    }
    CLAIMANTS.store(0, Ordering::Relaxed);
    set_read_only_cause(read_only);
    with_runs(|runs| {
        runs.start_over(Some(session.clone()));
        runs.conversation_read_through = read_after;
    });
    let stop = Arc::new(AtomicBool::new(false));
    *watch = Some(Watch {
        session: session.clone(),
        stop: Arc::clone(&stop),
    });
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        runtime.block_on(follow_session(client, session, read_after, stop));
    });
}

/// Stops watching, for example when the conversation changes.
pub fn stop() {
    if let Some(old) = WATCH.lock().ok().and_then(|mut watch| watch.take()) {
        old.stop.store(true, Ordering::Relaxed);
    }
    CLAIMANTS.store(0, Ordering::Relaxed);
    set_read_only_cause(None);
    with_runs(|runs| runs.start_over(None));
    repaint_status_line();
}

/// Takes the notes waiting for the prompt, oldest first, leaving out the
/// ones about this CLI's own observers.
pub fn take_notes_for_the_prompt() -> Vec<String> {
    with_runs(|runs| {
        std::mem::take(&mut runs.notes_for_the_prompt)
            .into_iter()
            .filter(|note| !note.is_about_this_cli())
            .map(|note| note.text)
            .collect()
    })
    .unwrap_or_default()
}

/// Drops the notes on events up to the given one. The REPL followed the
/// session that far, and showed those notes as it went.
pub fn drop_notes_through(seq: SequenceNumber) {
    with_runs(|runs| runs.notes_for_the_prompt.retain(|note| note.seq > seq));
}

/// Takes the oldest unshown run of another client, with its session.
///
/// The run leaves the unshown runs, so the watch does not ask to show it
/// again.
pub fn take_first_unshown_run_of_another_client() -> Option<(SessionId, AcceptedRun)> {
    with_runs(|runs| {
        let run = runs.unshown.pop_front()?;
        Some((runs.session.clone()?, run))
    })
    .flatten()
}

/// Records a run the conversation has, so the watch never asks to show it.
///
/// That is a run this CLI started, the newest run of a session it took
/// control of, or a run the REPL followed to its ending.
pub fn note_run_in_conversation(run: RunId) {
    with_runs(|runs| runs.note_in_conversation(run));
}

/// Whether the conversation has the given run.
pub fn is_in_conversation(run: RunId) -> bool {
    with_runs(|runs| runs.in_conversation.contains(&run)).unwrap_or(false)
}

/// Records a run this CLI sent detached and stopped reading, so the REPL
/// shows it as this CLI's own.
pub fn note_detached_run_of_this_cli(run: RunId) {
    with_runs(|runs| remember(&mut runs.detached_by_this_cli, run));
}

/// Whether the given run is one this CLI sent detached and stopped reading.
pub fn is_detached_run_of_this_cli(run: RunId) -> bool {
    with_runs(|runs| runs.detached_by_this_cli.contains(&run)).unwrap_or(false)
}

/// Queues a run the REPL stopped following before it ended, so the prompt
/// hands off to it once it ends.
///
/// The run is another client's, or one this CLI sent detached.
pub fn show_once_ended(run: AcceptedRun) {
    with_runs(|runs| runs.show_once_ended(run));
}

/// Records that the conversation has read the watched session through the
/// given event. A record of an earlier event changes nothing.
pub fn note_conversation_read_through(event: SessionEventRef) {
    with_runs(|runs| {
        if runs
            .conversation_read_through
            .is_none_or(|known| known.seq < event.seq)
        {
            runs.conversation_read_through = Some(event);
        }
    });
}

/// The last event of the given session the conversation has read, when
/// the watch follows that session: where the watch started, or a later
/// event the conversation read since.
pub fn conversation_read_through(session: &SessionId) -> Option<SessionEventRef> {
    with_runs(|runs| {
        runs.conversation_read_through
            .filter(|_| runs.session.as_ref() == Some(session))
    })
    .flatten()
}

/// Whether the given run waits to be shown once it ends.
pub fn is_shown_once_ended(run: RunId) -> bool {
    with_runs(|runs| runs.shown_once_ended == Some(run)).unwrap_or(false)
}

/// The session being watched.
pub fn watched_session() -> Option<SessionId> {
    WATCH
        .lock()
        .ok()
        .and_then(|watch| watch.as_ref().map(|watch| watch.session.clone()))
}

/// Records whether a turn of this CLI claims the watched session.
pub fn set_claimed_by_this_cli(is_claimed: bool) {
    with_runs(|runs| {
        IS_CLAIMED_BY_THIS_CLI.store(is_claimed, Ordering::Relaxed);
        if !is_claimed {
            runs.end_turn();
        }
    });
}

/// Who claims the watched session, if anyone does.
///
/// Once this CLI's turn is over, its claim counts as another client's until
/// the server lets go of it.
pub fn claim() -> Option<SessionClaim> {
    if IS_CLAIMED_BY_THIS_CLI.load(Ordering::Relaxed) {
        Some(SessionClaim::ThisCli)
    } else if CLAIMANTS.load(Ordering::Relaxed) > 0 {
        Some(SessionClaim::AnotherClient)
    } else {
        None
    }
}

/// Follows the session after the given event until the given flag is set.
///
/// Keeps [`CLAIMANTS`] equal to the session's count of claiming observers.
/// The count starts from the server's answer, read again after a gap. Then
/// each claiming observer that attaches or detaches on the stream after
/// that answer moves it up or down. Notes for the prompt are kept only for
/// events after that answer too, so a watch that reads older events does
/// not report them as news.
///
/// Notes the runs other clients start on the session. While one waits to
/// be shown, asks the prompt to hand off to it
/// ([`ask_for_handoff_when_idle`]).
///
/// When the stream ends, reads the session again and reopens the stream
/// after the last event read.
///
/// Keeps the session's read-only cause ([`read_only_cause_after`]) from
/// what the reads of the session, and the stream's reopens, hear from the
/// server. Once the stream reopens after the server was unreachable, the
/// session is read again to learn whether the server still has it.
async fn follow_session(
    client: RuntimeClient,
    session: SessionId,
    mut read_after: Option<SessionEventRef>,
    stop: Arc<AtomicBool>,
) {
    let mut last_ask: Option<(Option<RunId>, Instant)> = None;
    let mut unreachable_since: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let summary = match client.session(&session).await {
            Ok(summary) => summary,
            Err(error) => {
                match ReadOnlyCause::of_failed_read(&error) {
                    // The server holds no run of the session, as after it
                    // restarts, so none of the runs waiting to be shown can
                    // be read. The session is read again in case a run
                    // starts on it. The stream then opens after the last
                    // event read, and if the server no longer has that
                    // event, it starts with a gap.
                    Some(ReadOnlyCause::SessionNotFound) => {
                        unreachable_since = None;
                        note_session_on_server(&stop, SessionOnServer::NotFound);
                        with_runs_of_watch(&stop, |runs| {
                            runs.drop_runs_started_before_gap(u64::MAX);
                        });
                    }
                    Some(ReadOnlyCause::ServerUnreachable) => {
                        let since = *unreachable_since.get_or_insert_with(Instant::now);
                        note_session_on_server(&stop, SessionOnServer::Unreachable { since });
                    }
                    None => {
                        tracing::debug!(%error, %session, "could not read the watched session");
                    }
                }
                ask_for_handoff_when_idle(&mut last_ask);
                tokio::time::sleep(READ_AGAIN_AFTER).await;
                continue;
            }
        };
        unreachable_since = None;
        note_session_on_server(&stop, SessionOnServer::Found);
        set_claimants(&stop, summary.observers.claiming);
        let mut newest_counted = summary.latest_event.map(|event| event.seq);
        let opened = SessionEventStream::open(
            client.clone(),
            session.clone(),
            read_after.or(summary.latest_event),
            ObserverRole::Watcher,
            crate::api::session_events::ReopenPolicy::UntilRefused,
        )
        .await;
        let mut events = match opened {
            Ok(events) => events,
            Err(error) => {
                tracing::debug!(%error, %session, "could not open the watched session's stream");
                tokio::time::sleep(READ_AGAIN_AFTER).await;
                continue;
            }
        };
        let mut handoff_checks = tokio::time::interval(HANDOFF_CHECK_EVERY);
        loop {
            let item = tokio::select! {
                biased;
                () = wait_for_cancel(&stop) => return,
                _ = handoff_checks.tick() => {
                    ask_for_handoff_when_idle(&mut last_ask);
                    match events.unreachable_since() {
                        Some(since) => {
                            note_session_on_server(&stop, SessionOnServer::Unreachable { since });
                        }
                        // The stream reached the server again, so read the
                        // session again to learn whether the server has it.
                        None if read_only_cause() == Some(ReadOnlyCause::ServerUnreachable) => {
                            read_after = events.last_seen();
                            break;
                        }
                        None => {}
                    }
                    continue;
                }
                item = events.next() => item,
            };
            match item {
                Some(Ok(SessionStreamItem::Recorded(event))) => {
                    note_run(&stop, &event);
                    if newest_counted.is_some_and(|newest| event.seq <= newest) {
                        continue;
                    }
                    if let Some(claimants) =
                        claimants_after(&event, CLAIMANTS.load(Ordering::Relaxed))
                    {
                        set_claimants(&stop, claimants);
                    }
                    with_runs_of_watch(&stop, |runs| runs.keep_note(&event));
                }
                Some(Ok(SessionStreamItem::Unreadable(_))) => {}
                Some(Ok(SessionStreamItem::Gap { resumed_at })) => {
                    with_runs_of_watch(&stop, |runs| {
                        runs.drop_runs_started_before_gap(resumed_at);
                    });
                    // The gap may have taken observers attaching or
                    // detaching, so the count starts again from the
                    // server's answer, as when the stream opened.
                    let summary = tokio::select! {
                        biased;
                        () = wait_for_cancel(&stop) => return,
                        summary = client.session(&session) => summary,
                    };
                    if let Ok(summary) = summary {
                        set_claimants(&stop, summary.observers.claiming);
                        newest_counted = summary.latest_event.map(|event| event.seq);
                    }
                }
                Some(Ok(SessionStreamItem::ServerShuttingDown) | Err(_)) | None => {
                    read_after = events.last_seen();
                    tokio::time::sleep(READ_AGAIN_AFTER).await;
                    break;
                }
            }
        }
    }
}

/// Records what the watch heard of the watched session from the server,
/// unless the watch was stopped.
///
/// The watch starts only once a run has gone on the session, or once a
/// resume has read the session, so a session the server answers it does
/// not have is one it had and no longer has, as after it restarts. The
/// prompt is told when the read-only cause changes, and the session can
/// come back, for example when another client starts a run on it.
fn note_session_on_server(stop: &AtomicBool, heard: SessionOnServer) {
    if stop.load(Ordering::Relaxed) {
        return;
    }
    let Ok(mut cause) = READ_ONLY_CAUSE.lock() else {
        return;
    };
    let next = read_only_cause_after(*cause, heard, Instant::now());
    if next == *cause {
        return;
    }
    *cause = next;
    drop(cause);
    let text = match next {
        Some(next) => format!(
            "read-only: {}. Commands still work; /clear starts a new conversation.",
            next.describe()
        ),
        None => "The remote session is available again; prompts can be sent.".to_owned(),
    };
    with_runs(|runs| {
        // No followed run shows this note, so it sits past every event.
        runs.keep_note_for_the_prompt(NoteForThePrompt {
            seq: SequenceNumber::try_from(u64::MAX).unwrap_or(SequenceNumber::FIRST),
            observer: None,
            text,
        });
    });
    repaint_status_line();
}

fn set_read_only_cause(read_only: Option<ReadOnlyCause>) {
    if let Ok(mut cause) = READ_ONLY_CAUSE.lock() {
        *cause = read_only;
    }
}

/// Why the watched session takes no prompts, if it takes none.
pub fn read_only_cause() -> Option<ReadOnlyCause> {
    READ_ONLY_CAUSE.lock().ok().and_then(|cause| *cause)
}

/// Why the given session takes no prompts, when the watch follows it and
/// it takes none.
pub fn read_only_cause_of(session: &SessionId) -> Option<ReadOnlyCause> {
    read_only_cause().filter(|_| watched_session().as_ref() == Some(session))
}

/// Notes a run's acceptance or ending.
fn note_run(stop: &AtomicBool, event: &SessionEvent) {
    let Some(run) = event.run_id else {
        return;
    };
    if matches!(
        event.payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
    ) {
        let run = AcceptedRun {
            run_id: run,
            accepted_event: SessionEventRef::from(event),
        };
        with_runs_of_watch(stop, |runs| runs.note_accepted(&event.session_id, run));
    } else if event.ends_run() {
        with_runs_of_watch(stop, |runs| runs.note_ended(&event.session_id, run));
    }
}

/// Asks the prompt to hand off to the next unshown run of another client,
/// or to show the notes waiting for it.
///
/// Asks only while the REPL waits at the prompt, with the input line empty
/// or unchanged for [`HANDOFF_AFTER_TYPING_STOPS`]. If the prompt has not
/// acted after [`ASK_AGAIN_AFTER`], asks again.
fn ask_for_handoff_when_idle(last_ask: &mut Option<(Option<RunId>, Instant)>) {
    // A run to show comes first. Otherwise the prompt is handed off to show
    // the notes waiting for it.
    let Some(run) = with_runs(|runs| {
        runs.run_to_hand_off_to()
            .map(Some)
            .or_else(|| runs.has_note_to_show().then_some(None))
    })
    .flatten() else {
        return;
    };
    if !crate::ui::state::is_readline_active() || crate::ui::state::is_processing() {
        return;
    }
    if last_ask.is_some_and(|(asked_for, at)| asked_for == run && at.elapsed() < ASK_AGAIN_AFTER) {
        return;
    }
    let Some((line, unchanged_for)) = crate::ui::prompt_handoff::line_and_time_since_last_edit()
    else {
        return;
    };
    if !line.is_empty() && unchanged_for < HANDOFF_AFTER_TYPING_STOPS {
        return;
    }
    if crate::ui::prompt_handoff::ask(line) {
        *last_ask = Some((run, Instant::now()));
    }
}

/// The count of claiming observers after the given event, starting from
/// the count before it. A reset of the session's observers leaves none.
///
/// `None` when the event does not change a claim.
fn claimants_after(event: &SessionEvent, claimants: usize) -> Option<usize> {
    match &event.payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserversReset) => Some(0),
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached { observer, .. })
            if observer.kind == ObserverKind::Claiming =>
        {
            Some(claimants + 1)
        }
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached { observer, .. })
            if observer.kind == ObserverKind::Claiming =>
        {
            Some(claimants.saturating_sub(1))
        }
        _ => None,
    }
}

/// Sets [`CLAIMANTS`] unless the watch was stopped, and repaints the
/// status line when the count changes.
fn set_claimants(stop: &AtomicBool, claimants: usize) {
    if stop.load(Ordering::Relaxed) {
        return;
    }
    if CLAIMANTS.swap(claimants, Ordering::Relaxed) != claimants {
        repaint_status_line();
    }
}

/// Redraws the status line while the REPL waits at the prompt. During a
/// turn, the turn's animation redraws it.
fn repaint_status_line() {
    if crate::ui::state::is_readline_active() && !crate::ui::state::is_processing() {
        crate::ui::status_bar::update_status_bar();
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_fixtures::{CannedResponse, serve_responses};

    /// Held by each test that runs a watch, since a watch writes the
    /// module's statics.
    static WATCH_STATICS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// An observer id that no test stream reads as its own.
    const OBSERVER_OF_ANOTHER_CLIENT: &str = "ob_00000000000000000000000000000a11";

    fn observer_event(change: &str, kind: &str) -> SessionEvent {
        serde_json::from_value(json!({
            "session_id": "cs_1",
            "id": "0193b1a0-0000-7000-8000-0000000000aa",
            "seq": 3,
            "at": 1_765_195_200_000_u64,
            "payload": { "kind": "lifecycle", "event": {
                "type": change,
                "observer": { "id": OBSERVER_OF_ANOTHER_CLIENT, "kind": kind, "presence": true },
                "because": "released",
            } },
        }))
        .expect("a session event")
    }

    fn run(n: u8) -> RunId {
        format!("0193b1a0-0000-7000-8000-0000000000{n:02x}")
            .parse()
            .expect("a run id")
    }

    /// The given run, accepted at a sequence number ten times its own.
    fn accepted(n: u8) -> AcceptedRun {
        AcceptedRun {
            run_id: run(n),
            accepted_event: serde_json::from_value(json!({
                "id": format!("0193b1a0-0000-7000-8000-0000000001{n:02x}"),
                "seq": u64::from(n) * 10,
            }))
            .expect("an event ref"),
        }
    }

    fn unshown_runs(runs: &SessionRuns) -> Vec<RunId> {
        runs.unshown.iter().map(|run| run.run_id).collect()
    }

    fn session(name: &str) -> SessionId {
        SessionId::new(name).expect("a session id")
    }

    fn event_on_run(mut event: SessionEvent, run: Option<RunId>) -> SessionEvent {
        event.run_id = run;
        event
    }

    #[test]
    fn notes_are_kept_for_the_prompt_unless_a_followed_run_shows_them() {
        let mut runs = SessionRuns::new();
        runs.start_over(Some(session("cs_1")));
        runs.note_in_conversation(run(1));

        // An observer on the session, or on a run the conversation has.
        runs.keep_note(&observer_event("observer_attached", "collecting"));
        runs.keep_note(&event_on_run(
            observer_event("observer_detached", "claiming"),
            Some(run(1)),
        ));
        // On another client's run the REPL has yet to follow.
        runs.keep_note(&event_on_run(
            observer_event("observer_attached", "claiming"),
            Some(run(2)),
        ));
        let texts: Vec<&str> = runs
            .notes_for_the_prompt
            .iter()
            .map(|note| note.text.as_str())
            .collect();
        assert_eq!(
            texts,
            [
                "an observer attached, someone present",
                "a claiming observer detached (released)"
            ]
        );
        assert!(runs.has_note_to_show());
    }

    #[test]
    fn a_note_on_another_session_is_not_kept() {
        let mut runs = SessionRuns::new();
        runs.start_over(Some(session("cs_2")));
        runs.keep_note(&observer_event("observer_attached", "collecting"));
        assert!(!runs.has_note_to_show());
    }

    #[test]
    fn unshown_runs_are_kept_until_the_conversation_has_them() {
        let mut runs = SessionRuns::new();
        runs.start_over(Some(session("cs_1")));
        runs.note_in_conversation(run(1));
        runs.note_accepted(&session("cs_1"), accepted(1));
        assert!(runs.unshown.is_empty(), "a run the conversation has");
        runs.note_accepted(&session("cs_2"), accepted(2));
        assert!(runs.unshown.is_empty(), "a run of another session");
        runs.note_accepted(&session("cs_1"), accepted(3));
        runs.note_accepted(&session("cs_1"), accepted(4));
        runs.note_ended(&session("cs_1"), run(3));
        assert_eq!(
            runs.run_to_hand_off_to(),
            Some(run(3)),
            "kept after it ends"
        );
        runs.note_in_conversation(run(3));
        runs.note_accepted(&session("cs_1"), accepted(5));
        assert_eq!(
            unshown_runs(&runs),
            vec![run(4), run(5)],
            "a run accepted while another is followed is kept"
        );
        runs.note_accepted(&session("cs_1"), accepted(3));
        assert_eq!(
            runs.run_to_hand_off_to(),
            Some(run(4)),
            "its acceptance read late"
        );
    }

    #[test]
    fn a_stopped_watch_leaves_the_runs_of_its_successor_alone() {
        let mut successor_runs = SessionRuns::new();
        successor_runs.start_over(Some(session("cs_1")));
        successor_runs.add_unshown(accepted(1));
        let runs = Mutex::new(successor_runs);
        let drop_every_run = |runs: &mut SessionRuns| runs.drop_runs_started_before_gap(u64::MAX);

        let stopped_watch = AtomicBool::new(true);
        assert!(change_unless_stopped(&runs, &stopped_watch, drop_every_run).is_none());
        assert_eq!(unshown_runs(&runs.lock().unwrap()), vec![run(1)]);

        let current_watch = AtomicBool::new(false);
        assert!(change_unless_stopped(&runs, &current_watch, drop_every_run).is_some());
        assert!(unshown_runs(&runs.lock().unwrap()).is_empty());
    }

    #[test]
    fn a_gap_drops_the_runs_whose_events_it_took() {
        let mut runs = SessionRuns::new();
        runs.start_over(Some(session("cs_1")));
        runs.note_accepted(&session("cs_1"), accepted(1));
        remember(&mut runs.detached_by_this_cli, run(2));
        runs.note_accepted(&session("cs_1"), accepted(2));
        runs.note_accepted(&session("cs_1"), accepted(3));

        // The server holds events from 21 on: the run accepted at 20 can
        // still be read from its first event after that.
        runs.drop_runs_started_before_gap(21);
        assert_eq!(unshown_runs(&runs), vec![run(2), run(3)]);
        assert!(!runs.has_note_to_show());

        runs.drop_runs_started_before_gap(25);
        assert_eq!(unshown_runs(&runs), vec![run(3)]);
        assert_eq!(
            runs.notes_for_the_prompt
                .iter()
                .map(|note| note.text.as_str())
                .collect::<Vec<_>>(),
            ["Your detached run is no longer on the server, so its answer can't be shown."]
        );
    }

    #[test]
    fn a_session_the_server_no_longer_holds_drops_every_run_waiting_to_be_shown() {
        let mut runs = SessionRuns::new();
        runs.start_over(Some(session("cs_1")));
        remember(&mut runs.detached_by_this_cli, run(1));
        runs.note_accepted(&session("cs_1"), accepted(1));
        runs.note_accepted(&session("cs_1"), accepted(3));

        runs.drop_runs_started_before_gap(u64::MAX);

        assert!(runs.unshown.is_empty());
        // A later run that the REPL follows does not take the note with it.
        let followed_through = SequenceNumber::try_from(1_000).expect("not zero");
        runs.notes_for_the_prompt
            .retain(|note| note.seq > followed_through);
        assert!(runs.has_note_to_show());
    }

    #[test]
    fn starting_over_keeps_the_runs_the_conversation_has() {
        let mut runs = SessionRuns::new();
        runs.note_in_conversation(run(1));
        runs.start_over(Some(session("cs_1")));
        runs.note_accepted(&session("cs_1"), accepted(1));
        assert!(runs.unshown.is_empty());
    }

    #[test]
    fn a_run_accepted_during_a_turn_is_another_clients_unless_the_turn_started_it() {
        let mut runs = SessionRuns::new();
        runs.start_over(Some(session("cs_1")));
        runs.accepted_during_turn = vec![accepted(1), accepted(2)];
        runs.note_in_conversation(run(1));
        runs.end_turn();
        assert_eq!(unshown_runs(&runs), vec![run(2)]);
    }

    #[test]
    fn a_run_shown_once_ended_waits_for_an_ending_not_already_seen() {
        let mut runs = SessionRuns::new();
        runs.start_over(Some(session("cs_1")));
        runs.show_once_ended(accepted(1));
        assert_eq!(runs.run_to_hand_off_to(), None, "still going");
        runs.note_ended(&session("cs_1"), run(1));
        assert_eq!(runs.run_to_hand_off_to(), Some(run(1)));

        runs.note_ended(&session("cs_1"), run(2));
        runs.show_once_ended(accepted(2));
        assert_eq!(
            runs.run_to_hand_off_to(),
            Some(run(2)),
            "its ending came before it was stopped"
        );
    }

    fn session_summary_with_claimants(claiming: usize, latest_seq: u64) -> CannedResponse {
        CannedResponse::json(
            200,
            json!({
                "session_id": "cs_1:solo:0",
                "agent": "solo",
                "state": "idle",
                "latest_event": {
                    "id": format!("0193b1a0-0000-7000-8000-{latest_seq:012}"),
                    "seq": latest_seq,
                },
                "observers": { "claiming": claiming },
            }),
        )
    }

    #[tokio::test]
    async fn a_gap_reads_the_claimant_count_again() {
        let _statics = WATCH_STATICS.lock().await;
        // The gap took the attach of two claiming observers, so only the
        // session read after it can count them.
        let gap = "event: gap\ndata: {\"resumed_at\":5}\n\n".to_owned();
        let (address, _) = serve_responses(vec![
            session_summary_with_claimants(0, 2),
            CannedResponse::sse_left_open(gap),
            session_summary_with_claimants(2, 5),
        ])
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let stop = Arc::new(AtomicBool::new(false));
        let watch = tokio::spawn(follow_session(
            crate::test_fixtures::runtime_client(config),
            session("cs_1:solo:0"),
            None,
            Arc::clone(&stop),
        ));

        let counted = tokio::time::timeout(Duration::from_secs(5), async {
            while CLAIMANTS.load(Ordering::Relaxed) != 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        stop.store(true, Ordering::Relaxed);
        let _ = watch.await;
        CLAIMANTS.store(0, Ordering::Relaxed);

        assert!(counted.is_ok(), "the count after the gap is the server's");
    }

    #[tokio::test]
    async fn a_session_the_server_no_longer_has_is_gone_until_it_has_it_again() {
        let _statics = WATCH_STATICS.lock().await;
        let not_found = CannedResponse::json(
            404,
            json!({ "error": { "message": "no session", "type": "not_found" } }),
        );
        let (address, _) = serve_responses(vec![
            not_found,
            session_summary_with_claimants(0, 2),
            CannedResponse::sse_left_open(String::new()),
        ])
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let stop = Arc::new(AtomicBool::new(false));
        let watch = tokio::spawn(follow_session(
            crate::test_fixtures::runtime_client(config),
            session("cs_1:solo:0"),
            None,
            Arc::clone(&stop),
        ));
        let becomes = |cause: Option<ReadOnlyCause>| async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                while read_only_cause() != cause {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok()
        };

        let was_gone = becomes(Some(ReadOnlyCause::SessionNotFound)).await;
        let came_back = becomes(None).await;
        stop.store(true, Ordering::Relaxed);
        let _ = watch.await;

        assert!(was_gone, "a 404 makes the session read-only");
        assert!(came_back, "the session read again clears it");
    }

    #[tokio::test]
    async fn an_unreachable_server_changes_nothing_at_once() {
        let _statics = WATCH_STATICS.lock().await;
        let cause_after_a_watch_from = |cause: Option<ReadOnlyCause>| async move {
            set_read_only_cause(cause);
            let mut config = crate::test_fixtures::app_config();
            // Nothing listens on the discard port.
            config.api_url = "http://127.0.0.1:9".to_owned();
            let stop = Arc::new(AtomicBool::new(false));
            let watch = tokio::spawn(follow_session(
                crate::test_fixtures::runtime_client(config),
                session("cs_1:solo:0"),
                None,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(300)).await;
            stop.store(true, Ordering::Relaxed);
            watch.abort();
            let _ = watch.await;
            let after = read_only_cause();
            set_read_only_cause(None);
            after
        };

        assert_eq!(
            cause_after_a_watch_from(None).await,
            None,
            "a session that takes prompts waits before it turns read-only"
        );
        assert_eq!(
            cause_after_a_watch_from(Some(ReadOnlyCause::ServerUnreachable)).await,
            Some(ReadOnlyCause::ServerUnreachable),
            "a read-only session stays read-only"
        );
    }

    #[test]
    fn an_unreachable_server_makes_the_session_read_only_only_after_fifteen_seconds() {
        let since = Instant::now();
        let unreachable = SessionOnServer::Unreachable { since };
        assert_eq!(
            read_only_cause_after(None, unreachable, since + Duration::from_secs(14)),
            None,
            "a brief drop changes nothing"
        );
        assert_eq!(
            read_only_cause_after(None, unreachable, since + Duration::from_secs(15)),
            Some(ReadOnlyCause::ServerUnreachable)
        );
        assert_eq!(
            read_only_cause_after(Some(ReadOnlyCause::SessionNotFound), unreachable, since),
            Some(ReadOnlyCause::ServerUnreachable),
            "a session already read-only says why at once"
        );
    }

    #[test]
    fn a_session_not_found_is_read_only_at_once_until_it_is_found() {
        let now = Instant::now();
        assert_eq!(
            read_only_cause_after(None, SessionOnServer::NotFound, now),
            Some(ReadOnlyCause::SessionNotFound)
        );
        assert_eq!(
            read_only_cause_after(
                Some(ReadOnlyCause::ServerUnreachable),
                SessionOnServer::Found,
                now
            ),
            None
        );
    }

    #[test]
    fn a_failed_read_names_its_cause_only_when_it_shows_one() {
        let refused = |status: StatusCode| RuntimeApiError::Refused {
            status,
            message: String::new(),
        };
        assert_eq!(
            ReadOnlyCause::of_failed_read(&refused(StatusCode::NOT_FOUND)),
            Some(ReadOnlyCause::SessionNotFound)
        );
        assert_eq!(
            ReadOnlyCause::of_failed_read(&RuntimeApiError::NoAnswer),
            Some(ReadOnlyCause::ServerUnreachable)
        );
        // A proxy in front of a server that is down answers with a server
        // error.
        assert_eq!(
            ReadOnlyCause::of_failed_read(&refused(StatusCode::BAD_GATEWAY)),
            Some(ReadOnlyCause::ServerUnreachable)
        );
        assert_eq!(
            ReadOnlyCause::of_failed_read(&refused(StatusCode::BAD_REQUEST)),
            None
        );
        assert_eq!(
            ReadOnlyCause::SessionNotFound.describe(),
            "session not found on server"
        );
        assert_eq!(
            ReadOnlyCause::ServerUnreachable.describe(),
            "server unreachable"
        );
    }

    #[test]
    fn only_claiming_observers_change_the_count() {
        assert_eq!(
            claimants_after(&observer_event("observer_attached", "claiming"), 0),
            Some(1)
        );
        assert_eq!(
            claimants_after(&observer_event("observer_detached", "claiming"), 1),
            Some(0)
        );
        assert_eq!(
            claimants_after(&observer_event("observer_detached", "claiming"), 0),
            Some(0)
        );
        assert_eq!(
            claimants_after(&observer_event("observer_attached", "collecting"), 1),
            None
        );
    }

    /// A reset of the session's observers leaves no claimant, whatever the
    /// count before it.
    #[test]
    fn a_reset_of_the_observers_leaves_no_claimant() {
        let reset: SessionEvent = serde_json::from_value(json!({
            "session_id": "cs_1",
            "id": "0193b1a0-0000-7000-8000-000000000001",
            "seq": 7,
            "at": 1_765_195_200_000_u64,
            "payload": { "kind": "lifecycle", "event": { "type": "observers_reset" } },
        }))
        .expect("a session event");
        assert_eq!(claimants_after(&reset, 2), Some(0));
        assert_eq!(claimants_after(&reset, 0), Some(0));
    }
}
