//! What a start sends: the conversation, and how the run should go.

use std::num::NonZeroU32;

use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::{
    CLAIM_TOKEN_HEADER, IDEMPOTENCY_KEY_HEADER, METADATA_HEADER, WEBHOOK_HEADER,
};

use crate::claim::ClaimToken;
use crate::client_tools::{self, ClientToolResult, ClientTools};
use crate::error::{
    HistoryFromSessionError, InstructionsError, McpServersError, MessageAuthorError, TextError,
    TextKind, TimeoutError,
};
use crate::idempotency::IdempotencyKey;
use crate::ids::{AgentName, SessionId, SessionName, refuse_blank, text_value};
use crate::labels::Labels;
use crate::mcp::{McpServer, McpServers};
use crate::reply::Reply;
use crate::webhook::Webhook;

/// One message of a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    User(String),
    /// A user's message and who wrote it.
    UserWithAuthor {
        author: MessageAuthor,
        text: String,
    },
    Assistant(String),
    /// The calls one run made of the program's own tools, and the results
    /// the program gave them.
    ClientToolResults(Vec<ClientToolResult>),
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self::User(text.into())
    }

    /// Behaviour rule B30, who wrote a message (`BEHAVIOUR.md`).
    pub fn user_with_author(author: MessageAuthor, text: impl Into<String>) -> Self {
        Self::UserWithAuthor {
            author,
            text: text.into(),
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::Assistant(text.into())
    }

    /// Whether the user wrote the message, whoever its author is.
    fn is_users(&self) -> bool {
        matches!(self, Self::User(_) | Self::UserWithAuthor { .. })
    }
}

text_value! {
    /// Who wrote a user's message, as the program names them: 1 to 64
    /// characters, not all white space, with no control character or line
    /// break.
    MessageAuthor: MessageAuthorError
}

/// The longest author AURA takes, in characters.
const LONGEST_MESSAGE_AUTHOR: usize = 64;

impl TryFrom<String> for MessageAuthor {
    type Error = MessageAuthorError;

    /// Behaviour rule B30, who wrote a message (`BEHAVIOUR.md`): the rules
    /// AURA reads a message's `name` with, in the order it checks them.
    /// U+2028 and U+2029 break a line without being control characters.
    fn try_from(text: String) -> Result<Self, MessageAuthorError> {
        if text.trim().is_empty() {
            return Err(MessageAuthorError::Blank);
        }
        let chars = text.chars().count();
        if chars > LONGEST_MESSAGE_AUTHOR {
            return Err(MessageAuthorError::TooLong { chars });
        }
        if text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(MessageAuthorError::ControlCharacter);
        }
        Ok(Self(text))
    }
}

/// The messages of a conversation so far, in order. It may be empty, and it
/// may end with either side's message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    messages: Vec<Message>,
}

impl History {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, message: Message) {
        self.messages.push(message);
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// The conversation that asks the given prompt after these messages.
    pub fn prompt(self, prompt: Prompt) -> Conversation {
        Conversation {
            earlier: self,
            prompt,
            prompt_author: None,
            client_tool_results: Vec::new(),
        }
    }

    /// The history with only its newest turns, at most the number given.
    ///
    /// Behaviour rule B23, capping a history (`BEHAVIOUR.md`).
    pub fn newest_turns(mut self, turns: usize) -> Self {
        // Every turn but the assistant messages before the first user
        // message starts at a user message, so the newest turns start at the
        // user message that many from the end. With fewer user messages than
        // that, every turn fits, those leading assistant messages included.
        let first_kept = match turns.checked_sub(1) {
            None => self.messages.len(),
            Some(newer_turns) => self
                .messages
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, message)| message.is_users())
                .nth(newer_turns)
                .map_or(0, |(index, _)| index),
        };
        self.messages.drain(..first_kept);
        self
    }
}

impl FromIterator<Message> for History {
    /// Behaviour rule B23, capping a history (`BEHAVIOUR.md`).
    fn from_iter<I: IntoIterator<Item = Message>>(messages: I) -> Self {
        Self {
            messages: messages.into_iter().collect(),
        }
    }
}

text_value! {
    /// What the user asks a run: text that is not blank.
    Prompt: TextError
}

