use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use aura_events::SessionId;

use crate::api::types::{DisplayEvent, Message, ModelEntry};
use crate::repl::history::ConversationHistory;
use crate::ui::state::{is_expanded_output, with_event_log};

pub struct ConversationStore {
    pub uuid: String,
    /// The directory the conversation's files are in.
    dir: Option<PathBuf>,
}

/// The short form of a conversation id, shown in lists and hints.
///
/// It is the first eight characters of the id. For a server session id it is
/// `cs_` and the first eight hex digits.
pub fn short_conversation_id(id: &str) -> &str {
    let length = if id.starts_with("cs_") { 11 } else { 8 };
    id.get(..length).unwrap_or(id)
}

/// Whether the conversation id starts with the given prefix. For a server
/// session id, the prefix may leave off the `cs_`.
pub fn conversation_id_starts_with(id: &str, prefix: &str) -> bool {
    id.starts_with(prefix)
        || id
            .strip_prefix("cs_")
            .is_some_and(|digits| digits.starts_with(prefix))
}

fn conversations_root() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".aura")
        .join("conversations")
}

impl ConversationStore {
    /// The directory the conversation's files are in. A conversation kept
    /// on the server has none.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// The path of the conversation's file of the given name.
    ///
    /// A conversation kept on the server has no files: the events of its
    /// server session are its record, so nothing of it is saved here and
    /// nothing is read back from here.
    fn file(&self, name: &str) -> Option<PathBuf> {
        Some(self.dir.as_ref()?.join(name))
    }

    /// A new conversation kept on disk under a random UUID.
    pub fn new_on_disk() -> std::io::Result<Self> {
        let uuid = uuid::Uuid::new_v4().to_string();
        let dir = conversations_root().join(&uuid);
        fs::create_dir_all(&dir)?;
        Ok(Self {
            uuid,
            dir: Some(dir),
        })
    }

    /// A new conversation kept on the server, on a fresh server session
    /// (`cs_` and 32 hex digits). The server has no session until a run
    /// starts on it.
    pub fn new_on_server() -> Self {
        Self {
            uuid: format!("cs_{}", uuid::Uuid::new_v4().simple()),
            dir: None,
        }
    }

    /// The conversation that is the given server session, kept on the
    /// server.
    pub fn kept_on_server(session: &SessionId) -> Self {
        Self {
            uuid: session.as_str().to_owned(),
            dir: None,
        }
    }

