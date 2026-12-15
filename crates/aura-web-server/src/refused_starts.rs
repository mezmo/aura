//! The report of each start the server refuses before its run is admitted,
//! made from the answer the start got.
//!
//! Only the answer knows that a start was refused and with what status: a
//! start can be refused by the shutdown guard before any route reads it, by
//! an extractor before its handler runs, by the handler, or by the runtime.
//! So one layer around the start endpoints reads each answer and reports a
//! refusal to the runtime's operator events
//! ([`AgentRuntime::report_start_refused`]).

use std::sync::Arc;

use aura::runtime::{AgentRuntime, StartIngress, StartRefusalReason, StartRefused};
use aura_events::SessionId;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;

/// What a start endpoint's answer says of the start's run.
#[derive(Clone, Debug)]
pub(crate) enum StartAdmission {
    /// The run's `Accepted` is journaled.
    Admitted,
    /// The start was refused before its run was admitted.
    Refused(RefusedStart),
}

impl StartAdmission {
    /// A refusal with the given reason that names no session or agent.
    pub(crate) fn refused(reason: StartRefusalReason) -> Self {
        Self::Refused(RefusedStart {
            reason,
            session_id: None,
            agent: None,
        })
    }

    /// The given answer, saying this of its start.
    pub(crate) fn on(self, mut response: Response) -> Response {
        response.extensions_mut().insert(self);
        response
    }
}

/// A start refused before its run was admitted, as the code that refused
/// it knows it.
#[derive(Clone, Debug)]
pub(crate) struct RefusedStart {
    pub(crate) reason: StartRefusalReason,
    /// The runtime session the start named.
    pub(crate) session_id: Option<SessionId>,
    /// The agent the start named.
    pub(crate) agent: Option<String>,
}

/// The start endpoints the server serves, and the runtime their refusals
/// are reported to.
#[derive(Clone)]
pub(crate) struct StartEndpoints {
    runtime: Arc<AgentRuntime>,
    /// Whether `POST /aura/runs` is served.
    runs_api: bool,
    /// Whether chat completions start their runs on the runtime.
    runtime_chat_completions: bool,
}

impl StartEndpoints {
    pub(crate) fn new(
        runtime: Arc<AgentRuntime>,
        runs_api: bool,
        runtime_chat_completions: bool,
    ) -> Self {
        Self {
            runtime,
            runs_api,
            runtime_chat_completions,
        }
    }

    /// Where the given request comes in, when it asks a start endpoint to
    /// start a run.
    fn ingress_of(&self, request: &Request) -> Option<StartIngress> {
        if request.method() != Method::POST {
            return None;
        }
        match request.uri().path() {
            "/aura/runs" if self.runs_api => Some(StartIngress::RunsApi),
            "/v1/chat/completions" if self.runtime_chat_completions => {
                Some(StartIngress::ChatCompletions)
            }
            _ => None,
        }
    }
}

/// Middleware around the start endpoints that reports each start they
/// refuse before its run is admitted, once, with the status it was
/// answered with. An answer whose status is 2xx refuses nothing, and one
/// that says its run was admitted ([`StartAdmission::Admitted`]) is not a
/// refusal whatever its status. Otherwise the refusal is what the answer
/// says it is ([`StartAdmission::Refused`]), or, for an answer that says
/// nothing, such as an extractor's rejection, what its status says
/// ([`reason_from_status`]).
pub(crate) async fn report_refused_starts(
    State(endpoints): State<StartEndpoints>,
    request: Request,
    next: Next,
) -> Response {
    let Some(ingress) = endpoints.ingress_of(&request) else {
        return next.run(request).await;
    };
    let mut response = next.run(request).await;
    let admission = response.extensions_mut().remove::<StartAdmission>();
    let status = response.status();
    if status.is_success() {
        return response;
    }
    let refused = match admission {
        Some(StartAdmission::Admitted) => return response,
        Some(StartAdmission::Refused(refused)) => refused,
        None => RefusedStart {
            reason: reason_from_status(ingress, status),
            session_id: None,
            agent: None,
        },
    };
    endpoints.runtime.report_start_refused(StartRefused {
        ingress,
        session_id: refused.session_id,
        agent: refused.agent,
        reason: refused.reason,
        status: status.as_u16(),
    });
    response
}

