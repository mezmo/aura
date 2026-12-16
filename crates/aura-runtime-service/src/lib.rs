//! The AURA runtime contract (`aura-runtime-proto`) served over the agent
//! runtime, so a program can start, follow, cancel, list and watch runs,
//! answer the approvals they wait on, follow or claim a session, and watch
//! what the runtime tells an operator, with the SDK instead of the HTTP
//! routes.
//!
//! Each call reads its request into typed values, calls the
//! [`AgentRuntime`] as the matching HTTP route does, and writes the answer
//! in the contract's messages. What needs deciding is decided in the
//! runtime. A refusal is a [`connectrpc::ConnectError`] with one
//! `aura.runtime.v1.ErrorDetail` whose `type` is the word the contract's
//! table gives.

mod answer_approval;
mod cancel;
mod claim;
mod client_error;
mod contract_version;
mod follow;
mod follow_session;
mod list;
mod refusal;
mod start;
mod streams;
mod summary;
mod watch;
mod watch_runs;
mod watch_runtime;
mod webhooks;

use std::sync::Arc;
use std::time::Duration;

use aura::hitl::PendingApprovals;
use aura::runtime::AgentRuntime;
use aura_config::Config;
use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::aura::runtime::v1::RuntimeServiceExt as _;
use connectrpc::{RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream};
use tokio_util::sync::CancellationToken;

use refusal::Refusal;

pub use start::StartRunReached;
pub use webhooks::{RunWebhooks, WebhookRefusal};

/// What the service needs to start and read runs.
pub struct ServiceState {
    /// The runtime that owns the sessions and their runs.
    pub runtime: Arc<AgentRuntime>,
    /// The registry of the approvals the runtime's runs wait on.
    pub pending_approvals: PendingApprovals,
    /// The loaded agents.
    pub agent_configs: Arc<Vec<Config>>,
    /// The default agent's alias, or its name when it has none.
    pub default_agent: Option<String>,
    /// The server's streaming timeout.
    pub streaming_timeout: Option<Duration>,
    /// Cancelled once the server begins shutting down.
    pub shutting_down: CancellationToken,
    /// Whether a failed run's provider error reaches clients in full.
    pub debug_provider_errors: bool,
    /// What reads a start's webhooks and posts its run's events to them.
    pub run_webhooks: Arc<dyn RunWebhooks>,
}

impl ServiceState {
    /// The configuration a start that names no agent runs: the only loaded
    /// one, else the default agent's.
    fn config_for_unnamed_agent(&self) -> Option<Config> {
        if self.agent_configs.len() == 1 {
            return self.agent_configs.first().cloned();
        }
        let name = self.default_agent.as_deref()?;
        self.agent_configs
            .iter()
            .find(|config| config.agent.alias.as_deref().unwrap_or(&config.agent.name) == name)
            .cloned()
    }

    /// The loaded agent whose alias, or name when it has none, is the given
    /// name.
    fn config_named(&self, name: &str) -> Option<Config> {
        self.agent_configs
            .iter()
            .find(|config| config.agent_id() == name)
            .cloned()
    }
}

/// The contract's `RuntimeService`, served over the given state.
#[derive(Clone)]
pub struct AuraRuntimeService {
    state: Arc<ServiceState>,
}

impl AuraRuntimeService {
    pub fn new(state: ServiceState) -> Self {
        Self {
            state: Arc::new(state),
        }
    }

    /// A Connect router that serves the contract's calls.
    pub fn router(self) -> connectrpc::Router {
        Arc::new(self).register(connectrpc::Router::new())
    }
}

#[allow(
    refining_impl_trait,
    reason = "the generated trait's opaque return types, named"
)]
impl pb::RuntimeService for AuraRuntimeService {
    async fn start_run(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::StartRunRequest>,
    ) -> ServiceResult<pb::StartRunResponse> {
        // The server around the service reports a start the framework
        // refused before this method, and reads this to tell which.
        if let Some(reached) = ctx.extensions().get::<StartRunReached>() {
            reached.mark();
        }
        let request = request.to_owned_message();
        start::start_run(&self.state, ctx.headers(), request)
            .await
            .map(Response::new)
            .map_err(Refusal::into_error)
    }

    async fn follow_run(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::FollowRunRequest>,
    ) -> ServiceResult<ServiceStream<pb::FollowRunResponse>> {
        let request = request.to_owned_message();
        let client = contract_version::from_headers(ctx.headers()).map_err(Refusal::into_error)?;
        claim::no_claim_token_sent(ctx.headers()).map_err(Refusal::into_error)?;
        follow::follow_run(&self.state, client, request)
            .await
            .map(Response::stream)
            .map_err(Refusal::into_error)
    }

    async fn follow_session(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::FollowSessionRequest>,
    ) -> ServiceResult<ServiceStream<pb::FollowSessionResponse>> {
        let request = request.to_owned_message();
        let client = contract_version::from_headers(ctx.headers()).map_err(Refusal::into_error)?;
        follow_session::follow_session(&self.state, client, ctx.headers(), request)
            .await
            .map_err(Refusal::into_error)
    }

    async fn cancel_run(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::CancelRunRequest>,
    ) -> ServiceResult<pb::CancelRunResponse> {
        let request = request.to_owned_message();
        let client = contract_version::from_headers(ctx.headers()).map_err(Refusal::into_error)?;
        cancel::cancel_run(&self.state, client, request)
            .await
            .map(Response::new)
            .map_err(Refusal::into_error)
    }

    async fn answer_approval(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::AnswerApprovalRequest>,
    ) -> ServiceResult<pb::AnswerApprovalResponse> {
        let request = request.to_owned_message();
        contract_version::from_headers(ctx.headers()).map_err(Refusal::into_error)?;
        answer_approval::answer_approval(&self.state, request)
            .await
            .map(Response::new)
            .map_err(Refusal::into_error)
    }

    async fn watch_sessions(
        &self,
        ctx: RequestContext,
        _request: ServiceRequest<'_, pb::WatchSessionsRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchSessionsResponse>> {
        let client = contract_version::from_headers(ctx.headers()).map_err(Refusal::into_error)?;
        Ok(Response::stream(watch::watch_sessions(
            Arc::clone(&self.state),
            client,
        )))
    }

    async fn watch_runs(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::WatchRunsRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchRunsResponse>> {
        let request = request.to_owned_message();
        let client = contract_version::from_headers(ctx.headers()).map_err(Refusal::into_error)?;
        watch_runs::watch_runs(Arc::clone(&self.state), client, &request)
            .map(Response::stream)
            .map_err(Refusal::into_error)
    }

    async fn watch_runtime(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::WatchRuntimeRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchRuntimeResponse>> {
        let request = request.to_owned_message();
        let client = contract_version::from_headers(ctx.headers()).map_err(Refusal::into_error)?;
        watch_runtime::watch_runtime(&self.state, client, &request)
            .map(Response::stream)
            .map_err(Refusal::into_error)
    }

    async fn list_runs(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::ListRunsRequest>,
    ) -> ServiceResult<pb::ListRunsResponse> {
        let request = request.to_owned_message();
        let client = contract_version::from_headers(ctx.headers()).map_err(Refusal::into_error)?;
        list::list_runs(&self.state, client, request)
            .await
            .map(Response::new)
            .map_err(Refusal::into_error)
    }
}