impl TryFrom<String> for Prompt {
    type Error = TextError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, TextError> {
        refuse_blank(text, TextError::blank(TextKind::Prompt)).map(Self)
    }
}

/// What a run answers: the messages so far, the user's prompt after them,
/// and the results of the calls earlier runs made of the program's own
/// tools while answering the prompt, one list for each run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    earlier: History,
    prompt: Prompt,
    prompt_author: Option<MessageAuthor>,
    client_tool_results: Vec<Vec<ClientToolResult>>,
}

impl Conversation {
    /// A conversation of one prompt.
    pub fn new(prompt: Prompt) -> Self {
        History::new().prompt(prompt)
    }

    pub fn earlier(&self) -> &History {
        &self.earlier
    }

    pub fn prompt(&self) -> &Prompt {
        &self.prompt
    }

    /// The conversation with the given author for its prompt.
    ///
    /// Behaviour rule B30, who wrote a message (`BEHAVIOUR.md`).
    pub fn with_prompt_author(mut self, author: MessageAuthor) -> Self {
        self.prompt_author = Some(author);
        self
    }

    pub fn prompt_author(&self) -> Option<&MessageAuthor> {
        self.prompt_author.as_ref()
    }

    /// The conversation with the given results of one run's calls of the
    /// program's own tools after its prompt, so the next run that answers
    /// it reads them. Results the program gives none of add nothing.
    ///
    /// Behaviour rule B32, client tools (`BEHAVIOUR.md`).
    pub fn with_client_tool_results(
        mut self,
        results: impl IntoIterator<Item = ClientToolResult>,
    ) -> Self {
        let results: Vec<_> = results.into_iter().collect();
        if !results.is_empty() {
            self.client_tool_results.push(results);
        }
        self
    }

    /// The results of each earlier run's calls of the program's own tools,
    /// oldest first.
    pub fn client_tool_results(&self) -> &[Vec<ClientToolResult>] {
        &self.client_tool_results
    }

    /// The messages so far, then the prompt as the user's message, with its
    /// author when it has one, then the results of each run's client tool
    /// calls.
    fn into_messages(self) -> impl Iterator<Item = Message> {
        let Self {
            earlier,
            prompt,
            prompt_author,
            client_tool_results,
        } = self;
        earlier
            .messages
            .into_iter()
            .chain([prompt_message(prompt, prompt_author)])
            .chain(
                client_tool_results
                    .into_iter()
                    .map(Message::ClientToolResults),
            )
    }

    /// The history once the run that answered the prompt has ended.
    ///
    /// Behaviour rules B16, B30 and B32, rebuilding a conversation, who
    /// wrote a message and client tools (`BEHAVIOUR.md`): the prompt keeps
    /// its author, and the results of the client tool calls stay between
    /// the prompt and the answer. A run that ended calling client tools
    /// adds no answer and none of its calls, since they have no results.
    pub fn record(self, reply: &Reply) -> History {
        let mut history: History = self.into_messages().collect();
        match reply {
            Reply::Answered { text, .. } => history.push(Message::Assistant(text.clone())),
            Reply::Cancelled { partial, .. } => {
                history.push(Message::Assistant(cancelled_answer(partial)));
            }
            Reply::Failed { .. } | Reply::Parked { .. } | Reply::ClientToolCalls { .. } => {}
        }
        history
    }
}

/// The prompt as the user's message, with its author when it has one.
fn prompt_message(prompt: Prompt, author: Option<MessageAuthor>) -> Message {
    match author {
        Some(author) => Message::user_with_author(author, prompt),
        None => Message::User(prompt.into()),
    }
}

/// A cancelled run's partial answer, trimmed and marked as cancelled, so a
/// model reading the history knows it was cut short.
fn cancelled_answer(partial: &str) -> String {
    let partial = partial.trim();
    if partial.is_empty() {
        "[Cancelled before any answer]".to_owned()
    } else {
        format!("{partial}\n\n[Cancelled before the answer was finished]")
    }
}

/// What a run does when nobody holds its session's claim any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LivenessPolicy {
    Cancel,
    Continue,
}

/// What a start does when its session already has a run going or waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WhenBusy {
    /// AURA refuses the start as `session_busy`.
    Refuse,
    /// The run waits behind the session's other runs, and starts once they
    /// have ended.
    Queue,
}

