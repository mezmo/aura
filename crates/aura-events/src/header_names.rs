//! Names of the HTTP headers the server sets for its clients, or reads
//! from them.

/// The run that answers a chat completion served from the runtime.
pub const RUN_ID: &str = "x-aura-run-id";

/// The runtime session the run is on. It is one of the chat's lanes, named
/// the way the runtime API names sessions.
pub const SESSION_ID: &str = "x-aura-session-id";

/// The token a session's claim is held with, in its hyphenated form.
pub const CLAIM_TOKEN: &str = "x-aura-claim-token";

/// The key a client gives a start so it can send the start again, named
/// as in the IETF's `Idempotency-Key` draft.
pub const IDEMPOTENCY_KEY: &str = "idempotency-key";

/// A URL a start asks AURA to post its run's events to, with the types of
/// the events to post.
pub const WEBHOOK: &str = "x-aura-webhook";

/// The request headers AURA never forwards to another connection, such as
/// an MCP server or a HITL webhook, whatever a `headers_from_request`
/// mapping names. A webhook's URL may hold a token in its path.
pub const NEVER_FORWARDED: &[&str] = &[CLAIM_TOKEN, WEBHOOK];
