//! The events the CLI has read from each session, in the server's order.
//!
//! A session read again is replayed from here, and the server is asked only
//! for the events after them. The sessions are saved to disk when the CLI
//! exits and when the conversation leaves a session. The saved copy is a
//! cache of the server's journal, loaded the first time this process
//! touches the session.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

use aura_events::run::{LifecycleEvent, SessionEvent, SessionEventPayload, SessionEventRef};
use aura_events::{RunId, SessionId};
use serde::{Deserialize, Serialize};

/// One item of a session's stream as it was read.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReadItem {
    Event(Box<SessionEvent>),
    /// The server no longer held the events before this sequence number.
    Gap {
        resumed_at: u64,
    },
}

/// The items read from each session's stream, starting from the first one the
/// server held, with no holes.
static SESSIONS_READ: LazyLock<Mutex<HashMap<SessionId, Vec<ReadItem>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The sessions read since they were last saved to disk.
static SESSIONS_NOT_SAVED: LazyLock<Mutex<HashSet<SessionId>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// The directory the sessions read are saved in, one file per session.
#[cfg(not(test))]
pub(crate) fn saved_sessions_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".aura")
        .join("sessions")
}

/// Tests save under the temporary directory, never the user's home.
#[cfg(test)]
pub(crate) fn saved_sessions_dir() -> PathBuf {
    std::env::temp_dir().join(format!("aura-cli-test-sessions-{}", std::process::id()))
}

fn saved_session_file(dir: &Path, session: &SessionId) -> PathBuf {
    dir.join(format!("{}.jsonl", session.as_str()))
}

/// The items read of the given session, loaded from the copy saved in the
/// given directory the first time the session is touched.
///
/// Loading first means what this process keeps goes on after what was
/// saved, so a save never writes a copy that lacks the saved events.
fn items_read<'a>(
    sessions: &'a mut HashMap<SessionId, Vec<ReadItem>>,
    dir: &Path,
    session: &SessionId,
) -> &'a mut Vec<ReadItem> {
    sessions
        .entry(session.clone())
        .or_insert_with(|| saved_items(dir, session).unwrap_or_default())
}

fn last_event_in(items: &[ReadItem]) -> Option<SessionEventRef> {
    items.iter().rev().find_map(|item| match item {
        ReadItem::Event(event) => Some(SessionEventRef::from(&**event)),
        ReadItem::Gap { .. } => None,
    })
}

/// Saves an item read from the session's stream, so a later `/attach`
/// can replay it without asking the server.
///
/// The item is saved only if it comes right after the last saved event.
/// That keeps the saved history free of holes: a stream that joined partway
/// through a session saves nothing until it catches up.
///
/// A gap is not saved twice in a row. A stream that reopens sends the same
/// gap again.
fn keep(session: &SessionId, read_after: Option<SessionEventRef>, item: ReadItem) {
    let mut sessions = SESSIONS_READ.lock().unwrap_or_else(PoisonError::into_inner);
    let items = items_read(&mut sessions, &saved_sessions_dir(), session);
    if last_event_in(items) != read_after {
        return;
    }
    if let (ReadItem::Gap { resumed_at }, Some(ReadItem::Gap { resumed_at: last })) =
        (&item, items.last())
        && resumed_at == last
    {
        return;
    }
    items.push(item);
    SESSIONS_NOT_SAVED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(session.clone());
}

/// Saves an event that was read right after the given event.
pub fn keep_event(session: &SessionId, read_after: Option<SessionEventRef>, event: &SessionEvent) {
    keep(
        session,
        read_after,
        ReadItem::Event(Box::new(event.clone())),
    );
}

/// Saves a gap that was read right after the given event.
pub fn keep_gap(session: &SessionId, read_after: Option<SessionEventRef>, resumed_at: u64) {
    keep(session, read_after, ReadItem::Gap { resumed_at });
}

/// Returns the saved items of the given session and its last saved event.
///
/// The server is asked only for the events after that last event.
pub fn read_so_far(session: &SessionId) -> (Vec<ReadItem>, Option<SessionEventRef>) {
    let mut sessions = SESSIONS_READ.lock().unwrap_or_else(PoisonError::into_inner);
    let items = items_read(&mut sessions, &saved_sessions_dir(), session).clone();
    let last_event = last_event_in(&items);
    (items, last_event)
}