/// Who made the key a start is sent with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyOrigin {
    /// The SDK, for one start alone.
    MadeBySdk,
    /// The program, which may have sent it before.
    GivenByProgram,
}

/// The longest timeout AURA takes for a run: a day.
const LONGEST_RUN_TIMEOUT_SECS: u32 = 86_400;

/// How long a run may take, 1 to 86400 seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunTimeout(NonZeroU32);

impl RunTimeout {
    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    pub fn from_secs(seconds: u64) -> Result<Self, TimeoutError> {
        u32::try_from(seconds)
            .ok()
            .filter(|seconds| *seconds <= LONGEST_RUN_TIMEOUT_SECS)
            .and_then(NonZeroU32::new)
            .map(Self)
            .ok_or(TimeoutError { seconds })
    }

    pub fn as_secs(self) -> NonZeroU32 {
        self.0
    }
}

text_value! {
    /// Text added after the agent's own system prompt for one run: not
    /// blank, and at most 32 KiB of UTF-8.
    Instructions: InstructionsError
}

/// The most bytes of UTF-8 AURA takes as a run's instructions, 32 KiB.
const LONGEST_INSTRUCTIONS_BYTES: usize = 32 * 1024;

impl TryFrom<String> for Instructions {
    type Error = InstructionsError;

    /// Behaviour rule B29, instructions for one run (`BEHAVIOUR.md`): the
    /// rules AURA reads `instructions` with, in the order it checks them.
    fn try_from(text: String) -> Result<Self, InstructionsError> {
        if text.trim().is_empty() {
            return Err(InstructionsError::Blank);
        }
        if text.len() > LONGEST_INSTRUCTIONS_BYTES {
            return Err(InstructionsError::TooLong { bytes: text.len() });
        }
        Ok(Self(text))
    }
}

/// The session a run goes on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum SessionTarget {
    /// A new session of its own.
    #[default]
    Fresh,
    /// The session the name gives, whatever agent ran there last.
    Named(SessionName),
    /// The session the name gives, only if its newest run was the same
    /// agent's as this one.
    NamedForAgent(SessionName),
}

/// What a start sends of the conversation its run answers.
#[derive(Debug, Clone)]
enum StartInput {
    /// The whole conversation, ending with the prompt.
    Supplied(Conversation),
    /// The prompt alone, whose history AURA reads from the session.
    FromSession {
        prompt: Prompt,
        prompt_author: Option<MessageAuthor>,
    },
}

/// A run to start: the conversation it answers and how it should go.
#[derive(Debug, Clone)]
pub struct StartRun {
    input: StartInput,
    session: SessionTarget,
    agent: Option<AgentName>,
    liveness: Option<LivenessPolicy>,
    timeout: Option<RunTimeout>,
    labels: Labels,
    instructions: Option<Instructions>,
    webhooks: Vec<Webhook>,
    mcp_servers: McpServers,
    claim_token: Option<ClaimToken>,
    when_busy: Option<WhenBusy>,
    idempotency_key: Option<IdempotencyKey>,
    client_tools: ClientTools,
}

impl StartRun {
    pub fn new(conversation: Conversation) -> Self {
        Self {
            input: StartInput::Supplied(conversation),
            session: SessionTarget::default(),
            agent: None,
            liveness: None,
            timeout: None,
            labels: Labels::new(),
            instructions: None,
            webhooks: Vec::new(),
            mcp_servers: McpServers::new(),
            claim_token: None,
            when_busy: None,
            idempotency_key: None,
            client_tools: ClientTools::new(),
        }
    }

