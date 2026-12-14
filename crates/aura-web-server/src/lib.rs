//! Aura web server — OpenAI-compatible API for aura agents.

pub mod a2a;
pub mod handlers;
pub mod metrics;
pub(crate) mod refused_starts;
pub mod runtime_api;
pub mod server;
pub mod session_store;
pub mod slack;
pub mod streaming;
pub mod types;
pub mod webhooks;
