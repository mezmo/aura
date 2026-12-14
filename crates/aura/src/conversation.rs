//! Conversations and their lanes.
//!
//! A conversation is a chat id. It has up to [`LANES_PER_CONVERSATION`]
//! sessions, called lanes, so that overlapping requests on one chat id each
//! run on a session of their own.

use std::fmt;

use aura_events::SessionId;
use aura_events::client_tools::ClientTool;
use aura_events::idempotency::IdempotencyKey;
use aura_events::instructions::RunInstructions;
use aura_events::mcp_servers::McpServerOfRun;
use aura_events::message_author::MessageAuthor;
use aura_events::run::{
    ChatLane, HistoryMessage, HistorySource, LifecycleEvent, Liveness, RunMetadata,
};
use aura_events::webhooks::Webhook;
use serde::{Deserialize, Serialize};

/// The most lanes one conversation has.
pub const LANES_PER_CONVERSATION: usize = 4;

// Every conversation has at least its home lane, and lane numbers are `u8`.
const _: () = assert!(LANES_PER_CONVERSATION >= 1 && LANES_PER_CONVERSATION <= u8::MAX as usize);

/// A chat id, whose runs share up to [`LANES_PER_CONVERSATION`] lanes.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Conversation {
    chat: SessionId,
}

impl Conversation {
    pub fn new(chat: SessionId) -> Self {
        Self { chat }
    }

    /// The chat id the conversation runs under.
    pub fn chat(&self) -> &SessionId {
        &self.chat
    }

    /// Every lane of the conversation, from its home lane up.
    pub fn lanes(&self) -> impl Iterator<Item = Lane> + '_ {
        LaneNumber::all().map(|number| Lane::new(self.clone(), number))
    }
}

impl fmt::Display for Conversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "chat `{}`", self.chat)
    }
}

/// One of a conversation's sessions.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Lane {
    conversation: Conversation,
    number: LaneNumber,
}

impl Lane {
    pub fn new(conversation: Conversation, number: LaneNumber) -> Self {
        Self {
            conversation,
            number,
        }
    }

    /// The conversation's first lane.
    pub fn home(conversation: Conversation) -> Self {
        Self::new(conversation, LaneNumber::HOME)
    }

    /// The id of the session the lane runs on: `cl_` and 32 hex digits,
    /// hashed from the lane's name (see [`SessionId::from_lane_name`]).
    ///
    /// The name is `{chat}:{n}`. The number has no `:` and comes after the
    /// last one, so everything before that `:` is the chat id, and two lanes
    /// never get the same name whatever their chat ids hold.
    pub fn session_id(&self) -> SessionId {
        let chat = self.conversation.chat.as_str();
        SessionId::from_lane_name(&format!("{chat}:{}", self.number))
    }

    pub fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    pub fn number(&self) -> LaneNumber {
        self.number
    }
}

/// The session a run is on: a plain session, or a lane of a
/// conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RunSession {
    Plain(SessionId),
    Lane(Lane),
}

impl RunSession {
    pub fn id(&self) -> SessionId {
        match self {
            Self::Plain(id) => id.clone(),
            Self::Lane(lane) => lane.session_id(),
        }
    }

    pub fn lane(&self) -> Option<&Lane> {
        match self {
            Self::Plain(_) => None,
            Self::Lane(lane) => Some(lane),
        }
    }

    /// The `Accepted` event that opens a run on this session, for a run of
    /// the given agent with the given liveness, the metadata, idempotency
    /// key, instructions, MCP servers, client tools and webhooks its caller
    /// gave, and the prompt, its author, the history it answers and where
    /// that history comes from. On a
    /// lane, the event records the lane's chat id and number.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn accepted_event(
        &self,
        agent: &str,
        liveness: Liveness,
        metadata: RunMetadata,
        prompt: String,
        prompt_author: Option<MessageAuthor>,
        history: Vec<HistoryMessage>,
        history_source: HistorySource,
        idempotency_key: Option<IdempotencyKey>,
        instructions: Option<RunInstructions>,
        mcp_servers: Vec<McpServerOfRun>,
        client_tools: Vec<ClientTool>,
        webhooks: Vec<Webhook>,
    ) -> LifecycleEvent {
        LifecycleEvent::Accepted {
            agent: agent.to_owned(),
            liveness,
            lane: self.lane().map(|lane| ChatLane {
                chat: lane.conversation().chat().clone(),
                number: lane.number().get(),
            }),
            metadata,
            prompt,
            prompt_author,
            history,
            history_source,
            idempotency_key,
            instructions,
            mcp_servers,
            client_tools,
            webhooks,
        }
    }
}