    /// Sends the conversation's prompt alone, by its author, and has AURA
    /// read the run's history from the session's journal: each earlier
    /// run's prompt and answer. A conversation with messages before its
    /// prompt, or with client tool results, is refused, since AURA takes
    /// one user message and nothing else from such a start.
    ///
    /// Behaviour rule B34, AURA keeps the conversation (`BEHAVIOUR.md`).
    pub fn history_from_session(self) -> Result<Self, HistoryFromSessionError> {
        let input = match self.input {
            StartInput::Supplied(conversation) => {
                let Conversation {
                    earlier,
                    prompt,
                    prompt_author,
                    client_tool_results,
                } = conversation;
                if !earlier.messages.is_empty() {
                    return Err(HistoryFromSessionError::EarlierMessages);
                }
                if !client_tool_results.is_empty() {
                    return Err(HistoryFromSessionError::ClientToolResults);
                }
                StartInput::FromSession {
                    prompt,
                    prompt_author,
                }
            }
            from_session @ StartInput::FromSession { .. } => from_session,
        };
        Ok(Self { input, ..self })
    }

    pub fn session(mut self, session: SessionTarget) -> Self {
        self.session = session;
        self
    }

    pub fn agent(mut self, agent: AgentName) -> Self {
        self.agent = Some(agent);
        self
    }

    pub fn liveness(mut self, liveness: LivenessPolicy) -> Self {
        self.liveness = Some(liveness);
        self
    }

    pub fn timeout(mut self, timeout: RunTimeout) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn labels(mut self, labels: Labels) -> Self {
        self.labels = labels;
        self
    }

    /// Gives the run its own instructions, beside its agent's system
    /// prompt.
    ///
    /// Behaviour rule B29, instructions for one run (`BEHAVIOUR.md`).
    pub fn instructions(mut self, instructions: Instructions) -> Self {
        self.instructions = Some(instructions);
        self
    }

    /// Adds a URL AURA posts the run's events to. A start may name several.
    pub fn webhook(mut self, webhook: Webhook) -> Self {
        self.webhooks.push(webhook);
        self
    }

    /// Adds an MCP server the run may use. A start may name up to 8, no
    /// name twice.
    ///
    /// Behaviour rule B31, MCP servers for one run (`BEHAVIOUR.md`).
    pub fn mcp_server(mut self, server: McpServer) -> Result<Self, McpServersError> {
        self.mcp_servers.insert(server)?;
        Ok(self)
    }

    /// Sends the given claim token, so the run starts on a session whose
    /// claim the token holds.
    pub fn claim_token(mut self, token: ClaimToken) -> Self {
        self.claim_token = Some(token);
        self
    }

    /// What the start does when its session is busy. AURA refuses it unless
    /// it queues.
    ///
    /// Behaviour rule B27, queueing a start on a busy session
    /// (`BEHAVIOUR.md`).
    pub fn when_busy(mut self, when_busy: WhenBusy) -> Self {
        self.when_busy = Some(when_busy);
        self
    }

    /// Sends the start with the given key, so a start sent again with it
    /// finds the run the first one started. The SDK makes a key for a
    /// start given none.
    ///
    /// Behaviour rule B28, a start safe to send again (`BEHAVIOUR.md`).
    pub fn idempotency_key(mut self, key: IdempotencyKey) -> Self {
        self.idempotency_key = Some(key);
        self
    }

    /// Offers the run the given tools, which the program runs itself. A run
    /// that calls them ends with the calls as its reply. No tools offer
    /// none.
    ///
    /// Behaviour rule B32, client tools (`BEHAVIOUR.md`).
    pub fn client_tools(mut self, tools: ClientTools) -> Self {
        self.client_tools = tools;
        self
    }

    /// Takes out the key the program gave the start, if it gave one.
    pub(crate) fn take_idempotency_key(&mut self) -> Option<IdempotencyKey> {
        self.idempotency_key.take()
    }

    /// The conversation the start sends whole: none when the run's history
    /// comes from the session.
    pub(crate) fn conversation(&self) -> Option<&Conversation> {
        match &self.input {
            StartInput::Supplied(conversation) => Some(conversation),
            StartInput::FromSession { .. } => None,
        }
    }

    /// The start with the given conversation, sent whole, in place of what
    /// it sent.
    pub(crate) fn with_conversation(self, conversation: Conversation) -> Self {
        Self {
            input: StartInput::Supplied(conversation),
            ..self
        }
    }

    /// The id of the session the start names, when it names one by a `cs_`
    /// id, which AURA keeps as it is. AURA hashes any other name, a lane's
    /// `cl_` id included, into an id the SDK does not work out.
    pub(crate) fn target_session_id(&self) -> Option<SessionId> {
        match &self.session {
            SessionTarget::Fresh => None,
            SessionTarget::Named(name) | SessionTarget::NamedForAgent(name) => {
                SessionId::try_from(name.as_ref())
                    .ok()
                    .filter(|id| id.as_ref().starts_with("cs_"))
            }
        }
    }

