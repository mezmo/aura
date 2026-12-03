mod fake;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use aura_plugin::host::{BusBackend, Expect, KvBackend, RecordBackend};
use aura_plugin::{
    AgentView, PluginBus, PluginKv, PluginRecords, PluginSession, ReportedStatus, RunDescription,
    RunHandle, RunId, SessionId, SessionTurn, ShuttingDown, StartError, StoreError,
};
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use tokio_util::sync::CancellationToken;

#[allow(unused_imports)]
pub(crate) use fake::{Ctx, Fake, Launched};

/// Stores that refuse every call, since the gRPC contract serves none.
pub(crate) struct Unserved;

fn unserved() -> StoreError {
    StoreError::Unavailable("the grpc contract serves no stores".to_owned())
}

#[async_trait]
impl KvBackend for Unserved {
    async fn get(&self, _namespace: &str, _key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        Err(unserved())
    }

    async fn put(
        &self,
        _namespace: &str,
        _key: &str,
        _value: Vec<u8>,
        _ttl: Duration,
    ) -> Result<(), StoreError> {
        Err(unserved())
    }

    async fn put_if_absent(
        &self,
        _namespace: &str,
        _key: &str,
        _value: Vec<u8>,
        _ttl: Duration,
    ) -> Result<bool, StoreError> {
        Err(unserved())
    }
}

#[async_trait]
impl RecordBackend for Unserved {
    async fn put(
        &self,
        _namespace: &str,
        _key: &str,
        _value: Vec<u8>,
        _ttl: Duration,
        _group: &str,
        _expect: Expect,
    ) -> Result<bool, StoreError> {
        Err(unserved())
    }

    async fn list(
        &self,
        _namespace: &str,
        _group: &str,
        _after: Option<&str>,
        _limit: usize,
        _max_bytes: usize,
    ) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        Err(unserved())
    }

    async fn delete(&self, _namespace: &str, _key: &str) -> Result<bool, StoreError> {
        Err(unserved())
    }
}

#[async_trait]
impl BusBackend for Unserved {
    async fn publish(
        &self,
        _namespace: &str,
        _topic: &str,
        _payload: Vec<u8>,
    ) -> Result<(), StoreError> {
        Err(unserved())
    }

    async fn subscribe(
        &self,
        _namespace: &str,
        _topic: &str,
    ) -> Result<BoxStream<'static, Vec<u8>>, StoreError> {
        Err(unserved())
    }
}

/// A host with no stores, whose sessions sit under `acme.bot:k:`, and whose
/// runs the test hands it.
pub(crate) struct FakeHost {
    agent: AgentView,
    shutdown: CancellationToken,
    store: Arc<Unserved>,
    statuses: Mutex<Vec<(ReportedStatus, Option<String>)>>,
    turns: Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>,
    cancelled: Mutex<Vec<(RunId, Option<String>)>>,
    runs: Mutex<VecDeque<RunHandle>>,
    started: Mutex<Vec<RunDescription>>,
    spawned: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl FakeHost {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            agent: AgentView {
                id: "a".to_owned(),
                has_hitl: false,
            },
            shutdown: CancellationToken::new(),
            store: Arc::new(Unserved),
            statuses: Mutex::default(),
            turns: Mutex::default(),
            cancelled: Mutex::default(),
            runs: Mutex::default(),
            started: Mutex::default(),
            spawned: Mutex::default(),
        })
    }

    pub(crate) fn statuses(&self) -> Vec<(ReportedStatus, Option<String>)> {
        self.statuses.lock().unwrap().clone()
    }

    pub(crate) fn cancelled(&self) -> Vec<(RunId, Option<String>)> {
        self.cancelled.lock().unwrap().clone()
    }

    pub(crate) fn begin_shutdown(&self) {
        self.shutdown.cancel();
    }

    pub(crate) fn expect_run(&self, run: RunHandle) {
        self.runs.lock().unwrap().push_back(run);
    }

    pub(crate) fn started(&self) -> Vec<RunDescription> {
        self.started.lock().unwrap().clone()
    }

    pub(crate) async fn drain(&self) {
        loop {
            let spawned: Vec<_> = self.spawned.lock().unwrap().drain(..).collect();
            if spawned.is_empty() {
                return;
            }
            for task in spawned {
                let _ = task.await;
            }
        }
    }
}

#[async_trait]
impl aura_plugin::Host for FakeHost {
    fn agent(&self) -> &AgentView {
        &self.agent
    }

    fn shutdown(&self) -> CancellationToken {
        self.shutdown.child_token()
    }

    fn set_status(&self, status: ReportedStatus, reason: Option<String>) {
        self.statuses.lock().unwrap().push((status, reason));
    }

    fn session(&self, rest: &str) -> PluginSession {
        PluginSession::new(SessionId::new(format!("acme.bot:k:{rest}")).unwrap())
    }

    async fn await_turn(&self, session: &PluginSession) -> Result<SessionTurn, ShuttingDown> {
        if self.shutdown.is_cancelled() {
            return Err(ShuttingDown);
        }
        let lock = {
            let mut turns = self.turns.lock().unwrap();
            Arc::clone(turns.entry(session.id().clone()).or_default())
        };
        if let Ok(guard) = Arc::clone(&lock).try_lock_owned() {
            return Ok(SessionTurn::new(session.clone(), guard));
        }
        tokio::select! {
            biased;
            () = self.shutdown.cancelled() => Err(ShuttingDown),
            guard = lock.lock_owned() => Ok(SessionTurn::new(session.clone(), guard)),
        }
    }

    async fn start_run(
        &self,
        _turn: &SessionTurn,
        run: RunDescription,
    ) -> Result<RunHandle, StartError> {
        let handle = self.runs.lock().unwrap().pop_front();
        self.started.lock().unwrap().push(run);
        handle.ok_or_else(|| StartError::Failed {
            message: "the test gave the host no run".to_owned(),
        })
    }

    fn cancel_run(&self, run: RunId, reason: Option<String>) -> bool {
        self.cancelled.lock().unwrap().push((run, reason));
        true
    }

    fn spawn(&self, task: BoxFuture<'static, ()>) {
        let task = tokio::spawn(task);
        self.spawned.lock().unwrap().push(task);
    }

    fn kv(&self) -> PluginKv {
        PluginKv::new(Arc::clone(&self.store) as _, "ns")
    }

    fn records(&self) -> PluginRecords {
        PluginRecords::new(Arc::clone(&self.store) as _, "ns")
    }

    fn bus(&self) -> PluginBus {
        PluginBus::new(Arc::clone(&self.store) as _, "ns")
    }
}

pub(crate) fn loaded(
    entry: &Arc<crate::entry::EntryShared>,
    instance_key: &str,
) -> Arc<crate::plugin::Loaded> {
    let declared = crate::handshake::tests::declared(&[
        aura_plugin_proto::v1::tools_service_server::SERVICE_NAME,
    ]);
    let loaded = Arc::new(crate::plugin::Loaded::for_test(
        Arc::clone(entry),
        declared,
        instance_key,
    ));
    entry.set_loaded(&loaded);
    loaded
}
