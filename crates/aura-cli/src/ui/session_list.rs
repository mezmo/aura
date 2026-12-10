//! The session ids `/attach` offers to complete. They are read in the
//! background from the runtime API's `GET /aura/sessions`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::api::runtime::RuntimeClient;

/// How long a listing stays fresh before typing `/attach` reads it again.
const LISTING_FRESH_FOR: Duration = Duration::from_secs(2);

/// One session the server listed.
#[derive(Clone)]
struct ListedSession {
    id: String,
    agent: String,
}

/// What the last listing said: the sessions, or why it failed.
#[derive(Default)]
struct SessionListing {
    sessions: Vec<ListedSession>,
    error: Option<String>,
    read_at: Option<Instant>,
}

static RUNTIME_CLIENT: Mutex<Option<RuntimeClient>> = Mutex::new(None);
static LISTING: Mutex<SessionListing> = Mutex::new(SessionListing {
    sessions: Vec::new(),
    error: None,
    read_at: None,
});
static LISTING_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
/// The ids matching the current `/attach` filter, in the order shown.
static SESSION_MATCHES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Sets the client the listing reads with. Without one, `/attach` has no
/// sessions to complete.
pub fn set_runtime_client(client: RuntimeClient) {
    if let Ok(mut runtime_client) = RUNTIME_CLIENT.lock() {
        *runtime_client = Some(client);
    }
}

/// Whether a runtime client is set, so `/attach` has sessions to complete.
pub fn is_enabled() -> bool {
    RUNTIME_CLIENT
        .lock()
        .is_ok_and(|runtime_client| runtime_client.is_some())
}

/// Reads the sessions in the background, unless a read is already going or
/// the last one is still fresh.
///
/// Calls the given callback once the read has an answer.
pub fn refresh_listing(on_listed: fn()) {
    let is_fresh = LISTING
        .lock()
        .ok()
        .and_then(|listing| listing.read_at)
        .is_some_and(|read_at| read_at.elapsed() < LISTING_FRESH_FOR);
    if is_fresh || LISTING_IN_PROGRESS.swap(true, Ordering::Relaxed) {
        return;
    }
    let Some(client) = RUNTIME_CLIENT.lock().ok().and_then(|client| client.clone()) else {
        LISTING_IN_PROGRESS.store(false, Ordering::Relaxed);
        return;
    };
    std::thread::spawn(move || {
        let listed = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())
            .and_then(|runtime| {
                runtime
                    .block_on(client.list_sessions())
                    .map_err(|error| error.to_string())
            });
        if let Ok(mut listing) = LISTING.lock() {
            match listed {
                Ok(sessions) => {
                    listing.sessions = sessions
                        .into_iter()
                        .map(|session| ListedSession {
                            id: session.session_id.as_str().to_owned(),
                            agent: session.agent,
                        })
                        .collect();
                    listing.error = None;
                }
                Err(error) => listing.error = Some(error),
            }
            listing.read_at = Some(Instant::now());
        }
        LISTING_IN_PROGRESS.store(false, Ordering::Relaxed);
        on_listed();
    });
}

/// What the hint shows for a `/attach` filter, and which ids match it.
pub enum SessionHint {
    Loading,
    Failed(String),
    NoMatches,
    Matches(Vec<String>),
}

/// Matches the filter against the last listing, ignoring case. Keeps the
/// matches for Tab and Enter.
///
/// The conversation's own session is left out, since its prompts already
/// go on it. `/sessions` still lists it.
pub fn hint_for_filter(filter: &str) -> SessionHint {
    let conversation_session = crate::ui::state::shown_session();
    let (session_ids, error, has_read) = match LISTING.lock() {
        Ok(listing) => (
            listing
                .sessions
                .iter()
                .map(|session| session.id.clone())
                .collect::<Vec<_>>(),
            listing.error.clone(),
            listing.read_at.is_some(),
        ),
        Err(_) => (Vec::new(), None, false),
    };
    let lower = filter.to_lowercase();
    let matches: Vec<String> = session_ids
        .into_iter()
        .filter(|id| {
            conversation_session
                .as_ref()
                .is_none_or(|session| session.id().as_str() != id)
        })
        .filter(|id| lower.is_empty() || id.to_lowercase().contains(&lower))
        .collect();
    if let Ok(mut session_matches) = SESSION_MATCHES.lock() {
        session_matches.clone_from(&matches);
    }
    match error {
        Some(error) if matches.is_empty() => SessionHint::Failed(error),
        _ if !matches.is_empty() => SessionHint::Matches(matches),
        _ if !has_read || LISTING_IN_PROGRESS.load(Ordering::Relaxed) => SessionHint::Loading,
        _ => SessionHint::NoMatches,
    }
}

