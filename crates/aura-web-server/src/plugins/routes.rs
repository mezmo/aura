//! Plugin routes: the table the host builds from each started instance's
//! `routes()`, and the routers that serve it on the API listener and on the
//! plugin listener.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use aura_plugin::{HttpMethod, HttpRequest, HttpResponse};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Request, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use tower_http::trace::TraceLayer;

use super::instance::{Instance, guarded_sync};
use super::{InstanceKey, PluginStartupError, Shared, startup_error};
use crate::handlers;
use crate::types::ActiveRequestGuard;

/// What the server gives the host to mount plugin routes.
pub struct RouteDeps {
    /// Whether a plugin listener runs beside the API listener.
    pub plugin_listener: bool,
}

const PREFIX: &str = "/plugins/";

/// How long a route request's body has to arrive.
pub(super) const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct RouteTable {
    /// By plugin name and instance key.
    prefixes: HashMap<(String, InstanceKey), Mounted>,
}

struct Mounted {
    instance: Arc<Instance>,
    routes: Vec<Route>,
}

/// An [`aura_plugin::RouteSpec`] whose path the host has checked.
struct Route {
    method: HttpMethod,
    path: RoutePath,
}

/// A route path: one or more segments of `[A-Za-z0-9._~-]` joined by `/`,
/// none of them `.` or `..`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RoutePath(String);

impl RoutePath {
    fn parse(path: &str) -> Option<Self> {
        is_route_path(path).then(|| Self(path.to_owned()))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RoutePath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl RouteTable {
    /// Reads `routes()` from every instance that started and checks them
    /// against the rules `PluginInstance::routes` lists.
    pub(crate) fn build(instances: &[Arc<Instance>]) -> Result<Self, PluginStartupError> {
        let mut prefixes = HashMap::new();
        for instance in instances.iter().filter(|i| i.host().is_some()) {
            let refuse = |why: String| {
                startup_error(format!(
                    "agent '{}': plugin `{}`: {why}",
                    instance.agent.id, instance.id
                ))
            };
            let specs = guarded_sync("routes", || instance.inner.routes())
                .map_err(|error| refuse(error.message))?;
            if specs.is_empty() {
                continue;
            }
            let Some(key) = instance.instance_key.get().cloned().flatten() else {
                return Err(refuse(
                    "it declares routes but start returned no instance key to mount them under"
                        .to_owned(),
                ));
            };
            let mut routes = Vec::with_capacity(specs.len());
            for spec in specs {
                let Some(path) = RoutePath::parse(&spec.path) else {
                    return Err(refuse(format!(
                        "the route path `{}` is not segments of A-Z, a-z, 0-9, `.`, `_`, `~` and \
                         `-` joined by `/`",
                        spec.path
                    )));
                };
                routes.push(Route {
                    method: spec.method,
                    path,
                });
            }
            for (i, route) in routes.iter().enumerate() {
                if routes[..i]
                    .iter()
                    .any(|earlier| earlier.method == route.method && earlier.path == route.path)
                {
                    return Err(refuse(format!(
                        "it declares {} `{}` twice",
                        route.method, route.path
                    )));
                }
            }
            prefixes.insert(
                (instance.plugin.to_owned(), key),
                Mounted {
                    instance: Arc::clone(instance),
                    routes,
                },
            );
        }

        Ok(Self { prefixes })
    }
}

/// Whether `path` is one or more segments of `[A-Za-z0-9._~-]` joined by
/// `/`, none of them `.` or `..`.
fn is_route_path(path: &str) -> bool {
    path.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-'))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Api,
    Plugin,
}

#[derive(Clone)]
struct Serving {
    shared: Arc<Shared>,
    side: Side,
}

impl Serving {
    fn table(&self) -> Option<&RouteTable> {
        self.shared.routes.get()
    }

    /// Whether this listener serves the routes, which mount on the API
    /// listener when no plugin listener runs.
    fn mounts(&self) -> bool {
        self.side == Side::Plugin || !self.shared.route_deps.plugin_listener
    }
}

/// The plugin routes the API listener serves: every route under
/// `/plugins/` when no plugin listener runs, and none otherwise.
pub(crate) fn api_router(shared: &Arc<Shared>) -> Router {
    let serving = Serving {
        shared: Arc::clone(shared),
        side: Side::Api,
    };
    if serving.table().is_none() {
        return Router::new();
    }
    Router::new()
        .route("/plugins/{*rest}", any(prefixed))
        .with_state(serving)
}

/// The plugin listener's router: every route under `/plugins/`.
pub(crate) fn plugin_router(shared: &Arc<Shared>) -> Router {
    let serving = Serving {
        shared: Arc::clone(shared),
        side: Side::Plugin,
    };
    Router::new()
        .route("/plugins/{*rest}", any(prefixed))
        .with_state(serving)
        .layer(TraceLayer::new_for_http())
}

async fn prefixed(State(serving): State<Serving>, request: Request) -> Response {
    if serving.shared.shutdown.is_cancelled() {
        return handlers::shutting_down_response();
    }
    let path = request.uri().path();
    let mounted = path
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(plugin, rest)| {
            let (key, below) = rest.split_once('/')?;
            let table = serving.table()?;
            let key = InstanceKey::parse(key.to_owned()).ok()?;
            let mounted = table.prefixes.get(&(plugin.to_owned(), key))?;
            Some((mounted, below.to_owned()))
        });
    let Some((mounted, below)) = mounted else {
        return not_found();
    };
    let candidates: Vec<&Route> = mounted
        .routes
        .iter()
        .filter(|route| serving.mounts() && route.path.as_str() == below)
        .collect();
    let instance = Arc::clone(&mounted.instance);
    dispatch(&serving, &instance, &candidates, below, request).await
}

/// Calls `instance` with the request for the route among `candidates` that
/// takes its method. A request body that has not arrived within
/// [`BODY_READ_TIMEOUT`] gets a 408, so a slow client cannot hold the
/// shutdown drain. The call counts in the drain until the response is ready.
async fn dispatch(
    serving: &Serving,
    instance: &Arc<Instance>,
    candidates: &[&Route],
    path: String,
    request: Request,
) -> Response {
    if candidates.is_empty() {
        return not_found();
    }
    let method = plugin_method(request.method());
    let route = candidates.iter().find(|route| Some(route.method) == method);
    let (Some(method), Some(route)) = (method, route) else {
        return method_not_allowed(candidates);
    };
    let _active = ActiveRequestGuard::waiting(Arc::clone(&serving.shared.tracker));
    let query = request.uri().query().map(str::to_owned);
    let headers = request
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
        .collect();
    let body =
        match tokio::time::timeout(BODY_READ_TIMEOUT, Bytes::from_request(request, &())).await {
            Ok(Ok(body)) => body,
            Ok(Err(rejection)) => return rejection.into_response(),
            Err(_) => return body_timed_out(),
        };
    let request = HttpRequest {
        method,
        path,
        query,
        headers,
        body: body.to_vec(),
    };
    match instance.handle_http(request).await {
        Ok(response) => into_response(response, instance, route),
        Err(error) => {
            tracing::error!(
                plugin = %instance.id,
                agent = %instance.agent.id,
                method = %route.method,
                route = %route.path,
                %error,
                "plugin handle_http failed; answering 500"
            );
            failed()
        }
    }
}

fn plugin_method(method: &Method) -> Option<HttpMethod> {
    (*method == Method::POST).then_some(HttpMethod::Post)
}

/// `response` for the caller, or a 500 for a 1xx status, which is no final
/// response, and for a status or header that is not valid HTTP.
fn into_response(response: HttpResponse, instance: &Instance, route: &Route) -> Response {
    let invalid = |what: String| {
        tracing::error!(
            plugin = %instance.id,
            agent = %instance.agent.id,
            method = %route.method,
            route = %route.path,
            "plugin handle_http returned {what}; answering 500"
        );
        failed()
    };
    let Some(status) = StatusCode::from_u16(response.status)
        .ok()
        .filter(|status| !status.is_informational())
    else {
        return invalid(format!("the status {}", response.status));
    };
    let mut answer = Response::builder().status(status);
    for (name, value) in response.headers {
        let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(&value),
        ) else {
            return invalid(format!("the invalid header `{name}`"));
        };
        answer = answer.header(name, value);
    }
    answer
        .body(Body::from(response.body))
        .unwrap_or_else(|_| failed())
}

