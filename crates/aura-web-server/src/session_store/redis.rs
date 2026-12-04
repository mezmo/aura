//! Redis/Valkey session-store backend.
//!
//! The A2A task store ([`task_store`]), the HITL approval store
//! ([`approval_store`]), the skill-invocation store ([`skill_store`]), the
//! record store ([`record_store`]) and the event bus ([`event_bus`]) are all
//! Redis-backed, so A2A send/poll/list, conversational approvals, skill
//! rehydration, and — through `crate::a2a`'s bus bridge — A2A
//! streaming/subscribe/cancel all work across instances.
//! Session journals and run facts stay in memory on this backend too. Each submodule
//! documents its own key schema under the configured `key_prefix`. See
//! `docs/design/session-storage.md`.

mod approval_store;
mod event_bus;
mod record_store;
mod skill_store;
mod task_store;

use std::sync::Arc;

use a2a_server::TaskStore;
use async_trait::async_trait;
use aura::session_store::{
    ApprovalStore, EventBus, InMemoryJournalStore, InMemoryRunStore, JournalStore, RecordStore,
    RunStore, SessionStoreError, SkillInvocationStore,
};
use aura_config::{RedisSessionStoreConfig, SessionStoreBackend};
use redis::Client;
use redis::aio::{ConnectionManager, ConnectionManagerConfig};

use super::SessionStore;
use approval_store::RedisApprovalStore;
use event_bus::RedisEventBus;
use record_store::RedisRecordStore;
use skill_store::RedisSkillInvocationStore;
use task_store::RedisTaskStore;

pub struct RedisSessionStore {
    conn: ConnectionManager,
    tasks: Arc<RedisTaskStore>,
    approvals: Arc<RedisApprovalStore>,
    skills: Arc<RedisSkillInvocationStore>,
    journals: Arc<InMemoryJournalStore>,
    runs: Arc<InMemoryRunStore>,
    records: Arc<RedisRecordStore>,
    bus: Arc<RedisEventBus>,
}

impl RedisSessionStore {
    /// Connect and eagerly verify reachability (bounded by the configured
    /// connect timeout) so a misconfigured backend fails at startup, not on
    /// the first request.
    pub async fn connect(config: &RedisSessionStoreConfig) -> Result<Self, SessionStoreError> {
        let client =
            Client::open(config.url.as_str()).map_err(|e| SessionStoreError::InvalidUrl {
                reason: e.to_string(),
            })?;

        let timeout = config.connect_timeout;
        let manager_config = ConnectionManagerConfig::new()
            .set_connection_timeout(timeout)
            .set_response_timeout(timeout);
        let conn = tokio::time::timeout(
            timeout,
            ConnectionManager::new_with_config(client.clone(), manager_config),
        )
        .await
        .map_err(|_| SessionStoreError::ConnectTimeout { timeout })?
        .map_err(|e| SessionStoreError::Connect {
            reason: e.to_string(),
        })?;

        Ok(Self {
            tasks: Arc::new(RedisTaskStore::new(
                conn.clone(),
                &config.key_prefix,
                config.task_ttl_secs,
            )),
            approvals: Arc::new(RedisApprovalStore::new(conn.clone(), &config.key_prefix)),
            skills: Arc::new(RedisSkillInvocationStore::new(
                conn.clone(),
                &config.key_prefix,
                config.skills_ttl_secs,
            )),
            journals: Arc::new(InMemoryJournalStore::new()),
            runs: Arc::new(InMemoryRunStore::new()),
            records: Arc::new(RedisRecordStore::new(conn.clone(), &config.key_prefix)),
            bus: Arc::new(RedisEventBus::new(
                client,
                conn.clone(),
                &config.key_prefix,
                timeout,
            )),
            conn,
        })
    }
}

#[async_trait]
impl SessionStore for RedisSessionStore {
    fn backend(&self) -> SessionStoreBackend {
        SessionStoreBackend::Redis
    }

    fn approvals(&self) -> Arc<dyn ApprovalStore> {
        self.approvals.clone()
    }

    fn tasks(&self) -> Arc<dyn TaskStore> {
        self.tasks.clone()
    }

    fn skills(&self) -> Arc<dyn SkillInvocationStore> {
        self.skills.clone()
    }

    fn journals(&self) -> Arc<dyn JournalStore> {
        self.journals.clone()
    }

    fn runs(&self) -> Arc<dyn RunStore> {
        self.runs.clone()
    }

    fn records(&self) -> Arc<dyn RecordStore> {
        self.records.clone()
    }

    fn bus(&self) -> Arc<dyn EventBus> {
        self.bus.clone()
    }

    async fn ping(&self) -> Result<(), SessionStoreError> {
        let mut conn = self.conn.clone();
        redis::cmd("PING")
            .query_async::<()>(&mut conn)
            .await
            .map_err(|e| SessionStoreError::Request {
                reason: format!("ping failed: {e}"),
            })
    }
}

/// A TTL in whole milliseconds, at least one.
fn millis(ttl: std::time::Duration) -> u64 {
    u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX).max(1)
}

/// Map a redis failure on an established connection to the store error.
fn request_err(e: redis::RedisError) -> SessionStoreError {
    SessionStoreError::Request {
        reason: e.to_string(),
    }
}
