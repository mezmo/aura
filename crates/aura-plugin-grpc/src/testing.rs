mod fake;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use aura_plugin::host::{BusBackend, KvBackend, RecordBackend};
use aura_plugin::{
    AgentView, Expect, PluginBus, PluginKv, PluginRecords, PluginSession, ReportedStatus,
    RunDescription, RunHandle, RunId, SessionId, SessionTurn, ShuttingDown, StartError, StoreError,
};
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[allow(unused_imports)]
pub(crate) use fake::{Ctx, Fake, Launched};

type Stored = (Vec<u8>, Option<String>);

#[derive(Default)]
pub(crate) struct Memory {
    kv: Mutex<HashMap<String, Vec<u8>>>,
    /// Each record's value and group.
    records: Mutex<BTreeMap<String, Stored>>,
    topics: Mutex<HashMap<String, Vec<mpsc::UnboundedSender<Vec<u8>>>>>,
    down: AtomicBool,
    stalled: AtomicBool,
    /// Makes a claim land and still answer unavailable, as a claim the store
    /// took after the host stopped waiting does.
    late: AtomicBool,
    paused: tokio::sync::watch::Sender<bool>,
}

impl Memory {
    async fn up(&self) -> Result<(), StoreError> {
        let _ = self.paused.subscribe().wait_for(|paused| !paused).await;
        if self.stalled.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        if self.down.load(Ordering::Relaxed) {
            return Err(StoreError::Unavailable("the store is down".to_owned()));
        }
        Ok(())
    }
}

#[async_trait]
impl KvBackend for Memory {
    async fn get(&self, _namespace: &str, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        self.up().await?;
        Ok(self.kv.lock().unwrap().get(key).cloned())
    }

    async fn put(
        &self,
        _namespace: &str,
        key: &str,
        value: Vec<u8>,
        _ttl: Duration,
    ) -> Result<(), StoreError> {
        self.up().await?;
        self.kv.lock().unwrap().insert(key.to_owned(), value);
        Ok(())
    }

    async fn put_if_absent(
        &self,
        _namespace: &str,
        key: &str,
        value: Vec<u8>,
        _ttl: Duration,
    ) -> Result<bool, StoreError> {
        self.up().await?;
        {
            let mut kv = self.kv.lock().unwrap();
            if kv.contains_key(key) {
                return Ok(false);
            }
            kv.insert(key.to_owned(), value);
        }
        if self.late.load(Ordering::Relaxed) {
            return Err(StoreError::Unavailable(
                "the store answered late".to_owned(),
            ));
        }
        Ok(true)
    }
}

#[async_trait]
impl RecordBackend for Memory {
    async fn put(
        &self,
        _namespace: &str,
        key: &str,
        value: Vec<u8>,
        _ttl: Duration,
        group: Option<&str>,
        expect: Expect,
    ) -> Result<bool, StoreError> {
        self.up().await?;
        let mut records = self.records.lock().unwrap();
        if expect == Expect::Absent && records.contains_key(key) {
            return Ok(false);
        }
        records.insert(key.to_owned(), (value, group.map(str::to_owned)));
        Ok(true)
    }

    async fn list(
        &self,
        _namespace: &str,
        group: &str,
        after: Option<&str>,
        limit: usize,
        _max_bytes: usize,
    ) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        self.up().await?;
        let records = self.records.lock().unwrap();
        Ok(records
            .iter()
            .filter(|(key, (_, in_group))| {
                after.is_none_or(|after| key.as_str() > after) && in_group.as_deref() == Some(group)
            })
            .take(limit)
            .map(|(key, (value, _))| (key.clone(), value.clone()))
            .collect())
    }

    async fn delete(&self, _namespace: &str, key: &str) -> Result<bool, StoreError> {
        self.up().await?;
        Ok(self.records.lock().unwrap().remove(key).is_some())
    }
}

#[async_trait]
impl BusBackend for Memory {
    async fn publish(
        &self,
        _namespace: &str,
        topic: &str,
        payload: Vec<u8>,
    ) -> Result<(), StoreError> {
        self.up().await?;
        let topics = self.topics.lock().unwrap();
        for subscriber in topics.get(topic).into_iter().flatten() {
            let _ = subscriber.send(payload.clone());
        }
        Ok(())
    }

    async fn subscribe(
        &self,
        _namespace: &str,
        topic: &str,
    ) -> Result<BoxStream<'static, Vec<u8>>, StoreError> {
        self.up().await?;
        let (sender, receiver) = mpsc::unbounded_channel();
        self.topics
            .lock()
            .unwrap()
            .entry(topic.to_owned())
            .or_default()
            .push(sender);
        Ok(Box::pin(futures_util::stream::unfold(
            receiver,
            |mut receiver| async move { receiver.recv().await.map(|item| (item, receiver)) },
        )))
    }
}

/// A host whose stores live in memory, whose sessions sit under `acme.bot:k:`,
/// and whose runs the test hands it.
pub(crate) struct FakeHost {
    agent: AgentView,
    shutdown: CancellationToken,
    store: Arc<Memory>,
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
            store: Arc::default(),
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

    pub(crate) fn kv_value(&self, key: &str) -> Option<Vec<u8>> {
        self.store.kv.lock().unwrap().get(key).cloned()
    }

    pub(crate) fn store_down(&self) {
        self.store.down.store(true, Ordering::Relaxed);
    }

    pub(crate) fn store_up(&self) {
        self.store.down.store(false, Ordering::Relaxed);
        self.store.late.store(false, Ordering::Relaxed);
    }

    pub(crate) fn store_late(&self) {
        self.store.late.store(true, Ordering::Relaxed);
    }

    pub(crate) fn pause_store(&self) {
        self.store.paused.send_replace(true);
    }

    pub(crate) fn resume_store(&self) {
        self.store.paused.send_replace(false);
    }

    pub(crate) fn stall_store(&self) {
        self.store.stalled.store(true, Ordering::Relaxed);
    }

    pub(crate) async fn listen(&self, topic: &str) -> mpsc::UnboundedReceiver<Vec<u8>> {
        use aura_plugin::Host as _;

        let (sender, receiver) = mpsc::unbounded_channel();
        let mut heard = self.bus().subscribe(topic).await.unwrap();
        tokio::spawn(async move {
            while let Some(payload) = heard.next().await {
                if sender.send(payload).is_err() {
                    return;
                }
            }
        });
        receiver
    }

    pub(crate) async fn publish_now(&self, topic: &str, payload: Vec<u8>) {
        use aura_plugin::Host as _;

        self.bus().publish(topic, payload).await.unwrap();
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
    instance_key: Option<&str>,
) -> Arc<crate::plugin::Loaded> {
    let declared = crate::handshake::tests::declared(&[
        aura_plugin_proto::v1::tools_service_server::SERVICE_NAME,
    ]);
    let loaded = Arc::new(crate::plugin::Loaded::for_test(
        Arc::clone(entry),
        declared,
        instance_key.map(str::to_owned),
    ));
    entry.set_loaded(&loaded);
    loaded
}