/// A lane's place in its conversation, below [`LANES_PER_CONVERSATION`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct LaneNumber(u8);

impl LaneNumber {
    /// The first lane.
    pub const HOME: Self = Self(0);

    pub fn new(number: u8) -> Result<Self, LaneOutOfRange> {
        if usize::from(number) < LANES_PER_CONVERSATION {
            Ok(Self(number))
        } else {
            Err(LaneOutOfRange(number))
        }
    }

    /// The lane after this one, or `None` for the last.
    pub fn next(self) -> Option<Self> {
        Self::new(self.0 + 1).ok()
    }

    /// Every lane number, from [`HOME`](Self::HOME) up.
    pub fn all() -> impl Iterator<Item = Self> {
        std::iter::successors(Some(Self::HOME), |number| number.next())
    }

    pub fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for LaneNumber {
    type Error = LaneOutOfRange;

    fn try_from(number: u8) -> Result<Self, Self::Error> {
        Self::new(number)
    }
}

impl From<LaneNumber> for u8 {
    fn from(number: LaneNumber) -> Self {
        number.0
    }
}

impl fmt::Display for LaneNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A lane number at or past [`LANES_PER_CONVERSATION`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("lane {0} is out of range; a conversation has {LANES_PER_CONVERSATION} lanes")]
pub struct LaneOutOfRange(pub u8);

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn conversation(chat: &str) -> Conversation {
        Conversation::new(SessionId::new(chat).unwrap())
    }

    fn lane(chat: &str, number: u8) -> Lane {
        Lane::new(conversation(chat), LaneNumber::new(number).unwrap())
    }

