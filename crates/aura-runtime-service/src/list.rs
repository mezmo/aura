//! `ListRuns`: one page of run summaries.

use aura::runtime::{PageLimit, RunPage, RunQuery, RunSnapshot};
use aura::session_store::RunStatus;
use aura_events::run::RunMetadata;
use aura_events::{RunId, SessionId};
use aura_runtime_proto::aura::runtime::v1 as pb;

use crate::ServiceState;
use crate::contract_version::ContractVersion;
use crate::refusal::{Refusal, no_agent, store_fault};
use crate::summary;

/// One page of the runs the request selects, as `GET /aura/runs` lists
/// them, with the cursor of the next page in `next_cursor`. A request is
/// read into a [`RunQuery`], and its `agent` checked, before the store is
/// read, as [`run_query`] and [`listed_agent`] read them. Each summary is
/// the one a client of the given contract version reads.
pub(crate) async fn list_runs(
    state: &ServiceState,
    client: ContractVersion,
    request: pb::ListRunsRequest,
) -> Result<pb::ListRunsResponse, Refusal> {
    let agent = listed_agent(state, request.agent.clone())?;
    let query = run_query(request)?;
    let (runs, next) = match agent {
        Some(agent) => page_of_agent_runs(state, query, &agent).await?,
        None => {
            let page = runtime_page(state, &query).await?;
            (page.runs().to_vec(), page.next())
        }
    };
    Ok(pb::ListRunsResponse {
        runs: runs.iter().map(|run| summary::run(run, client)).collect(),
        next_cursor: next.map(|run| run.to_string()),
        ..Default::default()
    })
}

/// The agent a listing names, by its alias or its name when it has none,
/// as a start names one. A name no loaded agent has is refused as
/// `agent_not_found`, as a start naming it is.
fn listed_agent(state: &ServiceState, agent: Option<String>) -> Result<Option<String>, Refusal> {
    match agent {
        Some(name) if state.config_named(&name).is_none() => Err(no_agent(&name)),
        agent => Ok(agent),
    }
}

/// One page of the given agent's runs among the runs the query selects,
/// with the run the next page starts after when the agent has more.
///
/// The runtime's query has no agent, so the runtime's pages for the query
/// are read in turn, keeping the agent's runs, until there is one run more
/// than the page holds or no page follows. The page is then cut as the
/// runtime cuts its own: at the query's limit, with the last run kept as
/// the next page's cursor.
async fn page_of_agent_runs(
    state: &ServiceState,
    mut store_query: RunQuery,
    agent: &str,
) -> Result<(Vec<RunSnapshot>, Option<RunId>), Refusal> {
    let limit = store_query.limit.get();
    let mut runs = Vec::new();
    loop {
        let page = runtime_page(state, &store_query).await?;
        runs.extend(
            page.runs()
                .iter()
                .filter(|run| run.facts().run().agent == agent)
                .cloned(),
        );
        match page.next() {
            Some(next) if runs.len() <= limit => store_query.after = Some(next),
            _ => break,
        }
    }
    if runs.len() <= limit {
        return Ok((runs, None));
    }
    runs.truncate(limit);
    let next = runs.last().map(|run| run.facts().run().run_id);
    Ok((runs, next))
}

async fn runtime_page(state: &ServiceState, query: &RunQuery) -> Result<RunPage, Refusal> {
    state
        .runtime
        .runs(query)
        .await
        .map_err(|error| store_fault(&error))
}

/// The query a listing asks for, all but its `agent`, which the runtime's
/// query cannot hold:
///
/// - Every `metadata` value is read together by
///   [`RunMetadata::from_pair_lists`], as the route reads its `metadata`
///   parameters, and the query selects the runs holding every pair. Pairs
///   that do not parse are an invalid request whose message names
///   `metadata` and never a value.
/// - A session id, status or cursor that does not parse is an invalid
///   request.
fn run_query(request: pb::ListRunsRequest) -> Result<RunQuery, Refusal> {
    let metadata = RunMetadata::from_pair_lists(request.metadata.iter().map(String::as_str))
        .map_err(|pairs| Refusal::invalid_request(format!("`metadata` {pairs}")))?;
    let session = request
        .session_id
        .map(SessionId::new)
        .transpose()
        .map_err(|_| Refusal::invalid_request("`session_id` must be a session id"))?;
    let status = request.status.map(run_status).transpose()?;
    let after = request
        .cursor
        .map(|cursor| cursor.parse())
        .transpose()
        .map_err(|_| Refusal::invalid_request("`cursor` must be a page's `next_cursor`"))?;
    Ok(RunQuery {
        session,
        chat: None,
        status,
        pending_approval: None,
        limit: request.limit.map(PageLimit::from).unwrap_or_default(),
        after,
        metadata,
    })
}

fn run_status(status: buffa::EnumValue<pb::RunStatus>) -> Result<RunStatus, Refusal> {
    match status.as_known() {
        Some(pb::RunStatus::RUN_STATUS_PREPARING) => Ok(RunStatus::Preparing),
        Some(pb::RunStatus::RUN_STATUS_QUEUED) => Ok(RunStatus::Queued),
        Some(pb::RunStatus::RUN_STATUS_RUNNING) => Ok(RunStatus::Running),
        Some(pb::RunStatus::RUN_STATUS_STOPPING) => Ok(RunStatus::Stopping),
        Some(pb::RunStatus::RUN_STATUS_FINISHED) => Ok(RunStatus::Finished),
        Some(pb::RunStatus::RUN_STATUS_CANCELLED) => Ok(RunStatus::Cancelled),
        Some(pb::RunStatus::RUN_STATUS_FAILED) => Ok(RunStatus::Failed),
        Some(pb::RunStatus::RUN_STATUS_PARKED) => Ok(RunStatus::Parked),
        Some(pb::RunStatus::RUN_STATUS_UNSPECIFIED) | None => {
            Err(Refusal::invalid_request("`status` must be a run status"))
        }
    }
}