    /// The request body, the call's headers, and who made the key the
    /// start is sent with.
    ///
    /// Behaviour rules B7, B20.6, B27, B28, B29, B30, B31, B32 and B34,
    /// starting a run, claiming a session, queueing a start, a start safe to
    /// send again, instructions, who wrote a message, MCP servers for one
    /// run, client tools and AURA keeping the conversation (`BEHAVIOUR.md`):
    /// the claim token the start was given, else the one the client keeps
    /// for the session the start names, goes in `x-aura-claim-token`, and
    /// the key the program gave, else a random one, in `idempotency-key`. A
    /// start whose history comes from the session sends its prompt as its
    /// one message, with `history` `HISTORY_SOURCE_SESSION`.
    pub(crate) fn into_request(
        self,
        token_the_client_keeps: Option<ClaimToken>,
    ) -> (pb::StartRunRequest, http::HeaderMap, KeyOrigin) {
        let Self {
            input,
            session,
            agent,
            liveness,
            timeout,
            labels,
            instructions,
            webhooks,
            mcp_servers,
            claim_token,
            when_busy,
            idempotency_key,
            client_tools,
        } = self;
        let (messages, history) = match input {
            StartInput::Supplied(conversation) => (
                conversation
                    .into_messages()
                    .flat_map(chat_messages)
                    .collect(),
                pb::HistorySource::HISTORY_SOURCE_UNSPECIFIED,
            ),
            StartInput::FromSession {
                prompt,
                prompt_author,
            } => (
                chat_messages(prompt_message(prompt, prompt_author)),
                pb::HistorySource::HISTORY_SOURCE_SESSION,
            ),
        };
        let (session_id, fail_on_agent_mismatch) = match session {
            SessionTarget::Fresh => (None, false),
            SessionTarget::Named(name) => (Some(name.into()), false),
            SessionTarget::NamedForAgent(name) => (Some(name.into()), true),
        };
        let when_busy = match when_busy {
            None => pb::StartWhenBusy::START_WHEN_BUSY_UNSPECIFIED,
            Some(WhenBusy::Refuse) => pb::StartWhenBusy::START_WHEN_BUSY_REFUSE,
            Some(WhenBusy::Queue) => pb::StartWhenBusy::START_WHEN_BUSY_QUEUE,
        };
        let liveness_policy = match liveness {
            None => pb::StartLivenessPolicy::START_LIVENESS_POLICY_UNSPECIFIED,
            Some(LivenessPolicy::Cancel) => pb::StartLivenessPolicy::START_LIVENESS_POLICY_CANCEL,
            Some(LivenessPolicy::Continue) => {
                pb::StartLivenessPolicy::START_LIVENESS_POLICY_CONTINUE
            }
        };
        let request = pb::StartRunRequest {
            messages,
            agent: agent.map(String::from),
            session_id,
            timeout_secs: timeout.map(|timeout| timeout.as_secs().get()),
            fail_on_agent_mismatch,
            liveness_policy: liveness_policy.into(),
            instructions: instructions.map(String::from),
            mcp_servers: mcp_servers.iter().map(mcp_server_message).collect(),
            when_busy: when_busy.into(),
            client_tools: client_tools.to_messages(),
            history: history.into(),
            ..Default::default()
        };
        let mut headers = http::HeaderMap::new();
        if let Some(value) = labels.header_value() {
            headers.insert(METADATA_HEADER, value);
        }
        for webhook in &webhooks {
            headers.append(WEBHOOK_HEADER, webhook.header_value());
        }
        if let Some(token) = claim_token.or(token_the_client_keeps) {
            headers.insert(CLAIM_TOKEN_HEADER, token.header_value());
        }
        let (key, key_origin) = match idempotency_key {
            Some(key) => (key, KeyOrigin::GivenByProgram),
            None => (IdempotencyKey::random(), KeyOrigin::MadeBySdk),
        };
        headers.insert(IDEMPOTENCY_KEY_HEADER, key.header_value());
        (request, headers, key_origin)
    }
}