    /// Whether the given id is `cl_` and 32 lowercase hex digits.
    fn is_in_the_lane_form(id: &SessionId) -> bool {
        id.as_str().strip_prefix("cl_").is_some_and(|digits| {
            digits.len() == 32
                && digits
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
    }

    /// The expected ids were worked out with Python's `uuid.uuid5`, not with
    /// this code.
    #[test]
    fn a_lane_id_is_hashed_from_the_chat_and_the_number() {
        assert_eq!(
            lane("chat-1", 0).session_id().as_str(),
            "cl_5242bbcf4cc7518ba598e13acaec6fad"
        );
        assert_eq!(
            lane("chat-1", 3).session_id().as_str(),
            "cl_7d94cf7cc8ac57d299608683aadb1f9a"
        );
        assert_eq!(
            lane("a:b", 0).session_id().as_str(),
            "cl_447608d70c1656309c6c763049ed7d2e"
        );
        assert_eq!(
            Lane::home(conversation("chat-1")).session_id(),
            lane("chat-1", 0).session_id()
        );
        assert_eq!(
            lane("chat-1", 2).session_id(),
            SessionId::from_lane_name("chat-1:2")
        );
    }

    /// A lane's id is the same short form however long its chat id is, and
    /// a conversation survives a round trip through JSON.
    #[test]
    fn a_lane_id_is_cl_and_32_hex_digits_whatever_the_chat() {
        let long_chat = "é".repeat(SessionId::MAX_CHARS);
        for conversation in [
            conversation("chat-1"),
            conversation("/a/b?c#d"),
            conversation(&long_chat),
        ] {
            for lane in conversation.lanes() {
                assert!(
                    is_in_the_lane_form(&lane.session_id()),
                    "{}",
                    lane.session_id()
                );
            }
            let json = serde_json::to_value(&conversation).unwrap();
            assert_eq!(
                serde_json::from_value::<Conversation>(json).unwrap(),
                conversation
            );
        }
    }

    #[test]
    fn a_chat_id_shaped_like_a_lane_name_gets_lanes_of_its_own() {
        let shaped = conversation("c:0");
        let plain = conversation("c");
        let ids: HashSet<SessionId> = shaped
            .lanes()
            .chain(plain.lanes())
            .map(|lane| lane.session_id())
            .collect();
        assert_eq!(ids.len(), 2 * LANES_PER_CONVERSATION);
    }

    /// The chat ids below contain `:` or look like lane names. No two of
    /// their lanes get the same id.
    #[test]
    fn no_two_lanes_share_an_id() {
        let chats = ["c", "c:", ":c", "a:b", "a", "c:0", "c:1", "c:0:0", "%", ":"];
        let mut ids = HashSet::new();
        let mut lanes = 0;
        for chat in chats {
            for lane in conversation(chat).lanes() {
                ids.insert(lane.session_id());
                lanes += 1;
            }
        }
        assert_eq!(lanes, chats.len() * LANES_PER_CONVERSATION);
        assert_eq!(ids.len(), lanes);
    }

    /// A reader of an `Accepted` event rebuilds the lane from the event's
    /// chat id and lane number. The rebuilt lane has the same session id as
    /// the run's lane, whatever agent the run is of.
    #[test]
    fn an_accepted_event_names_a_lane_by_its_chat_and_number() {
        let liveness = Liveness {
            policy: aura_events::run::LivenessPolicy::Continue,
            grace: std::time::Duration::from_secs(30),
        };
        let lane_session = RunSession::Lane(lane("chat-1", 2));
        for run_agent in ["math", "sre"] {
            let LifecycleEvent::Accepted {
                agent,
                liveness: event_liveness,
                lane: Some(chat_lane),
                metadata,
                prompt,
                ..
            } = lane_session.accepted_event(
                run_agent,
                liveness,
                RunMetadata::from_iter([("thread".to_owned(), "t1".to_owned())]),
                "q".to_owned(),
                None,
                Vec::new(),
                HistorySource::Supplied,
                None,
                None,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
            else {
                panic!("expected an `Accepted` that names a lane");
            };
            assert_eq!(agent, run_agent);
            assert_eq!(event_liveness, liveness);
            assert_eq!(metadata.get("thread"), Some("t1"));
            assert_eq!(prompt, "q");
            let lane_from_event = Lane::new(
                Conversation::new(chat_lane.chat),
                LaneNumber::new(chat_lane.number).unwrap(),
            );
            assert_eq!(lane_from_event.session_id(), lane_session.id());
        }

        let plain_session = RunSession::Plain(SessionId::new("sess-1").unwrap());
        let LifecycleEvent::Accepted { agent, lane, .. } = plain_session.accepted_event(
            "math",
            Liveness::default(),
            RunMetadata::default(),
            String::new(),
            None,
            Vec::new(),
            HistorySource::Supplied,
            None,
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ) else {
            panic!("expected an `Accepted`");
        };
        assert_eq!(agent, "math");
        assert_eq!(lane, None);
    }

    #[test]
    fn a_lane_number_stops_below_the_cap() {
        let cap = u8::try_from(LANES_PER_CONVERSATION).unwrap();
        assert_eq!(LaneNumber::new(cap), Err(LaneOutOfRange(cap)));
        let last = LaneNumber::new(cap - 1).unwrap();
        assert_eq!(last.next(), None);
        assert_eq!(LaneNumber::HOME.get(), 0);
        assert_eq!(
            LaneNumber::all().map(LaneNumber::get).collect::<Vec<_>>(),
            (0..cap).collect::<Vec<_>>()
        );
        assert!(serde_json::from_str::<LaneNumber>(&cap.to_string()).is_err());
        assert_eq!(serde_json::from_str::<LaneNumber>("2").unwrap().get(), 2);
    }
}