/// The last event this process has read of the session from before the run
/// whose `Accepted` is the given event.
///
/// A stream opened after it reads the run whole, and what it reads is saved
/// with no hole. That is the last event read, unless another stream of the
/// session, such as its watch, has read the run's `Accepted` already.
/// `None` when nothing before the run was read.
pub fn last_event_before_run(
    session: &SessionId,
    accepted_event: SessionEventRef,
) -> Option<SessionEventRef> {
    let mut sessions = SESSIONS_READ.lock().unwrap_or_else(PoisonError::into_inner);
    items_read(&mut sessions, &saved_sessions_dir(), session)
        .iter()
        .rev()
        .find_map(|item| match item {
            ReadItem::Event(event) if event.seq < accepted_event.seq => {
                Some(SessionEventRef::from(&**event))
            }
            ReadItem::Event(_) | ReadItem::Gap { .. } => None,
        })
}

/// The newest run of the session that this process has read, and the agent
/// that ran it, from its `Accepted` or `Started` event.
///
/// `None` when no run of the session was read with its agent.
pub fn newest_run_read(session: &SessionId) -> Option<RunAndAgent> {
    let (items, _) = read_so_far(session);
    newest_run_in(&items)
}

/// A run and the agent that ran it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunAndAgent {
    pub run_id: RunId,
    pub agent: String,
}

fn newest_run_in(items: &[ReadItem]) -> Option<RunAndAgent> {
    items.iter().rev().find_map(|item| {
        let ReadItem::Event(event) = item else {
            return None;
        };
        let SessionEventPayload::Lifecycle(
            LifecycleEvent::Accepted { agent, .. } | LifecycleEvent::Started { agent, .. },
        ) = &event.payload
        else {
            return None;
        };
        Some(RunAndAgent {
            run_id: event.run_id?,
            agent: agent.clone(),
        })
    })
}

/// The sessions saved on this machine, in no order.
pub fn saved_session_ids() -> Vec<SessionId> {
    saved_session_ids_in(&saved_sessions_dir())
}

fn saved_session_ids_in(dir: &Path) -> Vec<SessionId> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            // A save under way writes a temporary file whose name starts
            // with a dot.
            let id = name
                .strip_suffix(".jsonl")
                .filter(|id| !id.starts_with('.'))?;
            SessionId::new(id).ok()
        })
        .collect()
}

/// Saves to disk every session read since it was last saved.
///
/// A session that fails to save stays to be saved next time, and the
/// failure is logged.
pub fn save_sessions_read() {
    save_sessions_read_in(&saved_sessions_dir());
}

fn save_sessions_read_in(dir: &Path) {
    let sessions_to_save: Vec<SessionId> = SESSIONS_NOT_SAVED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .drain()
        .collect();
    for session in sessions_to_save {
        let items = SESSIONS_READ
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&session)
            .cloned()
            .unwrap_or_default();
        if let Err(error) = write_session(dir, &session, &items) {
            tracing::warn!(%error, %session, "the session read could not be saved");
            SESSIONS_NOT_SAVED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(session);
        }
    }
}

/// Writes the session's items as one JSON line each, through a temporary
/// file, so a save cut short leaves the last one whole.
///
/// The saved copy is a cache, so it is replaced only by a copy that holds
/// everything it holds: its items, matched by event id, must be the start
/// of this one. Otherwise it is left alone, since another process saved a
/// history this one did not read. A lock file beside it keeps two
/// processes from checking and replacing it at once.
///
/// An event holding a value this CLI does not know cannot be written back.
/// The items stop before it, so what is saved has no holes, and a later
/// read asks the server for the rest.
fn write_session(dir: &Path, session: &SessionId, items: &[ReadItem]) -> std::io::Result<()> {
    let mut lines = Vec::new();
    for item in items {
        match serde_json::to_string(item) {
            Ok(line) => lines.push(line),
            Err(error) => {
                tracing::warn!(%error, %session, "the session is saved up to an event this CLI cannot write");
                break;
            }
        }
    }
    std::fs::create_dir_all(dir)?;
    let lock = std::fs::File::create(dir.join(format!(".{}.jsonl.lock", session.as_str())))?;
    lock.lock()?;
    let file = saved_session_file(dir, session);
    if !is_saved_copy_the_start_of(&file, &items[..lines.len()])? {
        tracing::debug!(%session, "the saved session holds events this process did not read; left as it is");
        return Ok(());
    }
    let temporary = dir.join(format!(
        ".{}.jsonl.{}",
        session.as_str(),
        std::process::id()
    ));
    let mut writer = std::io::BufWriter::new(std::fs::File::create(&temporary)?);
    for line in &lines {
        writer.write_all(line.as_bytes())?;
        writer.write_all(b"\n")?;
    }
    writer
        .into_inner()
        .map_err(std::io::IntoInnerError::into_error)?
        .sync_all()?;
    std::fs::rename(&temporary, file)
}