/// The reason for a refusal whose answer says nothing of it, from its
/// status: a request the server could not read is `invalid_request`, a
/// chat completion's 404 names a model no agent is, and anything else is
/// `internal_error`.
fn reason_from_status(ingress: StartIngress, status: StatusCode) -> StartRefusalReason {
    match status {
        StatusCode::BAD_REQUEST
        | StatusCode::PAYLOAD_TOO_LARGE
        | StatusCode::UNSUPPORTED_MEDIA_TYPE
        | StatusCode::UNPROCESSABLE_ENTITY => StartRefusalReason::InvalidRequest,
        StatusCode::NOT_FOUND if ingress == StartIngress::ChatCompletions => {
            StartRefusalReason::AgentNotFound
        }
        _ => StartRefusalReason::InternalError,
    }
}

#[cfg(test)]
mod tests {
    use aura::runtime::{OperatorEvent, OperatorItem};
    use axum::Router;
    use axum::body::Body;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use futures_util::{FutureExt, StreamExt};
    use tower::ServiceExt;

    use super::*;
    use crate::types::AppState;

    /// The refused starts reported for a `POST /aura/runs` answered with
    /// the given status, saying the given thing of its start.
    async fn reported_for(
        status: StatusCode,
        admission: Option<StartAdmission>,
    ) -> Vec<StartRefused> {
        let runtime = AppState::for_tests(Vec::new()).runtime;
        let mut events = runtime.operator_events();
        let answer = move || async move {
            let response = status.into_response();
            match admission {
                Some(admission) => admission.on(response),
                None => response,
            }
        };
        let router = Router::new().route("/aura/runs", post(answer)).layer(
            axum::middleware::from_fn_with_state(
                StartEndpoints::new(Arc::clone(&runtime), true, false),
                report_refused_starts,
            ),
        );
        router
            .oneshot(
                Request::post("/aura/runs")
                    .body(Body::empty())
                    .expect("a request"),
            )
            .await
            .expect("the router answers");
        let mut reported = Vec::new();
        while let Some(Some(item)) = events.next().now_or_never() {
            if let OperatorItem::Event(OperatorEvent::StartRefused(refused)) = item {
                reported.push(refused);
            }
        }
        reported
    }

    /// An answer that says its run was admitted reports nothing, whatever
    /// its status, and neither does a 2xx.
    #[tokio::test]
    async fn an_admitted_start_or_a_2xx_reports_nothing() {
        for status in [
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            assert_eq!(
                reported_for(status, Some(StartAdmission::Admitted)).await,
                [],
                "{status}"
            );
        }
        assert_eq!(reported_for(StatusCode::OK, None).await, []);
    }

    /// An answer that says what its refusal was is reported as that, with
    /// its own status, and one that says nothing is reported by its status.
    #[tokio::test]
    async fn a_refusal_is_reported_as_its_answer_says_with_its_status() {
        let named = StartAdmission::Refused(RefusedStart {
            reason: StartRefusalReason::SessionBusy,
            session_id: Some(SessionId::new("s1").expect("a session id")),
            agent: Some("solo".to_owned()),
        });
        assert_eq!(
            reported_for(StatusCode::CONFLICT, Some(named)).await,
            [StartRefused {
                ingress: StartIngress::RunsApi,
                session_id: Some(SessionId::new("s1").expect("a session id")),
                agent: Some("solo".to_owned()),
                reason: StartRefusalReason::SessionBusy,
                status: 409,
            }]
        );
        for (status, reason) in [
            (StatusCode::BAD_REQUEST, StartRefusalReason::InvalidRequest),
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                StartRefusalReason::InvalidRequest,
            ),
            (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                StartRefusalReason::InvalidRequest,
            ),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                StartRefusalReason::InvalidRequest,
            ),
            (StatusCode::NOT_FOUND, StartRefusalReason::InternalError),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                StartRefusalReason::InternalError,
            ),
        ] {
            assert_eq!(
                reported_for(status, None).await,
                [StartRefused {
                    ingress: StartIngress::RunsApi,
                    session_id: None,
                    agent: None,
                    reason,
                    status: status.as_u16(),
                }],
                "{status}"
            );
        }
    }
}