/// The conversations kept on the server whose ids start with the given
/// prefix, with or without `cs_`: the sessions a prompt can run on from the
/// last listing, each with its agent, then the ones saved on this machine
/// that the listing does not hold, so a resume can find a session the
/// server no longer has.
pub fn conversation_matches(prefix: &str) -> Vec<(String, String)> {
    let is_match = |id: &str| {
        aura_events::SessionId::new(id).is_ok_and(|id| crate::api::runtime::starts_run_on(&id))
            && crate::repl::conversations::conversation_id_starts_with(id, prefix)
    };
    let mut matches: Vec<(String, String)> = LISTING
        .lock()
        .map(|listing| {
            listing
                .sessions
                .iter()
                .filter(|session| is_match(&session.id))
                .map(|session| (session.id.clone(), session.agent.clone()))
                .collect()
        })
        .unwrap_or_default();
    let mut saved: Vec<String> = crate::api::session_history::saved_session_ids()
        .into_iter()
        .map(String::from)
        .filter(|id| is_match(id) && !matches.iter().any(|(listed, _)| listed == id))
        .collect();
    saved.sort();
    matches.extend(
        saved
            .into_iter()
            .map(|id| (id, "saved on this machine".to_owned())),
    );
    matches
}

/// The ids that matched the filter last shown.
pub fn session_matches() -> Vec<String> {
    SESSION_MATCHES
        .lock()
        .map(|matches| matches.clone())
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) fn set_listing_for_test(session_ids: &[&str]) {
    if let Ok(mut listing) = LISTING.lock() {
        listing.sessions = session_ids
            .iter()
            .map(|id| ListedSession {
                id: (*id).to_owned(),
                agent: "solo".to_owned(),
            })
            .collect();
        listing.error = None;
        listing.read_at = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_matches_ids_that_contain_it() {
        set_listing_for_test(&["cs_abc:solo:0", "cs_abc:solo:1", "cs_def:orch:0"]);
        let SessionHint::Matches(matches) = hint_for_filter("ABC") else {
            panic!("matches");
        };
        assert_eq!(matches, ["cs_abc:solo:0", "cs_abc:solo:1"]);
        assert_eq!(session_matches(), matches);
        assert!(matches!(hint_for_filter("zzz"), SessionHint::NoMatches));

        // The conversation's own session is not offered.
        let conversation_session = aura_events::SessionId::new("cs_abc:solo:0").unwrap();
        crate::ui::state::set_shown_session(Some(crate::ui::state::ShownSession::MaybeOnServer(
            conversation_session,
        )));
        let SessionHint::Matches(matches) = hint_for_filter("abc") else {
            panic!("matches");
        };
        crate::ui::state::set_shown_session(None);
        assert_eq!(matches, ["cs_abc:solo:1"]);
    }

    #[test]
    fn a_session_saved_on_this_machine_is_a_conversation_to_resume() {
        const SAVED: &str = "cs_eeee0000000000000000000000000005";
        let dir = crate::api::session_history::saved_sessions_dir();
        std::fs::create_dir_all(&dir).expect("the saved sessions directory");
        std::fs::write(dir.join(format!("{SAVED}.jsonl")), "").expect("a saved session");

        assert_eq!(
            conversation_matches("eeee"),
            [(SAVED.to_owned(), "saved on this machine".to_owned())]
        );
    }
}