/// Whether the copy saved in the given file is the start of the given
/// items, events matched by id and gaps by where they resume. A missing
/// file is. A file with a line this CLI cannot read, such as one a newer
/// CLI wrote, is not.
fn is_saved_copy_the_start_of(file: &Path, items: &[ReadItem]) -> std::io::Result<bool> {
    let saved = match std::fs::read_to_string(file) {
        Ok(saved) => saved,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    let mut lines = saved.lines();
    let mut items = items.iter();
    Ok(lines.all(|line| {
        let Ok(saved_item) = serde_json::from_str::<ReadItem>(line) else {
            return false;
        };
        items
            .next()
            .is_some_and(|item| is_same_place(&saved_item, item))
    }))
}

fn is_same_place(saved: &ReadItem, read: &ReadItem) -> bool {
    match (saved, read) {
        (ReadItem::Event(saved), ReadItem::Event(read)) => saved.id == read.id,
        (ReadItem::Gap { resumed_at: saved }, ReadItem::Gap { resumed_at: read }) => saved == read,
        (ReadItem::Event(_), ReadItem::Gap { .. }) | (ReadItem::Gap { .. }, ReadItem::Event(_)) => {
            false
        }
    }
}

/// The items saved of the session in the given directory, up to the first
/// line that does not read back, such as one a newer CLI wrote, so what is
/// loaded has no holes. `None` when nothing is saved.
fn saved_items(dir: &Path, session: &SessionId) -> Option<Vec<ReadItem>> {
    let file = std::fs::File::open(saved_session_file(dir, session)).ok()?;
    Some(
        std::io::BufReader::new(file)
            .lines()
            .map_while(|line| serde_json::from_str(&line.ok()?).ok())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An observer-attached event at the given sequence number.
    fn event_at(session: &str, seq: u64) -> SessionEvent {
        serde_json::from_value(serde_json::json!({
            "session_id": session,
            "id": format!("0193b1a0-0000-7000-8000-{seq:012x}"),
            "seq": seq,
            "at": 1_765_195_200_000_u64,
            "payload": { "kind": "lifecycle", "event": {
                "type": "observer_attached",
                "observer": { "id": "ob_3313eab0349d41158018601aa092fe18", "kind": "watcher", "presence": false },
            } },
        }))
        .expect("a session event")
    }

    /// An event at the given sequence number that this CLI can write back.
    fn writable_event_at(session: &str, seq: u64) -> SessionEvent {
        let mut event = event_at(session, seq);
        if let SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached {
            observer, ..
        }) = &mut event.payload
        {
            observer.kind = aura_events::run::ObserverKind::Collecting;
        }
        event
    }

    /// Touches the session's items as the CLI does, loading it from the
    /// given directory if this process has not touched it yet.
    fn touch(dir: &Path, session: &SessionId) {
        let mut sessions = SESSIONS_READ.lock().unwrap_or_else(PoisonError::into_inner);
        items_read(&mut sessions, dir, session);
    }

    fn seqs_read(session: &SessionId) -> Vec<u64> {
        read_so_far(session)
            .0
            .iter()
            .map(|item| match item {
                ReadItem::Event(event) => u64::from(event.seq),
                ReadItem::Gap { resumed_at } => *resumed_at + 1000,
            })
            .collect()
    }

    /// Saves the events in order, as a stream opened after the given event
    /// would.
    fn read(session: &SessionId, after: Option<SessionEventRef>, events: &[SessionEvent]) {
        let mut last_seen = after;
        for event in events {
            keep_event(session, last_seen, event);
            last_seen = Some(SessionEventRef::from(event));
        }
    }

    #[test]
    fn the_saved_sessions_are_the_files_a_save_finished() {
        let saved_dir = tempfile::tempdir().expect("a temporary directory");
        for name in [
            "cs_00000000000000000000000000000001.jsonl",
            ".cs_00000000000000000000000000000002.jsonl.42",
            "notes.txt",
        ] {
            std::fs::write(saved_dir.path().join(name), "").expect("a file");
        }
        let ids: Vec<String> = saved_session_ids_in(saved_dir.path())
            .into_iter()
            .map(|session| session.as_str().to_owned())
            .collect();
        assert_eq!(ids, ["cs_00000000000000000000000000000001"]);
        assert!(saved_session_ids_in(&saved_dir.path().join("missing")).is_empty());
    }

    #[test]
    fn a_stream_from_the_start_is_kept_and_a_later_one_goes_on_after_it() {
        let session = SessionId::new("cs_history_start").expect("a session id");
        let events: Vec<_> = (1..=4)
            .map(|seq| event_at("cs_history_start", seq))
            .collect();
        read(&session, None, &events[..2]);
        let (_, last_event) = read_so_far(&session);
        assert_eq!(last_event, Some(SessionEventRef::from(&events[1])));
        read(&session, last_event, &events[2..]);
        assert_eq!(seqs_read(&session), vec![1, 2, 3, 4]);
    }

    #[test]
    fn a_saved_session_loads_back_up_to_a_line_it_cannot_read() {
        let saved_dir = tempfile::tempdir().expect("a temporary directory");
        let session = SessionId::new("cs_history_saved").expect("a session id");
        let events: Vec<_> = (1..=3)
            .map(|seq| {
                let mut event = event_at("cs_history_saved", seq);
                if let aura_events::run::SessionEventPayload::Lifecycle(
                    aura_events::run::LifecycleEvent::ObserverAttached { observer, .. },
                ) = &mut event.payload
                {
                    observer.kind = aura_events::run::ObserverKind::Collecting;
                }
                event
            })
            .collect();
        read(&session, None, &events[..2]);
        keep_gap(&session, Some(SessionEventRef::from(&events[1])), 5);
        save_sessions_read_in(saved_dir.path());

        let file = saved_session_file(saved_dir.path(), &session);
        let mut saved = std::fs::read_to_string(&file).expect("the saved session");
        assert_eq!(saved.lines().count(), 3);
        saved.push_str("{\"kind\":\"from_a_newer_cli\"}\n");
        saved.push_str(
            &serde_json::to_string(&ReadItem::Event(Box::new(events[2].clone()))).expect("json"),
        );
        std::fs::write(&file, saved).expect("the saved session is written");

        SESSIONS_READ
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&session);
        touch(saved_dir.path(), &session);
        assert_eq!(seqs_read(&session), vec![1, 2, 1005]);

        // A session this process already read is not loaded over.
        read(&session, None, &events[..1]);
        touch(saved_dir.path(), &session);
        assert_eq!(seqs_read(&session), vec![1, 2, 1005]);
    }

    #[test]
    fn a_stream_from_the_start_goes_on_after_the_saved_copy_it_loads_first() {
        let session = SessionId::new("cs_history_loaded_first").expect("a session id");
        let events: Vec<_> = (1..=5)
            .map(|seq| writable_event_at("cs_history_loaded_first", seq))
            .collect();
        let saved: Vec<_> = events[..3]
            .iter()
            .map(|event| ReadItem::Event(Box::new(event.clone())))
            .collect();
        write_session(&saved_sessions_dir(), &session, &saved).expect("the session is saved");

        // The server no longer holds the first events, so a stream from its
        // start opens with a gap. The saved copy comes first, so it is kept.
        keep_gap(&session, None, 3);
        read(&session, None, &events[3..]);
        assert_eq!(seqs_read(&session), vec![1, 2, 3]);

        read(
            &session,
            Some(SessionEventRef::from(&events[2])),
            &events[3..],
        );
        assert_eq!(seqs_read(&session), vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_save_replaces_only_a_saved_copy_this_one_holds_whole() {
        let saved_dir = tempfile::tempdir().expect("a temporary directory");
        let session = SessionId::new("cs_history_cache").expect("a session id");
        let items: Vec<_> = (1..=5)
            .map(|seq| ReadItem::Event(Box::new(writable_event_at("cs_history_cache", seq))))
            .collect();
        let file = saved_session_file(saved_dir.path(), &session);
        let lines_saved = || {
            std::fs::read_to_string(&file)
                .expect("the saved session")
                .lines()
                .count()
        };
        write_session(saved_dir.path(), &session, &items[..4]).expect("saved");
        assert_eq!(lines_saved(), 4);

        // Another process read less of the session, or a different history.
        write_session(saved_dir.path(), &session, &items[..2]).expect("saved");
        assert_eq!(lines_saved(), 4);
        let after_a_restart = [ReadItem::Gap { resumed_at: 0 }, items[4].clone()];
        write_session(saved_dir.path(), &session, &after_a_restart).expect("saved");
        assert_eq!(lines_saved(), 4);

        write_session(saved_dir.path(), &session, &items).expect("saved");
        assert_eq!(lines_saved(), 5);

        // A line a newer CLI wrote is never written over.
        let mut saved = std::fs::read_to_string(&file).expect("the saved session");
        saved.push_str("{\"kind\":\"from_a_newer_cli\"}\n");
        std::fs::write(&file, saved).expect("written");
        let mut more = items.clone();
        more.push(ReadItem::Gap { resumed_at: 9 });
        write_session(saved_dir.path(), &session, &more).expect("saved");
        assert_eq!(lines_saved(), 6);
        assert!(saved_session_ids_in(saved_dir.path()).contains(&session));
        assert_eq!(saved_session_ids_in(saved_dir.path()).len(), 1);
    }

    #[test]
    fn a_session_saves_up_to_an_event_it_cannot_write_back() {
        let saved_dir = tempfile::tempdir().expect("a temporary directory");
        let session = SessionId::new("cs_history_unknown").expect("a session id");
        let mut known = event_at("cs_history_unknown", 1);
        if let aura_events::run::SessionEventPayload::Lifecycle(
            aura_events::run::LifecycleEvent::ObserverAttached { observer, .. },
        ) = &mut known.payload
        {
            observer.kind = aura_events::run::ObserverKind::Collecting;
        }
        // `watcher` is no kind this CLI knows, so the event reads as unknown.
        let unknown = event_at("cs_history_unknown", 2);
        read(&session, None, &[known, unknown]);
        save_sessions_read_in(saved_dir.path());
        let saved = std::fs::read_to_string(saved_session_file(saved_dir.path(), &session))
            .expect("the saved session");
        assert_eq!(saved.lines().count(), 1);
    }

    #[test]
    fn a_stream_opened_partway_keeps_nothing_before_the_start_is_read() {
        let session = SessionId::new("cs_history_partway").expect("a session id");
        let events: Vec<_> = (1..=3)
            .map(|seq| event_at("cs_history_partway", seq))
            .collect();
        read(
            &session,
            Some(SessionEventRef::from(&events[0])),
            &events[1..],
        );
        assert!(seqs_read(&session).is_empty());
    }

    #[test]
    fn two_streams_reading_the_same_events_keep_each_once() {
        let session = SessionId::new("cs_history_twice").expect("a session id");
        let events: Vec<_> = (1..=3)
            .map(|seq| event_at("cs_history_twice", seq))
            .collect();
        read(&session, None, &events);
        read(
            &session,
            Some(SessionEventRef::from(&events[0])),
            &events[1..],
        );
        assert_eq!(seqs_read(&session), vec![1, 2, 3]);
    }

    #[test]
    fn a_gap_read_again_after_the_event_before_it_is_kept_once() {
        let session = SessionId::new("cs_history_gap_again").expect("a session id");
        let first = event_at("cs_history_gap_again", 1);
        read(&session, None, std::slice::from_ref(&first));
        keep_gap(&session, Some(SessionEventRef::from(&first)), 5);
        keep_gap(&session, Some(SessionEventRef::from(&first)), 5);
        assert_eq!(seqs_read(&session), vec![1, 1005]);
    }

    #[test]
    fn a_run_is_read_after_the_last_event_saved_before_its_accepted() {
        let session = SessionId::new("cs_history_before_run").expect("a session id");
        let events: Vec<_> = (1..=5)
            .map(|seq| event_at("cs_history_before_run", seq))
            .collect();
        let accepted = SessionEventRef::from(&events[3]);
        assert_eq!(last_event_before_run(&session, accepted), None);

        read(&session, None, &events[..2]);
        assert_eq!(
            last_event_before_run(&session, accepted),
            Some(SessionEventRef::from(&events[1]))
        );
        // Another stream of the session read the run's `Accepted` already.
        read(
            &session,
            Some(SessionEventRef::from(&events[1])),
            &events[2..],
        );
        assert_eq!(
            last_event_before_run(&session, accepted),
            Some(SessionEventRef::from(&events[2]))
        );
    }

    #[test]
    fn a_gap_is_kept_in_its_place() {
        let session = SessionId::new("cs_history_gap").expect("a session id");
        keep_gap(&session, None, 5);
        let events: Vec<_> = (6..=7).map(|seq| event_at("cs_history_gap", seq)).collect();
        read(&session, None, &events);
        assert_eq!(seqs_read(&session), vec![1005, 6, 7]);
    }
}