/// A message as the start sends it, its author in `name`, and the results
/// of client tool calls as the messages that make the calls and answer them.
///
/// Behaviour rules B30 and B32, who wrote a message and client tools
/// (`BEHAVIOUR.md`).
fn chat_messages(message: Message) -> Vec<pb::ChatMessage> {
    let (role, content, name) = match message {
        Message::User(text) => (pb::ChatRole::CHAT_ROLE_USER, text, None),
        Message::UserWithAuthor { author, text } => (
            pb::ChatRole::CHAT_ROLE_USER,
            text,
            Some(String::from(author)),
        ),
        Message::Assistant(text) => (pb::ChatRole::CHAT_ROLE_ASSISTANT, text, None),
        Message::ClientToolResults(results) => return client_tools::chat_messages(results),
    };
    vec![pb::ChatMessage {
        role: role.into(),
        content: Some(content),
        name,
        ..Default::default()
    }]
}

/// An MCP server as the start sends it, its URL and header values whole.
///
/// Behaviour rules B7 and B19, starting a run and secrets never print
/// (`BEHAVIOUR.md`).
fn mcp_server_message(server: &McpServer) -> pb::McpServer {
    pb::McpServer {
        name: server.name().to_string(),
        url: server.url().uri().to_string(),
        headers: server
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect(),
        tools: server
            .tool_names()
            .map(|tools| tools.iter().map(ToString::to_string).collect())
            .unwrap_or_default(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Usage;

    fn history_of(messages: &[Message]) -> History {
        messages.iter().cloned().collect()
    }

    #[test]
    fn a_history_collected_from_messages_holds_them_in_order() {
        let messages = [
            Message::assistant("Welcome"),
            Message::user("second"),
            Message::user("first"),
            Message::assistant("an answer"),
        ];

        assert_eq!(history_of(&messages).messages(), messages);
    }

    #[test]
    fn a_cap_keeps_each_newest_turn_whole_with_every_answer_after_its_prompt() {
        let history = history_of(&[
            Message::user("q1"),
            Message::assistant("a1"),
            Message::user("q2"),
            Message::assistant("a2, part one"),
            Message::assistant("a2, part two"),
        ]);

        assert_eq!(
            history.newest_turns(1).messages(),
            [
                Message::user("q2"),
                Message::assistant("a2, part one"),
                Message::assistant("a2, part two"),
            ]
        );
    }

    #[test]
    fn a_prompt_with_no_answer_is_a_turn_of_its_own() {
        let history = history_of(&[
            Message::user("q1"),
            Message::assistant("a1"),
            Message::user("q2, failed"),
            Message::user("q3"),
            Message::assistant("a3"),
        ]);

        assert_eq!(
            history.newest_turns(2).messages(),
            [
                Message::user("q2, failed"),
                Message::user("q3"),
                Message::assistant("a3"),
            ]
        );
    }

    #[test]
    fn assistant_messages_before_the_first_prompt_are_the_oldest_turn() {
        let messages = [
            Message::assistant("Welcome"),
            Message::user("q1"),
            Message::assistant("a1"),
        ];

        assert_eq!(history_of(&messages).newest_turns(2).messages(), messages);
        assert_eq!(
            history_of(&messages).newest_turns(1).messages(),
            [Message::user("q1"), Message::assistant("a1")]
        );
    }

    #[test]
    fn a_cap_of_zero_keeps_no_message() {
        let history = history_of(&[Message::assistant("Welcome"), Message::user("q1")]);

        assert_eq!(history.newest_turns(0), History::new());
    }

    #[test]
    fn a_recorded_history_caps_at_its_newest_prompts() {
        let first = Conversation::new("q1".parse().expect("a prompt")).record(&Reply::Failed {
            message: "provider returned 500".to_owned(),
            usage: Usage::default(),
        });
        let second = first
            .prompt("q2".parse().expect("a prompt"))
            .record(&Reply::Answered {
                text: "a2".to_owned(),
                usage: Usage::default(),
            });

        assert_eq!(
            second.newest_turns(1).messages(),
            [Message::user("q2"), Message::assistant("a2")]
        );
    }
}