    /// Opens the conversation kept on disk under the given id.
    pub fn open(uuid_str: &str) -> std::io::Result<Self> {
        let dir = conversations_root().join(uuid_str);
        if !dir.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Conversation {} not found", uuid_str),
            ));
        }
        Ok(Self {
            uuid: uuid_str.to_string(),
            dir: Some(dir),
        })
    }

    pub fn set_name_if_empty(&self, name: &str) {
        let Some(path) = self.file("name") else {
            return;
        };
        if path.exists() {
            return;
        }
        let truncated: String = name.chars().take(200).collect();
        let _ = fs::write(&path, truncated);
    }

    pub fn set_name(&self, name: &str) {
        let Some(path) = self.file("name") else {
            return;
        };
        let truncated: String = name.chars().take(200).collect();
        let _ = fs::write(&path, truncated);
    }

    pub fn save_chat_history(&self, messages: &[Message]) {
        let Some(path) = self.file("chat_history") else {
            return;
        };
        let mut buf = String::new();
        for msg in messages {
            if let Ok(line) = serde_json::to_string(msg) {
                buf.push_str(&line);
                buf.push('\n');
            }
        }
        let _ = fs::write(&path, buf);
    }

    pub fn load_chat_history(&self) -> Option<Vec<Message>> {
        let data = fs::read_to_string(self.file("chat_history")?).ok()?;
        let messages: Vec<Message> = data
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        if messages.is_empty() {
            None
        } else {
            Some(messages)
        }
    }

    pub fn save_view(&self, events: &[DisplayEvent]) {
        let Some(path) = self.file("view") else {
            return;
        };
        if let Ok(json) = serde_json::to_string(events) {
            let _ = fs::write(&path, json);
        }
    }

    pub fn load_view(&self) -> Option<Vec<DisplayEvent>> {
        let data = fs::read_to_string(self.file("view")?).ok()?;
        serde_json::from_str(&data).ok()
    }

    /// Load per-conversation input history from chat_history (user messages, oldest first).
    pub fn load_input_history(&self) -> Vec<String> {
        let Some(data) = self
            .file("chat_history")
            .and_then(|path| fs::read_to_string(path).ok())
        else {
            return Vec::new();
        };
        let mut entries: Vec<String> = data
            .lines()
            .filter_map(|line| serde_json::from_str::<Message>(line).ok())
            .filter(|msg| msg.role == "user")
            .filter_map(|msg| msg.content)
            .collect();
        // Collapse contiguous duplicate entries so up/down navigation skips them.
        entries.dedup();
        entries
    }

    pub fn save_model(&self, model: &str) {
        if let Some(path) = self.file("model") {
            let _ = fs::write(path, model);
        }
    }

    pub fn load_model(&self) -> Option<String> {
        fs::read_to_string(self.file("model")?)
            .ok()
            .filter(|s| !s.is_empty())
    }

    /// Persist the model the latest turn was sent with; `None` for the
    /// server default.
    pub fn save_turn_model(&self, model: Option<&str>) {
        let Some(path) = self.file("turn_model") else {
            return;
        };
        let _ = match model {
            Some(model) => fs::write(&path, model),
            None => fs::remove_file(&path),
        };
    }

    pub fn load_turn_model(&self) -> Option<String> {
        fs::read_to_string(self.file("turn_model")?)
            .ok()
            .filter(|s| !s.is_empty())
    }

    /// Whether the selected model is still the one the latest turn was sent
    /// with.
    pub fn selected_model_matches_last_turn(&self) -> bool {
        self.load_model() == self.load_turn_model()
    }

    /// Save the resolved system prompt for this conversation.
    /// Stored separately from chat_history to enable comparison on resume.
    pub fn save_system_prompt(&self, prompt: &str) {
        if let Some(path) = self.file("system_prompt") {
            let _ = fs::write(path, prompt);
        }
    }

    /// Load the saved system prompt for this conversation.
    pub fn load_system_prompt(&self) -> Option<String> {
        fs::read_to_string(self.file("system_prompt")?)
            .ok()
            .filter(|s| !s.is_empty())
    }

    pub fn append_usage(
        &self,
        prompt_tokens: u64,
        completion_tokens: u64,
        cache_usage: Option<(u64, u64)>,
        model: Option<&str>,
    ) {
        let Some(path) = self.file("usage") else {
            return;
        };
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
            let mut line =
                serde_json::json!({ "prompt": prompt_tokens, "completion": completion_tokens });
            if let Some((cache_read, cache_creation)) = cache_usage {
                line["cache_read"] = serde_json::Value::from(cache_read);
                line["cache_creation"] = serde_json::Value::from(cache_creation);
            }
            if let Some(m) = model {
                line["model"] = serde_json::Value::String(m.to_string());
            }
            let _ = writeln!(f, "{}", line);
        }
    }

    /// Sum all usage entries and return (total_prompt, total_completion,
    /// total_cache_read). Entries written before cache tracking count zero
    /// cache-read tokens.
    pub fn load_usage_totals(&self) -> (u64, u64, u64) {
        self.dir.as_deref().map_or((0, 0, 0), usage_totals_at)
    }

    pub fn save_view_expanded(&self, expanded: bool) {
        if let Some(path) = self.file("view_expanded") {
            let _ = fs::write(path, if expanded { "1" } else { "0" });
        }
    }

    pub fn load_view_expanded(&self) -> bool {
        self.file("view_expanded")
            .and_then(|path| fs::read_to_string(path).ok())
            .map(|s| s.trim() == "1")
            .unwrap_or(false)
    }

    pub fn save_all(&self, messages: &[Message], events: &[DisplayEvent], expanded: bool) {
        self.save_chat_history(messages);
        self.save_view(events);
        self.save_view_expanded(expanded);
    }

    /// Save partially-typed input so it can be restored on resume.
    pub fn save_pending_input(&self, input: &str) {
        let Some(path) = self.file("pending_input") else {
            return;
        };
        if input.is_empty() {
            let _ = fs::remove_file(&path);
        } else {
            let _ = fs::write(&path, input);
        }
    }

    /// Load and consume pending input (removes the file after reading).
    pub fn load_pending_input(&self) -> Option<String> {
        let path = self.file("pending_input")?;
        let text = fs::read_to_string(&path).ok()?;
        let _ = fs::remove_file(&path);
        if text.is_empty() { None } else { Some(text) }
    }

    /// The conversation's id read as a server session id, or `None` when the
    /// id is a UUID.
    ///
    /// A conversation started in HTTP mode over the runtime API, or taken
    /// over with `/attach`, is stored under the id of its server session.
    pub fn id_as_server_session(&self) -> Option<SessionId> {
        SessionId::new(&self.uuid)
            .ok()
            .filter(crate::api::runtime::starts_run_on)
    }

    /// The server session the conversation's runs go on: the session the
    /// conversation's id names.
    pub fn server_session(&self) -> Option<SessionId> {
        self.id_as_server_session()
    }

    /// Why the conversation cannot be resumed while `AURA_EXTRA_HEADERS`
    /// locks the CLI to a session.
    ///
    /// Returns a message when the conversation's runs go on a different
    /// server session from the one the given name locks to. A conversation
    /// with no server session is local, so it runs on the locked session
    /// like a new conversation.
    pub fn conflict_with_session_name_from_headers(&self, name: &SessionId) -> Option<String> {
        let session = self.server_session()?;
        let locked_session = SessionId::from_name(name.clone());
        if session == locked_session {
            return None;
        }
        Some(format!(
            "Conversation {} runs on server session {session}, but x-chat-session-id: {name} \
             in AURA_EXTRA_HEADERS locks this CLI to server session {locked_session}. Remove \
             x-chat-session-id from AURA_EXTRA_HEADERS to resume it.",
            short_conversation_id(&self.uuid),
        ))
    }

    /// Whether a conversation with the given messages and view was started.
    ///
    /// A conversation was started when it has a turn, or when it shows a
    /// prompt sent in it, such as one from a turn cancelled before its
    /// answer.
    pub fn is_started(messages: &[Message], view: &[DisplayEvent]) -> bool {
        messages.iter().any(|message| message.role != "system")
            || view
                .iter()
                .any(|event| matches!(event, DisplayEvent::UserInput(_)))
    }

    /// Saves the given conversation when it was started
    /// ([`Self::is_started`]), and deletes it otherwise. Returns whether it
    /// was kept.
    pub fn save_or_delete(&self, conversation: &ConversationHistory) -> bool {
        // The CLI saves the server sessions it read whenever it saves the
        // conversation: at exit, and when the conversation leaves for
        // another.
        crate::api::session_history::save_sessions_read();
        let is_started = with_event_log(|log| {
            let is_started = Self::is_started(conversation.messages(), log);
            if is_started {
                self.save_all(conversation.messages(), log, is_expanded_output());
            }
            is_started
        });
        if !is_started {
            self.delete();
        }
        is_started
    }

    /// Remove the conversation directory from disk.
    pub fn delete(&self) {
        if let Some(dir) = &self.dir {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// List all conversations, sorted by modification time (newest first).
    /// Returns Vec of (uuid, name).
    pub fn list_all() -> Vec<(String, String)> {
        let root = conversations_root();
        let mut entries: Vec<(String, String, std::time::SystemTime)> = Vec::new();

        let read_dir = match fs::read_dir(&root) {
            Ok(rd) => rd,
            Err(_) => return Vec::new(),
        };

        for entry in read_dir.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let uuid = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };
            let name_path = path.join("name");
            let name = fs::read_to_string(&name_path).unwrap_or_default();
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            entries.push((uuid, name, mtime));
        }

        // Sort newest first
        entries.sort_by_key(|b| std::cmp::Reverse(b.2));
        entries.into_iter().map(|(u, n, _)| (u, n)).collect()
    }

    /// Search conversations by UUID prefix OR case-insensitive name substring.
    /// Returns Vec of (uuid, name) for all matches.
    pub fn find_matching(filter: &str) -> Vec<(String, String)> {
        let all = Self::list_all();
        if filter.is_empty() {
            return all;
        }
        let lower = filter.to_lowercase();
        all.into_iter()
            .filter(|(uuid, name)| {
                conversation_id_starts_with(uuid, filter) || name.to_lowercase().contains(&lower)
            })
            .collect()
    }

    /// Write `models` to `<dir>/models_cache` as a JSON array, so ids and
    /// descriptions round-trip verbatim whatever characters they contain.
    pub fn write_models_cache(dir: &Path, models: &[ModelEntry]) {
        if let Ok(json) = serde_json::to_string(models) {
            let _ = fs::write(dir.join("models_cache"), json);
        }
    }

    /// Load the cached model list from this conversation's directory. Reads
    /// the JSON array form, and the earlier one-id-per-line form as ids with
    /// no description.
    pub fn load_models_cache(&self) -> Option<Vec<ModelEntry>> {
        let data = fs::read_to_string(self.file("models_cache")?).ok()?;
        let models: Vec<ModelEntry> = serde_json::from_str(&data).unwrap_or_else(|_| {
            data.lines()
                .filter(|l| !l.is_empty())
                .map(|id| ModelEntry {
                    id: id.to_string(),
                    description: None,
                })
                .collect()
        });
        if models.is_empty() {
            None
        } else {
            Some(models)
        }
    }

    /// Find a conversation by the start of its id. For a server session id,
    /// the prefix may leave off the `cs_`. Returns the full id on
    /// unique match, or an error with all matching ids on ambiguous/no match.
    pub fn find_by_prefix(prefix: &str) -> Result<String, Vec<String>> {
        let all = Self::list_all();
        let matches: Vec<String> = all
            .iter()
            .filter(|(uuid, _)| conversation_id_starts_with(uuid, prefix))
            .map(|(uuid, _)| uuid.clone())
            .collect();

        match matches.len() {
            1 => Ok(matches.into_iter().next().unwrap()),
            _ => Err(matches),
        }
    }

    /// Create a ConversationStore pointed at a specific directory (for testing).
    #[cfg(test)]
    pub(crate) fn with_dir(uuid: &str, dir: std::path::PathBuf) -> Self {
        Self {
            uuid: uuid.to_string(),
            dir: Some(dir),
        }
    }
}

