//! Names of the HTTP response headers the server sets for its clients.

/// The run that answers a chat completion served from the runtime.
pub const RUN_ID: &str = "x-aura-run-id";

/// The runtime session the run is on. It is one of the chat's lanes, named
/// the way the runtime API names sessions.
pub const SESSION_ID: &str = "x-aura-session-id";

/// The key a client gives a start so it can send the start again, named
/// as in the IETF's `Idempotency-Key` draft.
pub const IDEMPOTENCY_KEY: &str = "idempotency-key";