fn not_found() -> Response {
    handlers::error_response(
        StatusCode::NOT_FOUND,
        "no plugin route at this path",
        "not_found",
    )
}

fn method_not_allowed(candidates: &[&Route]) -> Response {
    let mut methods: Vec<HttpMethod> = candidates.iter().map(|route| route.method).collect();
    methods.sort();
    methods.dedup();
    let allow = methods
        .iter()
        .map(|method| method.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let mut response = handlers::error_response(
        StatusCode::METHOD_NOT_ALLOWED,
        "the plugin route does not take this method",
        "method_not_allowed",
    );
    if let Ok(allow) = HeaderValue::from_str(&allow) {
        response.headers_mut().insert(header::ALLOW, allow);
    }
    response
}

fn failed() -> Response {
    handlers::error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "the plugin failed to answer",
        "internal_error",
    )
}

fn body_timed_out() -> Response {
    handlers::error_response(
        StatusCode::REQUEST_TIMEOUT,
        "the request body did not arrive in time",
        "request_timeout",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_paths_are_unreserved_segments() {
        for path in [
            "messages",
            "v1",
            "v2.1",
            ".well-known/probe.json",
            "a/b~c_d-e",
        ] {
            assert!(is_route_path(path), "{path}");
        }
        for path in [
            "", "/v1", "v1/", "a//b", "a/../b", ".", "v1:send", "a b", "{x}",
        ] {
            assert!(!is_route_path(path), "{path}");
        }
    }
}