/// Sum the usage-ledger entries in a conversation directory as
/// (total_prompt, total_completion, total_cache_read). The ledger, not the
/// display-event log, is the authoritative source for conversation totals.
pub(crate) fn usage_totals_at(dir: &Path) -> (u64, u64, u64) {
    let path = dir.join("usage");
    let data = match fs::read_to_string(&path) {
        Ok(d) => d,
        Err(_) => return (0, 0, 0),
    };
    let mut prompt_total: u64 = 0;
    let mut completion_total: u64 = 0;
    let mut cache_read_total: u64 = 0;
    for line in data.lines() {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
            prompt_total += val["prompt"].as_u64().unwrap_or(0);
            completion_total += val["completion"].as_u64().unwrap_or(0);
            cache_read_total += val["cache_read"].as_u64().unwrap_or(0);
        }
    }
    (prompt_total, completion_total, cache_read_total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::{DisplayEvent, Message};
    use tempfile::TempDir;

    fn make_store(tmp: &TempDir) -> ConversationStore {
        let dir = tmp.path().join("test-conv");
        fs::create_dir_all(&dir).unwrap();
        ConversationStore::with_dir("test-uuid", dir)
    }

    #[test]
    fn a_conversation_kept_on_the_server_saves_nothing() {
        let session = SessionId::new("cs_0123456789abcdef0123456789abcdef").unwrap();
        let store = ConversationStore::kept_on_server(&session);
        let mut conversation = ConversationHistory::new(Some("system"));
        conversation.add_user("hello");
        conversation.add_assistant("hi");
        store.save_chat_history(conversation.messages());
        store.save_model("solo");
        assert!(store.dir().is_none());
        assert!(store.load_chat_history().is_none());
        assert_eq!(store.load_model(), None);
        assert!(store.load_input_history().is_empty());
        assert_eq!(store.server_session(), Some(session));
        assert!(store.save_or_delete(&conversation), "it was started");
    }

    #[test]
    fn a_conversation_named_by_a_server_session_is_shown_by_its_first_hex_digits() {
        assert_eq!(
            short_conversation_id("cs_3d464bf0e21c57649a340db36578fa91"),
            "cs_3d464bf0"
        );
        assert_eq!(
            short_conversation_id("4a090566-8127-4ec7-b967-2836c1202303"),
            "4a090566"
        );
        assert_eq!(short_conversation_id("cs_3d4"), "cs_3d4");
    }

    #[test]
    fn a_conversation_named_by_a_server_session_is_found_with_or_without_cs() {
        let id = "cs_3d464bf0e21c57649a340db36578fa91";
        assert!(conversation_id_starts_with(id, "cs_3d464"));
        assert!(conversation_id_starts_with(id, "3d464bf0"));
        assert!(conversation_id_starts_with(id, id));
        assert!(!conversation_id_starts_with(id, "d464"));
        assert!(!conversation_id_starts_with(
            "4a090566-8127-4ec7-b967-2836c1202303",
            "cs_4a09"
        ));
    }

    #[test]
    fn a_new_conversation_over_the_runtime_api_is_named_by_a_server_session() {
        let session = SessionId::new(ConversationStore::new_on_server().uuid).unwrap();
        assert!(crate::api::runtime::starts_run_on(&session));
    }

    #[test]
    fn a_conversation_on_another_server_session_cannot_be_resumed_under_a_locked_session() {
        let tmp = TempDir::new().unwrap();
        let session = "cs_0123456789abcdef0123456789abcdef";
        let on_session = ConversationStore::with_dir(session, tmp.path().to_path_buf());
        let name = |text: &str| SessionId::new(text).unwrap();
        let conflict = on_session
            .conflict_with_session_name_from_headers(&name("team-session"))
            .expect("another session's name conflicts");
        assert!(conflict.contains("cs_01234567"), "{conflict}");
        assert!(conflict.contains("team-session"), "{conflict}");
        assert_eq!(
            on_session.conflict_with_session_name_from_headers(&name(session)),
            None
        );
        assert_eq!(
            on_session.conflict_with_session_name_from_headers(&name(&session[3..])),
            None
        );

        let team_session = SessionId::from_name(name("team-session"));
        let on_team_session =
            ConversationStore::with_dir(team_session.as_str(), tmp.path().to_path_buf());
        assert_eq!(
            on_team_session.conflict_with_session_name_from_headers(&name("Team-Session")),
            None
        );

        let local = make_store(&tmp);
        assert_eq!(
            local.conflict_with_session_name_from_headers(&name("team-session")),
            None
        );
    }

    #[test]
    fn a_conversation_whose_only_turn_was_cancelled_is_kept() {
        let view = [
            DisplayEvent::UserInput("hello".into()),
            DisplayEvent::Cancelled,
        ];
        assert!(ConversationStore::is_started(
            &[Message::system("system")],
            &view
        ));
    }

    #[test]
    fn a_conversation_never_started_is_deleted() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        let conversation = ConversationHistory::new(Some("system"));
        assert!(!store.save_or_delete(&conversation));
        assert!(!store.dir().expect("a directory").exists());
    }

    #[test]
    fn set_name_if_empty_writes_when_absent() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.set_name_if_empty("first name");
        let name = fs::read_to_string(store.dir().expect("a directory").join("name")).unwrap();
        assert_eq!(name, "first name");
    }

    #[test]
    fn set_name_if_empty_does_not_overwrite() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.set_name_if_empty("first name");
        store.set_name_if_empty("second name");
        let name = fs::read_to_string(store.dir().expect("a directory").join("name")).unwrap();
        assert_eq!(name, "first name");
    }

    #[test]
    fn set_name_overwrites() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.set_name("first");
        store.set_name("second");
        let name = fs::read_to_string(store.dir().expect("a directory").join("name")).unwrap();
        assert_eq!(name, "second");
    }

    #[test]
    fn set_name_truncates_at_200() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        let long_name: String = "a".repeat(300);
        store.set_name(&long_name);
        let name = fs::read_to_string(store.dir().expect("a directory").join("name")).unwrap();
        assert_eq!(name.len(), 200);
    }

    #[test]
    fn chat_history_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        let messages = vec![
            Message::system("system prompt"),
            Message::user("hello"),
            Message::assistant("hi"),
        ];
        store.save_chat_history(&messages);
        let loaded = store.load_chat_history().unwrap();
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].role, "system");
        assert_eq!(loaded[1].role, "user");
        assert_eq!(loaded[2].role, "assistant");
    }

    #[test]
    fn chat_history_load_empty() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        assert!(store.load_chat_history().is_none());
    }

    #[test]
    fn view_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        let events = vec![
            DisplayEvent::UserInput("hello".to_string()),
            DisplayEvent::Cancelled,
        ];
        store.save_view(&events);
        let loaded = store.load_view().unwrap();
        assert_eq!(loaded.len(), 2);
    }

    #[test]
    fn view_load_empty() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        assert!(store.load_view().is_none());
    }

    #[test]
    fn input_history_loads_user_messages() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        let messages = vec![
            Message::system("sys"),
            Message::user("q1"),
            Message::assistant("a1"),
            Message::user("q2"),
            Message::assistant("a2"),
        ];
        store.save_chat_history(&messages);
        let history = store.load_input_history();
        assert_eq!(history, vec!["q1", "q2"]);
    }

    #[test]
    fn input_history_deduplicates_contiguous() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        let messages = vec![
            Message::user("hello"),
            Message::assistant("hi"),
            Message::user("hello"),
            Message::assistant("hi again"),
        ];
        store.save_chat_history(&messages);
        let history = store.load_input_history();
        // "hello" appears twice but they're not contiguous (assistant between them)
        // Actually they ARE contiguous in the filtered user-only list
        assert_eq!(history, vec!["hello"]);
    }

    #[test]
    fn usage_accumulation() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.append_usage(100, 50, Some((80, 10)), Some("gpt-4"));
        store.append_usage(200, 75, None, None);
        let (prompt, completion, cache_read) = store.load_usage_totals();
        assert_eq!(prompt, 300);
        assert_eq!(completion, 125);
        assert_eq!(cache_read, 80, "entries without cache fields count zero");
    }

    #[test]
    fn usage_empty() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        let (prompt, completion, cache_read) = store.load_usage_totals();
        assert_eq!(prompt, 0);
        assert_eq!(completion, 0);
        assert_eq!(cache_read, 0);
    }

    #[test]
    fn model_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        assert!(store.load_model().is_none());
        store.save_model("gpt-4o");
        assert_eq!(store.load_model().as_deref(), Some("gpt-4o"));
    }

    #[test]
    fn turn_model_tracks_whether_the_selection_changed() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        assert!(store.load_turn_model().is_none());
        assert!(store.selected_model_matches_last_turn());
        store.save_model("gpt-4o");
        assert!(!store.selected_model_matches_last_turn());
        store.save_turn_model(Some("gpt-4o"));
        assert_eq!(store.load_turn_model().as_deref(), Some("gpt-4o"));
        assert!(store.selected_model_matches_last_turn());
        store.save_model("claude");
        assert!(!store.selected_model_matches_last_turn());
        store.save_turn_model(None);
        assert!(store.load_turn_model().is_none());
    }

    #[test]
    fn view_expanded_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        assert!(!store.load_view_expanded());
        store.save_view_expanded(true);
        assert!(store.load_view_expanded());
        store.save_view_expanded(false);
        assert!(!store.load_view_expanded());
    }

    #[test]
    fn pending_input_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        assert!(store.load_pending_input().is_none());

        store.save_pending_input("partial text");
        // load_pending_input consumes the file
        assert_eq!(store.load_pending_input().as_deref(), Some("partial text"));
        // Second load returns None (file was consumed)
        assert!(store.load_pending_input().is_none());
    }

    #[test]
    fn pending_input_empty_deletes_file() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.save_pending_input("text");
        store.save_pending_input(""); // should delete
        assert!(store.load_pending_input().is_none());
    }

    #[test]
    fn delete_removes_directory() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.save_model("test");
        assert!(store.dir().expect("a directory").exists());
        store.delete();
        assert!(!store.dir().expect("a directory").exists());
    }

    #[test]
    fn system_prompt_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        assert!(store.load_system_prompt().is_none());
        store.save_system_prompt("You are a helpful assistant.");
        assert_eq!(
            store.load_system_prompt().as_deref(),
            Some("You are a helpful assistant.")
        );
    }

    #[test]
    fn system_prompt_empty_returns_none() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.save_system_prompt("");
        assert!(store.load_system_prompt().is_none());
    }

    fn model(id: &str, description: Option<&str>) -> ModelEntry {
        ModelEntry {
            id: id.to_string(),
            description: description.map(str::to_string),
        }
    }

    #[test]
    fn models_cache_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        assert!(store.load_models_cache().is_none());
        ConversationStore::write_models_cache(
            store.dir().expect("a directory"),
            &[
                model("gpt-4", None),
                model("sre", Some("Anthropic-backed SRE agent")),
            ],
        );
        let cached = store.load_models_cache().unwrap();
        assert_eq!(
            cached,
            vec![
                model("gpt-4", None),
                model("sre", Some("Anthropic-backed SRE agent")),
            ]
        );
    }

    #[test]
    fn models_cache_round_trips_delimiter_and_control_characters_verbatim() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        let models = [
            model("odd\tid\nwith breaks", Some("Line one\nline\ttwo \x1b[31m")),
            model("next", None),
        ];
        ConversationStore::write_models_cache(store.dir().expect("a directory"), &models);
        assert_eq!(store.load_models_cache().unwrap(), models);
    }

    #[test]
    fn models_cache_reads_id_only_files() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        fs::write(
            store.dir().expect("a directory").join("models_cache"),
            "gpt-4\ngpt-3.5\n",
        )
        .unwrap();
        assert_eq!(
            store.load_models_cache().unwrap(),
            vec![model("gpt-4", None), model("gpt-3.5", None)]
        );
    }
}
