//! The host against an in-process plugin over real sockets.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aura_plugin::{
    AgentView, Host as _, HostHandle, HttpMethod, HttpRequest, PluginEntry, PluginError,
    PluginInstance, ReportedStatus, RunId, RunInfo, RunOrigin, ToolCall,
};
use aura_plugin_proto::v1::{
    self, answerer_service_server, background_service_server,
    http_handler_service_handle_request::Part as Sent,
    http_handler_service_handle_response::Part as Received, http_handler_service_server,
    inbox_service_client::InboxServiceClient, kv_service_client::KvServiceClient,
    tools_service_server,
};
use aura_plugin_proto::{
    CALL_ID, HOST_SOCKET_ENV, LIFELINE_ENV, LIFELINE_STDIN, LOG_LEVEL, PLUGIN_SOCKET_ENV,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::{Status, Streaming};

use crate::entry::{Link, MessageCheckpoint, Queued};
use crate::host::Streamed;
use crate::plugin::{GrpcPlugin, Instance};
use crate::supervisor::First;
use crate::testing::{Ctx, Fake, FakeHost};

const WAIT: Duration = Duration::from_secs(10);

const TOOLS: &str = tools_service_server::SERVICE_NAME;

const HTTP: &str = http_handler_service_server::SERVICE_NAME;

const ANSWERER: &str = answerer_service_server::SERVICE_NAME;

const BACKGROUND: &str = background_service_server::SERVICE_NAME;

fn entry(settings: serde_json::Value) -> PluginEntry {
    PluginEntry {
        id: "e".to_owned(),
        agent: AgentView {
            id: "a".to_owned(),
            has_hitl: true,
        },
        settings,
    }
}

fn settings() -> serde_json::Value {
    serde_json::json!({"command": "/bin/sh"})
}

fn configure(fake: &Arc<Fake>, settings: serde_json::Value) -> Result<Arc<Instance>, PluginError> {
    GrpcPlugin::with_launcher(fake.launcher())
        .instance(entry(settings))
        .map(Arc::new)
}

/// An entry of `fake` that waits `stop_grace` between SIGTERM and SIGKILL.
fn configure_stopping_within(fake: &Arc<Fake>, stop_grace: Duration) -> Arc<Instance> {
    let instance = GrpcPlugin::with_launcher(fake.launcher())
        .with_stop_grace(stop_grace)
        .instance(entry(settings()))
        .unwrap();
    Arc::new(instance)
}

async fn start_error(fake: &Arc<Fake>, settings: serde_json::Value) -> PluginError {
    let instance = configure(fake, settings).expect("configure takes the entry");
    instance.start().await.expect_err("the entry's start fails")
}

/// An entry of `fake` with `host` attached as `run_background` would attach it.
async fn started(fake: &Arc<Fake>) -> (Arc<Instance>, Arc<FakeHost>, HostHandle) {
    let instance = configure(fake, settings()).unwrap();
    instance.start().await.unwrap();
    let host = FakeHost::new();
    let handle: HostHandle = Arc::clone(&host) as _;
    instance.loaded().unwrap().attach(&handle);
    (instance, host, handle)
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let waited = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(WAIT, waited)
        .await
        .unwrap_or_else(|_| panic!("{what}"));
}

fn tool(name: &str, audience: v1::Audience) -> v1::ToolSpec {
    v1::ToolSpec {
        name: name.to_owned(),
        description: "Echoes".to_owned(),
        parameters: r#"{"type":"object"}"#.to_owned(),
        audience: audience as i32,
    }
}

fn route(method: v1::Method, path: &str) -> v1::RouteSpec {
    v1::RouteSpec {
        method: method as i32,
        path: path.to_owned(),
    }
}

#[tokio::test]
async fn startup_makes_the_setup_calls_in_order_in_a_clean_environment() {
    let fake = Fake::new("acme.bot", &[HTTP, TOOLS]);
    fake.on_catalog(|_, _| async {
        Ok(v1::ToolsServiceCatalogResponse {
            tools: vec![tool("echo", v1::Audience::Own)],
        })
    });
    fake.on_routes(|_, _| async {
        Ok(v1::HttpHandlerServiceRoutesResponse {
            routes: vec![route(v1::Method::Post, "hooks")],
        })
    });
    let settings = serde_json::json!({
        "command": "/bin/sh",
        "env": {"BOT_TOKEN": "t"},
        "config": {"team": "a"},
    });

    let instance = configure(&fake, settings).unwrap();

    assert_eq!(fake.calls(), ["Name", "Configure", "Catalog"]);
    assert_eq!(instance.tool_catalog()[0].name, "echo");
    let name = instance.name().unwrap();
    assert_eq!(name.name(), "acme.bot");
    assert_eq!(
        name.code(),
        crate::process::digest(std::path::Path::new("/bin/sh")).unwrap()
    );
    let configured = &fake.configures()[0];
    let facts = configured.facts.as_ref().unwrap();
    assert_eq!(facts.entry_id, "e");
    let agent = facts.agent.as_ref().unwrap();
    assert_eq!(agent.id, "a");
    assert_eq!(agent.may_raise_approvals, Some(true));
    assert_eq!(facts.config_json, r#"{"team":"a"}"#);
    assert!(!facts.pod_id.is_empty());
    assert_eq!(configured.started, None);

    let env = &fake.launches()[0].env;
    let allowed: BTreeSet<&str> = [
        "PATH",
        "HOME",
        "TMPDIR",
        "BOT_TOKEN",
        HOST_SOCKET_ENV,
        PLUGIN_SOCKET_ENV,
        LIFELINE_ENV,
    ]
    .into();
    assert!(
        env.keys().all(|name| allowed.contains(name.as_str())),
        "{env:?}"
    );
    assert_eq!(env["BOT_TOKEN"], "t");
    assert_eq!(env[LIFELINE_ENV], LIFELINE_STDIN);
    let host_socket = std::path::Path::new(&env[HOST_SOCKET_ENV]);
    let plugin_socket = std::path::Path::new(&env[PLUGIN_SOCKET_ENV]);
    assert_eq!(host_socket.file_name().unwrap(), "host.sock");
    assert_eq!(plugin_socket.parent(), host_socket.parent());

    let started = instance.start().await.unwrap();
    assert_eq!(started.instance_key.as_deref(), Some("k"));
    assert_eq!(
        fake.calls(),
        ["Name", "Configure", "Catalog", "Start", "Routes"]
    );
    assert_eq!(instance.routes()[0].path, "hooks");
}

#[tokio::test]
async fn name_carries_the_hosts_revision_and_services() {
    let fake = Fake::new("acme.bot", &[TOOLS]);

    let _instance = configure(&fake, settings()).unwrap();

    let host = fake.names()[0].host.clone().unwrap();
    assert_eq!(host, crate::handshake::host_info());
    assert_eq!(host.revision, v1::REVISION);
}

#[tokio::test]
async fn a_name_response_outside_the_rules_fails_the_start() {
    for revision in [0, v1::REVISION + 1] {
        let fake = Fake::new("acme.bot", &[TOOLS]);
        let mut named = fake.named();
        named.revision = revision;
        fake.on_name(move |_, _| {
            let named = named.clone();
            async move { Ok(named) }
        });
        let error = start_error(&fake, settings()).await;
        assert!(
            error.message.contains(&format!("revision {revision}")),
            "{error}"
        );
        assert!(!fake.calls().contains(&"Configure"));
    }
}

/// The first process stops once its setup fails, so a transient error from
/// `Configure` reaches the host as final and the host does not retry it.
#[tokio::test]
async fn a_transient_configure_error_fails_the_start_finally() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    fake.on_configure(|_, _| async {
        Ok(v1::PluginServiceConfigureResponse {
            reply: Some(v1::plugin_service_configure_response::Reply::Error(
                v1::PluginError {
                    kind: Some(v1::plugin_error::Kind::Transient(v1::TransientError {
                        message: "dependency not ready".to_owned(),
                        retry_after: None,
                    })),
                },
            )),
        })
    });

    let instance = configure(&fake, settings()).unwrap();

    let error = instance.start().await.unwrap_err();
    assert!(error.message.contains("dependency not ready"), "{error}");
    assert!(!error.is_transient(), "{error}");
}

/// The host stops a first process it does not keep as it stops any other,
/// with SIGTERM and its grace, and dropping the instance waits for it.
#[tokio::test]
async fn a_first_process_whose_setup_fails_gets_sigterm() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    fake.on_configure(|_, _| async { Err(Status::internal("the plugin panicked")) });

    let instance = configure(&fake, settings()).unwrap();

    assert!(instance.start().await.is_err());
    eventually("the process gets SIGTERM", || fake.signals() == ["SIGTERM"]).await;
}

/// A launched process whose connection breaks counts as gone at once, so calls
/// wait for the next process while the host stops this one.
#[tokio::test]
async fn a_severed_process_counts_as_gone_before_it_stops() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    fake.ignore_sigterm();
    let instance = configure_stopping_within(&fake, Duration::from_secs(2));
    instance.start().await.unwrap();

    fake.sever();

    eventually("the link waits for the next process", || {
        matches!(*instance.entry.link.borrow(), Link::Restarting)
    })
    .await;
    assert!(
        !fake.signals().contains(&"SIGKILL"),
        "the link changed before the process was stopped: {:?}",
        fake.signals()
    );
}

/// Settings the plugin cannot read still fail `configure`.
#[tokio::test]
async fn a_first_process_that_does_not_come_up_fails_the_start_and_not_configure() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    fake.on_configure(|_, _| async { Err(Status::internal("the plugin panicked")) });

    let instance = configure(&fake, settings()).unwrap();

    assert!(instance.name().is_none());
    assert!(instance.tool_catalog().is_empty());
    let error = instance.start().await.unwrap_err();
    assert!(error.message.contains("PluginService.Configure"), "{error}");
    assert!(
        !error.is_transient(),
        "the host never retries a first process's setup"
    );
    assert!(instance.entry.stop.is_cancelled());
    assert!(configure(&fake, serde_json::json!({"command": "/bin/sh", "bad": 1})).is_err());
}

#[tokio::test]
async fn the_config_reaches_the_plugin_as_aura_config_maps_its_toml() {
    let config = aura_config::load_config_from_str(
        r#"
[agent]
name = "a"
system_prompt = "Help."

[agent.llm]
provider = "openai"
api_key = "test"
model = "gpt-4o"

[[plugins]]
name = "grpc"

[plugins.settings]
command = "/bin/sh"

[plugins.settings.config]
team = "a"
slots = 8.0
"#,
    )
    .unwrap();
    let fake = Fake::new("acme.bot", &[TOOLS]);

    let _instance = configure(&fake, config.plugins[0].settings.to_value()).unwrap();

    let facts = fake.configures()[0].facts.clone().unwrap();
    let json: serde_json::Value = serde_json::from_str(&facts.config_json).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "team": "a",
            "slots": 8,
        })
    );
}

#[tokio::test]
async fn a_command_that_cannot_be_found_fails_configure() {
    let fake = Fake::new("acme.bot", &[]);

    let Err(error) = configure(&fake, serde_json::json!({"command": "/no/such/plugin"})) else {
        panic!("a missing executable fails configure");
    };

    assert!(error.message.contains("not an executable"), "{error}");
    assert!(fake.launches().is_empty());
}

#[tokio::test]
async fn inbox_limits_are_capped_follow_the_slots_and_need_an_answerer() {
    let limits = v1::InboxLimits { slots: 100 };
    let answers = Fake::new("acme.bot", &[ANSWERER]);
    answers.with_inbox(limits);

    let instance = configure(&answers, settings()).unwrap();
    let First::Ready {
        limits: Some(capped),
        ..
    } = &instance.first
    else {
        panic!("an ingress");
    };
    assert_eq!(capped.slots.get(), 64);
    assert_eq!(capped.per_session.get(), 512);
    assert_eq!(capped.waiting_sessions.get(), 512);

    let silent = Fake::new("acme.bot", &[TOOLS]);
    silent.with_inbox(limits);
    let error = start_error(&silent, settings()).await;
    assert!(error.message.contains("AnswererService"), "{error}");
}

#[tokio::test]
async fn a_catalog_entry_outside_the_contract_is_left_out() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    fake.on_catalog(|_, _| async {
        Ok(v1::ToolsServiceCatalogResponse {
            tools: vec![
                tool("kept", v1::Audience::Own),
                v1::ToolSpec {
                    audience: 9,
                    ..tool("later", v1::Audience::Own)
                },
                v1::ToolSpec {
                    audience: 0,
                    ..tool("unset", v1::Audience::Own)
                },
            ],
        })
    });
    let (instance, host, _handle) = started(&fake).await;

    let names: Vec<String> = instance
        .tool_catalog()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(names, ["kept"]);
    let (status, reason) = host.statuses().last().cloned().unwrap();
    assert_eq!(status, ReportedStatus::Degraded);
    let reason = reason.unwrap();
    assert!(
        reason.contains("`later`") && reason.contains("`unset`"),
        "{reason}"
    );
}

#[tokio::test]
async fn setup_calls_never_have_the_host_and_a_stale_call_id_is_refused() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    let seen = Arc::new(Mutex::new(None));
    let seen_in = Arc::clone(&seen);
    fake.on_configure(move |ctx: Ctx, _| {
        let seen = Arc::clone(&seen_in);
        async move {
            let got = KvServiceClient::new(ctx.host.clone())
                .get(ctx.request(v1::KvServiceGetRequest {
                    key: "k".to_owned(),
                }))
                .await
                .unwrap()
                .into_inner();
            let reserved = InboxServiceClient::new(ctx.host.clone())
                .reserve(ctx.request(v1::InboxServiceReserveRequest {
                    rest: "c".to_owned(),
                }))
                .await
                .unwrap()
                .into_inner();
            let mut stale = tonic::Request::new(v1::KvServiceGetRequest {
                key: "k".to_owned(),
            });
            stale
                .metadata_mut()
                .insert(CALL_ID, "pod-c999".parse().unwrap());
            let stale = KvServiceClient::new(ctx.host.clone())
                .get(stale)
                .await
                .unwrap_err();
            *seen.lock().unwrap() = Some((got, reserved, stale.code()));
            Ok(v1::PluginServiceConfigureResponse {
                reply: Some(v1::plugin_service_configure_response::Reply::Configured(
                    v1::Configured::default(),
                )),
            })
        }
    });

    let _instance = configure(&fake, settings()).unwrap();

    let (got, reserved, stale) = seen.lock().unwrap().take().unwrap();
    let Some(v1::kv_service_get_response::Reply::Error(v1::StoreError {
        kind: Some(v1::store_error::Kind::Invalid(invalid)),
    })) = got.reply
    else {
        panic!("{got:?}");
    };
    assert!(invalid.message.contains("PluginService.Configure"));
    assert!(
        matches!(
            reserved.reply,
            Some(v1::inbox_service_reserve_response::Reply::Error(
                v1::ReserveError {
                    kind: Some(v1::reserve_error::Kind::Unavailable(_))
                }
            ))
        ),
        "{reserved:?}"
    );
    assert_eq!(stale, tonic::Code::FailedPrecondition);
}

#[tokio::test]
async fn a_compressed_host_call_never_reaches_the_store() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    let (_instance, host, _handle) = started(&fake).await;
    let mut compressed = tonic::Request::new(v1::KvServicePutRequest {
        key: "k".to_owned(),
        value: b"v".to_vec(),
        ttl: Some(aura_plugin_proto::time::duration(Duration::from_secs(1))),
    });
    compressed
        .metadata_mut()
        .insert("grpc-encoding", "gzip".parse().unwrap());

    let refused = KvServiceClient::new(fake.host())
        .put(compressed)
        .await
        .unwrap_err();

    assert_eq!(refused.code(), tonic::Code::Unimplemented);
    assert_eq!(host.kv_value("k"), None);
}

/// The start names the cause rather than reading as a missing RPC.
#[tokio::test]
async fn a_plugin_that_answers_compressed_is_broken_not_unsupported() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    fake.compress_answers();

    let error = start_error(&fake, settings()).await;

    assert!(error.message.contains("compressed"), "{error}");
    assert!(!error.message.contains("does not implement"), "{error}");
}

#[tokio::test]
async fn a_process_that_exits_after_start_starts_again_with_the_state_start_returned() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    let (_instance, host, _handle) = started(&fake).await;
    assert_eq!(host.statuses(), [(ReportedStatus::Running, None)]);

    fake.crash();
    fake.served("Configure", 2).await;

    let configures = fake.configures();
    assert_eq!(configures[1].started.as_deref(), Some(&b"state"[..]));
    let calls = fake.calls();
    assert_eq!(calls.iter().filter(|call| **call == "Name").count(), 2);
    assert_eq!(calls.iter().filter(|call| **call == "Start").count(), 1);
    let launches = fake.launches();
    assert_ne!(
        launches[0].env[HOST_SOCKET_ENV],
        launches[1].env[HOST_SOCKET_ENV]
    );
    eventually("the entry runs again", || {
        host.statuses().last() == Some(&(ReportedStatus::Running, None))
            && host
                .statuses()
                .iter()
                .any(|(status, _)| *status == ReportedStatus::Degraded)
    })
    .await;
}

/// The channel never connects again, so a process left without its
/// connection is stopped and started again.
#[tokio::test]
async fn a_launched_process_whose_connection_breaks_is_stopped_and_started_again() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    let (_instance, host, _handle) = started(&fake).await;

    fake.sever();
    fake.served("Configure", 2).await;

    assert_eq!(fake.signals().first(), Some(&"SIGTERM"));
    assert_eq!(fake.launches().len(), 2);
    eventually("the entry runs again", || {
        host.statuses().last() == Some(&(ReportedStatus::Running, None))
            && host.statuses().iter().any(|(status, reason)| {
                *status == ReportedStatus::Degraded
                    && reason.as_deref()
                        == Some("the plugin's connection broke while its process ran")
            })
    })
    .await;
}

#[tokio::test]
async fn a_restart_whose_configure_fails_reports_the_entry_degraded_with_why() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    let (_instance, host, _handle) = started(&fake).await;
    fake.on_configure(|_, request| async move {
        let reply = match request.started {
            Some(_) => v1::plugin_service_configure_response::Reply::Error(v1::PluginError {
                kind: Some(v1::plugin_error::Kind::Failed(v1::PermanentError {
                    message: "the state is unreadable".to_owned(),
                })),
            }),
            None => {
                v1::plugin_service_configure_response::Reply::Configured(v1::Configured::default())
            }
        };
        Ok(v1::PluginServiceConfigureResponse { reply: Some(reply) })
    });

    fake.crash();

    eventually("the entry reports why it is down", || {
        host.statuses().last().is_some_and(|(status, reason)| {
            *status == ReportedStatus::Degraded
                && reason.as_deref().is_some_and(|reason| {
                    reason.starts_with("the plugin's process could not start again")
                        && reason.contains("the state is unreadable")
                })
        })
    })
    .await;
}

/// The state never reaches the new code.
#[tokio::test]
async fn a_restarted_process_of_another_build_fails_the_entry_for_good() {
    let declares = Fake::new("acme.bot", &[TOOLS]);
    let (instance, host, _handle) = started(&declares).await;
    let mut newer = declares.named();
    newer.serves.push(BACKGROUND.to_owned());
    declares.on_name(move |_, _| {
        let newer = newer.clone();
        async move { Ok(newer) }
    });

    declares.crash();

    let redeclared = crate::supervisor::redeclared("service list");
    eventually(
        "the entry fails",
        || matches!(&*instance.entry.link.borrow(), Link::Failed(reason) if *reason == redeclared),
    )
    .await;
    assert_eq!(declares.configures().len(), 1);
    assert_eq!(
        host.statuses().last(),
        Some(&(ReportedStatus::Degraded, Some(redeclared.clone())))
    );
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(declares.launches().len(), 2);
}

/// The replaced executable declares as the first did, so only its digest
/// tells the builds apart.
#[tokio::test]
async fn a_replaced_executable_fails_the_entry_for_good_before_it_launches() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("bot");
    std::fs::write(&program, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake = Fake::new("acme.bot", &[TOOLS]);
    let instance = configure(&fake, serde_json::json!({"command": program})).unwrap();
    instance.start().await.unwrap();
    let host = FakeHost::new();
    let handle: HostHandle = Arc::clone(&host) as _;
    instance.loaded().unwrap().attach(&handle);

    std::fs::write(&program, "#!/bin/sh\n# rebuilt\n").unwrap();
    fake.crash();

    let replaced = crate::supervisor::replaced();
    eventually(
        "the entry fails",
        || matches!(&*instance.entry.link.borrow(), Link::Failed(reason) if *reason == replaced),
    )
    .await;
    assert_eq!(
        host.statuses().last(),
        Some(&(ReportedStatus::Degraded, Some(replaced.clone())))
    );
    assert_eq!(fake.launches().len(), 1);
    assert_eq!(fake.configures().len(), 1);
}

#[tokio::test]
async fn a_process_that_exits_before_start_fails_the_start_and_stays_down() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    let instance = configure(&fake, settings()).unwrap();

    fake.crash();

    assert!(instance.start().await.is_err());
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(fake.launches().len(), 1);
}

#[tokio::test]
async fn dropping_the_entry_returns_once_sigterm_and_then_sigkill_have_stopped_it() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    let instance = configure_stopping_within(&fake, Duration::from_secs(1));
    instance.start().await.unwrap();
    fake.ignore_sigterm();

    drop(instance);

    assert_eq!(fake.signals(), ["SIGTERM", "SIGKILL"]);
}

#[tokio::test]
async fn dropping_the_entry_while_a_restart_configures_stops_the_new_process_with_sigterm() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    let instance = configure(&fake, settings()).unwrap();
    instance.start().await.unwrap();
    fake.on_configure(|_, request| async move {
        if request.started.is_some() {
            std::future::pending::<()>().await;
        }
        Ok(v1::PluginServiceConfigureResponse {
            reply: Some(v1::plugin_service_configure_response::Reply::Configured(
                v1::Configured::default(),
            )),
        })
    });

    fake.crash();
    eventually("the restart reaches Configure", || {
        fake.configures().len() == 2
    })
    .await;
    drop(instance);

    assert_eq!(fake.signals(), ["SIGTERM"]);
}

#[tokio::test]
async fn a_transient_start_is_tried_again_and_each_carries_its_call_metadata() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    let starts = Arc::new(Mutex::new(Vec::new()));
    let starts_in = Arc::clone(&starts);
    fake.on_start(move |ctx, request| {
        starts_in.lock().unwrap().push((request, ctx.metadata));
        let attempt = starts_in.lock().unwrap().len();
        async move {
            let reply = if attempt == 1 {
                v1::plugin_service_start_response::Reply::Error(v1::PluginError {
                    kind: Some(v1::plugin_error::Kind::Transient(v1::TransientError {
                        message: "the app is down".to_owned(),
                        retry_after: None,
                    })),
                })
            } else {
                v1::plugin_service_start_response::Reply::Started(v1::Started::default())
            };
            Ok(v1::PluginServiceStartResponse { reply: Some(reply) })
        }
    });
    let instance = configure(&fake, settings()).unwrap();

    assert!(instance.start().await.unwrap_err().is_transient());
    instance.start().await.unwrap();

    let starts = starts.lock().unwrap().clone();
    assert_eq!(starts.len(), 2);
    let call_id = starts[0].1.get(CALL_ID).unwrap().to_str().unwrap();
    assert!(call_id.starts_with(&format!("{}-c", instance.entry.pod())));
    assert!(starts[0].1.get(LOG_LEVEL).is_some());
}

fn request(path: &str, body: &[u8]) -> HttpRequest {
    HttpRequest {
        method: HttpMethod::Post,
        path: path.to_owned(),
        headers: vec![("host".to_owned(), b"aura.test".to_vec())],
        body: body.to_vec(),
    }
}

fn part(part: Received) -> v1::HttpHandlerServiceHandleResponse {
    v1::HttpHandlerServiceHandleResponse { part: Some(part) }
}

fn body(data: &[u8]) -> Received {
    Received::Body(data.to_vec())
}

fn end() -> Received {
    Received::End(())
}

fn replying(
    parts: Vec<v1::HttpHandlerServiceHandleResponse>,
    last: Option<Status>,
) -> impl Fn(
    Ctx,
    Streaming<v1::HttpHandlerServiceHandleRequest>,
) -> Streamed<v1::HttpHandlerServiceHandleResponse> {
    move |_ctx, mut requests| {
        let parts = parts.clone();
        let last = last.clone();
        let (sent, responses) = mpsc::channel(8);
        tokio::spawn(async move {
            while let Ok(Some(request)) = requests.message().await {
                if matches!(request.part, Some(Sent::End(_))) {
                    break;
                }
            }
            for part in parts {
                let _ = sent.send(Ok(part)).await;
            }
            if let Some(status) = last {
                let _ = sent.send(Err(status)).await;
            }
        });
        Box::pin(ReceiverStream::new(responses))
    }
}

fn head(status: u32) -> Received {
    Received::Head(v1::ResponseHead {
        status,
        headers: vec![v1::HttpHeader {
            name: "content-type".to_owned(),
            value: b"text/plain".to_vec(),
        }],
    })
}

fn routes() -> Arc<Fake> {
    Fake::new("acme.bot", &[HTTP])
}

#[tokio::test]
async fn a_route_answers_its_whole_body_at_end_and_skips_a_part_it_does_not_know() {
    let fake = routes();
    let (heads, mut heard) = mpsc::unbounded_channel();
    fake.on_handle(move |_ctx, mut requests| {
        let heads = heads.clone();
        let (sent, responses) = mpsc::channel(8);
        tokio::spawn(async move {
            let mut received = Vec::new();
            while let Ok(Some(request)) = requests.message().await {
                match request.part {
                    Some(Sent::Head(head)) => {
                        let _ = heads.send(head);
                    }
                    Some(Sent::Body(chunk)) => received.extend(chunk),
                    Some(Sent::End(_)) => break,
                    _ => {}
                }
            }
            for reply in [
                part(head(200)),
                part(body(&received)),
                v1::HttpHandlerServiceHandleResponse { part: None },
                part(body(b"!")),
                part(end()),
            ] {
                let _ = sent.send(Ok(reply)).await;
            }
        });
        Box::pin(ReceiverStream::new(responses))
    });
    let (instance, _host, handle) = started(&fake).await;

    let response = instance
        .handle_http(handle, request("hooks/a", b"hi"))
        .await
        .unwrap();

    assert_eq!(response.status, 200);
    assert_eq!(response.headers[0].0, "content-type");
    assert_eq!(response.body, b"hi!");
    let head = heard.recv().await.unwrap();
    assert_eq!(head.path_with_query, "/plugins/acme.bot/k/hooks/a");
    assert_eq!(head.method, v1::Method::Post as i32);
    assert!(head.respond_within.is_some());
    assert!(head.after_head.is_some());
}

#[tokio::test]
async fn a_body_the_plugin_fails_or_cuts_short_fails_the_response() {
    for (parts, last, message) in [
        (
            vec![part(head(200)), part(body(b"one"))],
            None,
            "before it finished the body",
        ),
        (
            vec![part(head(200)), part(body(b"one"))],
            Some(Status::internal("panicked")),
            "panicked",
        ),
    ] {
        let fake = routes();
        fake.on_handle(replying(parts, last));
        let (instance, _host, handle) = started(&fake).await;

        let failed = instance
            .handle_http(handle, request("hooks", b""))
            .await
            .unwrap_err();

        assert!(failed.message.contains(message), "{failed}");
    }
}

#[tokio::test]
async fn a_body_past_its_limit_fails_the_response() {
    let fake = routes();
    let half = vec![1; crate::limits::MAX_RESPONSE_BODY_LEN / 2 + 1];
    fake.on_handle(replying(
        vec![
            part(head(200)),
            part(body(&half)),
            part(body(&half)),
            part(end()),
        ],
        None,
    ));
    let (instance, _host, handle) = started(&fake).await;

    let failed = instance
        .handle_http(handle, request("hooks", b""))
        .await
        .unwrap_err();

    assert!(failed.message.contains("past the limit"), "{failed}");
}

#[tokio::test]
async fn a_route_with_no_head_or_an_unknown_first_part_fails() {
    for parts in [
        vec![],
        vec![part(end())],
        vec![
            v1::HttpHandlerServiceHandleResponse { part: None },
            part(head(200)),
        ],
    ] {
        let fake = routes();
        fake.on_handle(replying(parts, None));
        let (instance, _host, handle) = started(&fake).await;

        let failed = instance.handle_http(handle, request("hooks", b"")).await;

        assert!(failed.is_err());
    }
}

#[tokio::test]
async fn a_large_body_part_reaches_the_caller_whole() {
    let fake = routes();
    let large = vec![1; 1024 * 1024 + 3];
    fake.on_handle(replying(
        vec![part(head(200)), part(body(&large)), part(end())],
        None,
    ));
    let (instance, _host, handle) = started(&fake).await;

    let response = instance
        .handle_http(handle, request("hooks", b""))
        .await
        .unwrap();

    assert_eq!(response.body, large);
}

#[tokio::test]
async fn a_route_the_host_does_not_name_is_left_out_and_the_entry_reads_degraded() {
    let fake = routes();
    fake.on_routes(|_, _| async {
        Ok(v1::HttpHandlerServiceRoutesResponse {
            routes: vec![
                route(v1::Method::Post, "kept"),
                v1::RouteSpec {
                    method: 0,
                    ..route(v1::Method::Post, "unset")
                },
                v1::RouteSpec {
                    method: 42,
                    ..route(v1::Method::Post, "later")
                },
            ],
        })
    });

    let (instance, host, _handle) = started(&fake).await;

    let paths: Vec<String> = instance
        .routes()
        .into_iter()
        .map(|route| route.path)
        .collect();
    assert_eq!(paths, ["kept"]);
    let reason = host.statuses().last().cloned().unwrap().1.unwrap();
    assert!(
        reason.contains("`unset`") && reason.contains("`later`"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_call_holds_its_handles_until_it_returns() {
    let fake = Fake::new("acme.bot", &[HTTP, ANSWERER]);
    fake.with_inbox(v1::InboxLimits { slots: 1 });
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let released = Arc::new(std::sync::Mutex::new(Some(released)));
    fake.on_handle(move |ctx, mut requests| {
        let (sent, responses) = mpsc::channel(8);
        let released = released.lock().unwrap().take();
        tokio::spawn(async move {
            while let Ok(Some(request)) = requests.message().await {
                if matches!(request.part, Some(Sent::End(_))) {
                    break;
                }
            }
            let reserved = InboxServiceClient::new(ctx.host.clone())
                .reserve(ctx.request(v1::InboxServiceReserveRequest {
                    rest: "c".to_owned(),
                }))
                .await
                .unwrap()
                .into_inner();
            assert!(matches!(
                reserved.reply,
                Some(v1::inbox_service_reserve_response::Reply::Reservation(_))
            ));
            let reply = [
                part(Received::Head(v1::ResponseHead {
                    status: 204,
                    headers: Vec::new(),
                })),
                part(end()),
            ];
            for reply in reply {
                let _ = sent.send(Ok(reply)).await;
            }
            if let Some(released) = released {
                let _ = released.await;
            }
        });
        Box::pin(ReceiverStream::new(responses))
    });
    let (instance, _host, handle) = started(&fake).await;

    let response = instance
        .handle_http(handle, request("hooks", b""))
        .await
        .unwrap();
    assert_eq!(response.status, 204);
    assert_eq!(
        instance.entry.handles.len(),
        1,
        "the call still holds its place"
    );
    release.send(()).unwrap();

    eventually("the call's end lets the place go", || {
        instance.entry.handles.len() == 0
    })
    .await;
}

fn begun(state: &[u8], guidance: Option<&str>) -> v1::ToolsServiceBeginRunResponse {
    v1::ToolsServiceBeginRunResponse {
        reply: Some(v1::tools_service_begin_run_response::Reply::Begun(
            v1::Begun {
                state: state.to_vec(),
                guidance: guidance.map(str::to_owned),
            },
        )),
    }
}

fn json(json: &str) -> Option<v1::tools_service_call_tool_response::Output> {
    Some(v1::tools_service_call_tool_response::Output::Json(
        json.to_owned(),
    ))
}

#[tokio::test]
async fn a_run_scopes_calls_run_in_turn_with_the_state_each_leaves() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    fake.on_begin_run(|_, request| async move {
        assert_eq!(
            request.run.unwrap().origin.unwrap().kind,
            Some(v1::run_origin::Kind::Chat(()))
        );
        Ok(begun(b"0", Some("count")))
    });
    fake.on_call_tool(|_, request| async move {
        let n: u32 = String::from_utf8(request.state).unwrap().parse().unwrap();
        if n == 0 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(v1::ToolsServiceCallToolResponse {
            output: json(&format!(r#"{{"n":{n}}}"#)),
            state: Some((n + 1).to_string().into_bytes()),
        })
    });
    let (instance, _host, handle) = started(&fake).await;
    let run = RunInfo {
        run_id: RunId::mint(),
        origin: RunOrigin::Chat,
    };
    let scope = instance.begin_run(handle, run).await.unwrap();
    assert_eq!(scope.guidance().as_deref(), Some("count"));
    let call = || ToolCall {
        name: "count".to_owned(),
        args: serde_json::json!({}),
    };

    let (first, second) = tokio::join!(scope.call_tool(call()), scope.call_tool(call()));

    let seen: BTreeSet<u64> = [first.unwrap(), second.unwrap()]
        .iter()
        .map(|output| output["n"].as_u64().unwrap())
        .collect();
    assert_eq!(seen, [0, 1].into());
}

#[tokio::test]
async fn a_tool_error_reaches_the_model_and_an_answer_it_cannot_read_keeps_the_state() {
    let fake = Fake::new("acme.bot", &[TOOLS]);
    fake.on_begin_run(|_, _| async { Ok(begun(b"s0", None)) });
    let states = Arc::new(Mutex::new(Vec::new()));
    let states_in = Arc::clone(&states);
    fake.on_call_tool(move |_, request| {
        states_in.lock().unwrap().push(request.state.clone());
        let call = request.call.unwrap();
        async move {
            Ok(match call.name.as_str() {
                "fails" => v1::ToolsServiceCallToolResponse {
                    output: Some(v1::tools_service_call_tool_response::Output::Error(
                        v1::ToolError {
                            message: "no such ticket".to_owned(),
                        },
                    )),
                    state: Some(b"lost".to_vec()),
                },
                "silent" => v1::ToolsServiceCallToolResponse {
                    output: None,
                    state: Some(b"lost too".to_vec()),
                },
                "garbled" => v1::ToolsServiceCallToolResponse {
                    output: json("not json"),
                    state: Some(b"lost three".to_vec()),
                },
                _ => v1::ToolsServiceCallToolResponse {
                    output: json("{}"),
                    state: Some(vec![0; crate::limits::MAX_SCOPE_STATE_LEN + 1]),
                },
            })
        }
    });
    let (instance, _host, handle) = started(&fake).await;
    let run = RunInfo {
        run_id: RunId::mint(),
        origin: RunOrigin::Chat,
    };
    let scope = instance.begin_run(handle, run).await.unwrap();
    let call = |name: &str| ToolCall {
        name: name.to_owned(),
        args: serde_json::json!({}),
    };

    let failed = scope.call_tool(call("fails")).await.unwrap_err();
    assert_eq!(failed.message, "no such ticket");
    let silent = scope.call_tool(call("silent")).await.unwrap_err();
    assert!(silent.message.contains("no output"), "{silent}");
    let garbled = scope.call_tool(call("garbled")).await.unwrap_err();
    assert!(garbled.message.contains("not JSON"), "{garbled}");
    let oversized = scope.call_tool(call("grows")).await.unwrap_err();
    assert!(oversized.message.contains("scope state"), "{oversized}");
    assert_eq!(
        *states.lock().unwrap(),
        [
            b"s0".to_vec(),
            b"lost".to_vec(),
            b"lost".to_vec(),
            b"lost".to_vec()
        ],
        "a tool's error keeps the state it returns, and a call with no output, output that \
         is not JSON or past a limit keeps the state as it was"
    );
}

fn run_background(
    instance: &Arc<Instance>,
    host: HostHandle,
    stop: &CancellationToken,
) -> tokio::task::JoinHandle<Result<(), PluginError>> {
    let instance = Arc::clone(instance);
    let stop = stop.clone();
    tokio::spawn(async move { instance.run_background(host, stop).await })
}

#[tokio::test]
async fn background_work_hears_shutdown() {
    let fake = Fake::new("acme.bot", &[BACKGROUND]);
    let (heard, mut parts) = mpsc::unbounded_channel();
    fake.on_background(move |_, mut signals| {
        let heard = heard.clone();
        async move {
            let _ = heard.send(None);
            while let Ok(Some(signal)) = signals.message().await {
                let stop = matches!(
                    signal.part,
                    Some(v1::background_service_run_request::Part::Stop(_))
                );
                let _ = heard.send(signal.part);
                if stop {
                    break;
                }
            }
            Ok(v1::BackgroundServiceRunResponse {
                reply: Some(v1::background_service_run_response::Reply::Done(())),
            })
        }
    });
    let instance = configure(&fake, settings()).unwrap();
    instance.start().await.unwrap();
    let host = FakeHost::new();
    let handle: HostHandle = Arc::clone(&host) as _;
    let stop = CancellationToken::new();
    let running = run_background(&instance, handle, &stop);

    let began = tokio::time::timeout(WAIT, parts.recv()).await.unwrap();
    assert_eq!(began, Some(None), "the call reaches the plugin");
    assert!(
        host.statuses().is_empty(),
        "background work reports its own status"
    );
    host.begin_shutdown();
    stop.cancel();

    let stopping = tokio::time::timeout(WAIT, parts.recv()).await.unwrap();
    assert_eq!(
        stopping,
        Some(Some(v1::background_service_run_request::Part::Stop(
            v1::BackgroundStop {}
        ))),
        "stop is the host's only message"
    );
    let ran = tokio::time::timeout(WAIT, running).await.unwrap().unwrap();
    assert!(ran.is_ok(), "{ran:?}");
}

#[tokio::test]
async fn background_work_that_fails_shows_degraded_until_the_next_attempt_reports() {
    use aura_plugin_proto::v1::{
        HostServiceSetStatusRequest, ReportedStatus as Wire, host_service_client::HostServiceClient,
    };

    let fake = Fake::new("acme.bot", &[BACKGROUND]);
    let runs = Arc::new(AtomicU32::new(0));
    fake.on_background(move |ctx, _signals| {
        let run = runs.fetch_add(1, Ordering::Relaxed) + 1;
        async move {
            if run == 1 {
                return Ok(v1::BackgroundServiceRunResponse {
                    reply: Some(v1::background_service_run_response::Reply::Error(
                        v1::PluginError {
                            kind: Some(v1::plugin_error::Kind::Failed(v1::PermanentError {
                                message: "the socket closed".to_owned(),
                            })),
                        },
                    )),
                });
            }
            HostServiceClient::new(ctx.host.clone())
                .set_status(ctx.request(HostServiceSetStatusRequest {
                    status: Wire::Running as i32,
                    reason: None,
                }))
                .await
                .unwrap();
            Ok(v1::BackgroundServiceRunResponse {
                reply: Some(v1::background_service_run_response::Reply::Done(())),
            })
        }
    });
    let instance = configure(&fake, settings()).unwrap();
    instance.start().await.unwrap();
    let host = FakeHost::new();
    let handle: HostHandle = Arc::clone(&host) as _;
    let stop = CancellationToken::new();

    let first = run_background(&instance, Arc::clone(&handle), &stop)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(first.message, "the socket closed");
    assert_eq!(
        host.statuses().last(),
        Some(&(
            ReportedStatus::Degraded,
            Some("the socket closed".to_owned())
        ))
    );

    run_background(&instance, handle, &stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        host.statuses().last(),
        Some(&(ReportedStatus::Running, None))
    );
}

#[tokio::test]
async fn background_work_that_fails_after_its_stop_shows_nothing() {
    let fake = Fake::new("acme.bot", &[BACKGROUND]);
    let (heard, mut stops) = mpsc::unbounded_channel();
    fake.on_background(move |_, mut signals| {
        let heard = heard.clone();
        async move {
            while let Ok(Some(signal)) = signals.message().await {
                if let Some(v1::background_service_run_request::Part::Stop(stop)) = signal.part {
                    let _ = heard.send(stop);
                    break;
                }
            }
            Ok(v1::BackgroundServiceRunResponse {
                reply: Some(v1::background_service_run_response::Reply::Error(
                    v1::PluginError {
                        kind: Some(v1::plugin_error::Kind::Failed(v1::PermanentError {
                            message: "stopped mid-write".to_owned(),
                        })),
                    },
                )),
            })
        }
    });
    let instance = configure(&fake, settings()).unwrap();
    instance.start().await.unwrap();
    let host = FakeHost::new();
    let handle: HostHandle = Arc::clone(&host) as _;
    let stop = CancellationToken::new();
    let running = run_background(&instance, handle, &stop);
    fake.served("Run", 1).await;

    stop.cancel();

    tokio::time::timeout(WAIT, stops.recv())
        .await
        .unwrap()
        .unwrap();
    let ran = tokio::time::timeout(WAIT, running).await.unwrap().unwrap();
    assert!(ran.is_ok(), "{ran:?}");
    assert!(
        host.statuses()
            .iter()
            .all(|(status, _)| *status != ReportedStatus::Degraded),
        "{:?}",
        host.statuses()
    );
}

#[tokio::test]
async fn a_restart_gives_back_the_status_the_plugin_set() {
    use aura_plugin_proto::v1::{
        HostServiceSetStatusRequest, ReportedStatus as Wire, host_service_client::HostServiceClient,
    };

    let fake = Fake::new("acme.bot", &[TOOLS]);
    let (_instance, host, _handle) = started(&fake).await;
    HostServiceClient::new(fake.host())
        .set_status(HostServiceSetStatusRequest {
            status: Wire::Standby as i32,
            reason: Some("waiting for a token".to_owned()),
        })
        .await
        .unwrap();

    fake.crash();
    fake.served("Configure", 2).await;

    let standby = (
        ReportedStatus::Standby,
        Some("waiting for a token".to_owned()),
    );
    eventually("the plugin's status shows again", || {
        host.statuses().last() == Some(&standby)
            && host
                .statuses()
                .iter()
                .any(|(status, _)| *status == ReportedStatus::Degraded)
    })
    .await;
}

#[tokio::test]
async fn background_work_the_plugin_does_not_implement_fails_and_reads_degraded() {
    let fake = Fake::new("acme.bot", &[BACKGROUND]);
    let instance = configure(&fake, settings()).unwrap();
    instance.start().await.unwrap();
    let host = FakeHost::new();
    let handle: HostHandle = Arc::clone(&host) as _;

    let ran = run_background(&instance, handle, &CancellationToken::new())
        .await
        .unwrap();

    let error = ran.unwrap_err();
    assert!(!error.is_transient());
    assert!(error.message.contains("BackgroundService.Run"), "{error}");
    let (status, reason) = host.statuses().last().cloned().unwrap();
    assert_eq!(status, ReportedStatus::Degraded);
    assert!(reason.unwrap().contains("BackgroundService.Run"));
}

fn answerer() -> Arc<Fake> {
    let fake = Fake::new("acme.bot", &[ANSWERER]);
    fake.with_inbox(v1::InboxLimits { slots: 1 });
    fake
}

fn submit(instance: &Instance, host: &FakeHost, message: &[u8]) -> RunId {
    let inbox = instance.entry.inbox().unwrap();
    let reservation = inbox.reserve(host.session("c")).unwrap();
    let run_id = RunId::mint();
    reservation.submit(Queued {
        message: message.to_vec(),
        session: "acme.bot:k:c".to_owned(),
        checkpoint: MessageCheckpoint::default(),
        run_id,
    });
    run_id
}

fn prepared(prompt: &str) -> v1::AnswererServicePrepareResponse {
    v1::AnswererServicePrepareResponse {
        reply: Some(v1::answerer_service_prepare_response::Reply::Run(
            v1::RunDescription {
                prompt: prompt.to_owned(),
                ..Default::default()
            },
        )),
    }
}

fn kind_of(delivery: &v1::delivery::Kind) -> &'static str {
    match delivery {
        v1::delivery::Kind::Started(_) => "started",
        v1::delivery::Kind::Resumed(_) => "resumed",
        v1::delivery::Kind::Failed(_) => "failed",
        v1::delivery::Kind::Refused(_) => "refused",
    }
}

#[tokio::test]
async fn a_failed_prepare_runs_once_more_and_a_delivery_that_fails_twice_ends_as_failed() {
    let fake = answerer();
    let prepares = Arc::new(Mutex::new(Vec::new()));
    let prepares_in = Arc::clone(&prepares);
    fake.on_prepare(move |_, request| {
        let attempt = {
            let mut prepares = prepares_in.lock().unwrap();
            prepares.push(());
            prepares.len()
        };
        async move {
            if attempt == 1 {
                return Err(Status::internal("the first prepare panicked"));
            }
            let message = request.message.unwrap();
            assert_eq!(message.last_checkpoint, None);
            Ok(prepared(&String::from_utf8(message.body).unwrap()))
        }
    });
    let deliveries = Arc::new(Mutex::new(Vec::new()));
    let deliveries_in = Arc::clone(&deliveries);
    fake.on_deliver(move |ctx, request| {
        let kind = request.delivery.unwrap().kind.unwrap();
        let failed = matches!(kind, v1::delivery::Kind::Failed(_));
        let bounded = ctx.metadata.get("grpc-timeout").is_some();
        deliveries_in.lock().unwrap().push((
            kind_of(&kind),
            request.after_run_end.is_some(),
            bounded,
        ));
        async move {
            if failed {
                Ok(v1::AnswererServiceDeliverResponse {})
            } else {
                Err(Status::internal("the delivery panicked"))
            }
        }
    });
    let (instance, host, _handle) = started(&fake).await;
    let (run, handle) = crate::follower::tests::scripted();
    let run_id = handle.run_id();
    host.expect_run(handle);

    let message_run = submit(&instance, &host, b"hi");
    fake.served("Deliver", 2).await;
    eventually("the host cancels the run", || !host.cancelled().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        deliveries.lock().unwrap().len(),
        2,
        "the failed delivery waits for the run to end"
    );
    drop(run.events);
    run.outcome
        .send(aura_plugin::RunOutcome::Cancelled {
            cause: aura_plugin::CancelCause::External,
        })
        .unwrap();
    fake.served("Deliver", 3).await;

    assert_eq!(prepares.lock().unwrap().len(), 2);
    let started = host.started();
    assert_eq!(started[0].prompt, "hi");
    assert_eq!(started[0].run_id, Some(message_run));
    assert_eq!(
        *deliveries.lock().unwrap(),
        [
            ("started", true, false),
            ("resumed", true, false),
            ("failed", false, true)
        ]
    );
    assert_eq!(host.cancelled()[0].0, run_id);
}

/// A delivery resumed long after its run ended keeps the first attempt's
/// cutoff, an hour past the run's end.
#[tokio::test(start_paused = true)]
async fn a_resumed_delivery_ends_an_hour_after_its_run_ended() {
    let followers = Arc::new(crate::follower::Followers::default());
    let (run, handle) = crate::follower::tests::scripted();
    let held = followers.follow(handle);
    let follower = Arc::clone(held.follower());
    drop(run.events);
    run.outcome
        .send(aura_plugin::RunOutcome::Completed {
            content: "done".to_owned(),
        })
        .unwrap();
    follower.ended().await;
    tokio::time::advance(Duration::from_secs(50 * 60)).await;

    let began = tokio::time::Instant::now();
    crate::plugin::past_run_end(Some(&follower), None).await;

    assert_eq!(began.elapsed(), Duration::from_secs(10 * 60));
}

/// The call breaks before the supervisor hears of the exit, so the host must
/// wait for the next process rather than resume on the one that exited.
#[tokio::test]
async fn a_delivery_whose_process_exits_resumes_on_the_next_process() {
    let fake = answerer();
    fake.on_prepare(|_, request| async move {
        let message = request.message.unwrap();
        Ok(prepared(&String::from_utf8(message.body).unwrap()))
    });
    let deliveries = Arc::new(Mutex::new(Vec::new()));
    let deliveries_in = Arc::clone(&deliveries);
    let crashing = Arc::downgrade(&fake);
    fake.on_deliver(move |_, request| {
        let kind = request.delivery.unwrap().kind.unwrap();
        let first = {
            let mut deliveries = deliveries_in.lock().unwrap();
            deliveries.push(kind);
            deliveries.len() == 1
        };
        let crashing = crashing.clone();
        async move {
            if first && let Some(fake) = crashing.upgrade() {
                fake.crash();
                std::future::pending::<()>().await;
            }
            Ok(v1::AnswererServiceDeliverResponse {})
        }
    });
    let (instance, host, _handle) = started(&fake).await;
    let (_run, handle) = crate::follower::tests::scripted();
    host.expect_run(handle);

    submit(&instance, &host, b"hi");
    fake.served("Deliver", 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let kinds: Vec<&str> = deliveries.lock().unwrap().iter().map(kind_of).collect();
    assert_eq!(kinds, ["started", "resumed"]);
    assert!(host.cancelled().is_empty(), "{:?}", host.cancelled());
    assert_eq!(fake.launches().len(), 2);
}

#[tokio::test]
async fn a_message_prepare_fails_twice_or_answers_with_no_case_for_is_refused() {
    for answer in [
        Err(Status::internal("broken")),
        Ok(v1::AnswererServicePrepareResponse { reply: None }),
    ] {
        let fake = answerer();
        let prepares = Arc::new(Mutex::new(0));
        let prepares_in = Arc::clone(&prepares);
        fake.on_prepare(move |_, _| {
            *prepares_in.lock().unwrap() += 1;
            let answer = answer.clone();
            async move { answer }
        });
        let (refusals, mut refused) = mpsc::unbounded_channel();
        fake.on_deliver(move |ctx, request| {
            let bounded = ctx.metadata.get("grpc-timeout").is_some();
            let _ = refusals.send((request.delivery.unwrap().kind.unwrap(), bounded));
            async { Ok(v1::AnswererServiceDeliverResponse {}) }
        });
        let (instance, host, _handle) = started(&fake).await;

        submit(&instance, &host, b"hi");

        let (delivery, bounded) = tokio::time::timeout(WAIT, refused.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(delivery, v1::delivery::Kind::Refused(_)));
        assert!(bounded, "a refused Deliver carries a deadline");
        assert_eq!(*prepares.lock().unwrap(), 2);
        assert!(host.started().is_empty());
    }
}

#[tokio::test]
async fn a_prepare_the_plugin_does_not_implement_is_not_tried_again() {
    let fake = answerer();
    let (refusals, mut refused) = mpsc::unbounded_channel();
    fake.on_deliver(move |_, request| {
        let _ = refusals.send(request.delivery.unwrap().kind.unwrap());
        async { Ok(v1::AnswererServiceDeliverResponse {}) }
    });
    let (instance, host, _handle) = started(&fake).await;

    submit(&instance, &host, b"hi");

    let delivery = tokio::time::timeout(WAIT, refused.recv()).await.unwrap();
    assert!(matches!(delivery, Some(v1::delivery::Kind::Refused(_))));
    let prepares = fake
        .calls()
        .iter()
        .filter(|call| **call == "Prepare")
        .count();
    assert_eq!(prepares, 1);
}

#[tokio::test]
async fn a_skipped_message_reaches_no_delivery() {
    let fake = answerer();
    fake.on_prepare(|_, _| async {
        Ok(v1::AnswererServicePrepareResponse {
            reply: Some(v1::answerer_service_prepare_response::Reply::Skip(
                v1::Skip {},
            )),
        })
    });
    let (instance, host, _handle) = started(&fake).await;

    submit(&instance, &host, b"hi");
    fake.served("Prepare", 1).await;
    host.drain().await;

    assert!(!fake.calls().contains(&"Deliver"));
}

#[tokio::test]
async fn start_errors_keep_their_case_and_a_state_past_the_limit_fails_the_start() {
    let transient = Fake::new("acme.bot", &[TOOLS]);
    transient.on_start(|_, _| async {
        Ok(v1::PluginServiceStartResponse {
            reply: Some(v1::plugin_service_start_response::Reply::Error(
                v1::PluginError {
                    kind: Some(v1::plugin_error::Kind::Transient(v1::TransientError {
                        message: "the app is down".to_owned(),
                        retry_after: None,
                    })),
                },
            )),
        })
    });
    let instance = configure(&transient, settings()).unwrap();
    let error = instance.start().await.unwrap_err();
    assert!(error.is_transient(), "{error}");

    let large = Fake::new("acme.bot", &[TOOLS]);
    large.on_start(|_, _| async {
        Ok(v1::PluginServiceStartResponse {
            reply: Some(v1::plugin_service_start_response::Reply::Started(
                v1::Started {
                    instance_key: None,
                    state: vec![0; crate::limits::MAX_STARTED_STATE_LEN + 1],
                },
            )),
        })
    });
    let instance = configure(&large, settings()).unwrap();
    let error = instance.start().await.unwrap_err();
    assert!(!error.is_transient());
    assert!(error.message.contains("bytes of state"), "{error}");

    let silent = Fake::new("acme.bot", &[TOOLS]);
    silent.on_start(|_, _| async { Ok(v1::PluginServiceStartResponse { reply: None }) });
    let instance = configure(&silent, settings()).unwrap();
    assert!(!instance.start().await.unwrap_err().is_transient());
}

#[tokio::test]
async fn a_message_shutdown_lets_go_of_reaches_dropped() {
    let fake = answerer();
    fake.on_prepare(|_, _| async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(v1::AnswererServicePrepareResponse {
            reply: Some(v1::answerer_service_prepare_response::Reply::Skip(
                v1::Skip {},
            )),
        })
    });
    let (reasons, mut dropped) = mpsc::unbounded_channel();
    fake.on_dropped(move |_, request| {
        let _ = reasons.send(request.reason.unwrap().kind.unwrap());
        async { Ok(v1::AnswererServiceDroppedResponse {}) }
    });
    let (instance, host, _handle) = started(&fake).await;

    submit(&instance, &host, b"first");
    submit(&instance, &host, b"second");
    fake.served("Prepare", 1).await;
    host.begin_shutdown();

    let dropped = tokio::time::timeout(WAIT, dropped.recv()).await.unwrap();
    assert_eq!(
        dropped,
        Some(v1::drop_reason::Kind::ShuttingDown(v1::DropShuttingDown {}))
    );
}

#[cfg(feature = "test-support")]
mod overrides {
    use aura_plugin_proto::testing::v1::{self as testing, Overrides, Redirect, RequestTrap};

    use super::*;

    fn redirecting(to: &str) -> Overrides {
        Overrides {
            redirects: vec![Redirect {
                from_origin: "https://login.example.com".to_owned(),
                to_origin: to.to_owned(),
            }],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn overrides_reach_apply_after_name_and_before_configure() {
        let overrides = redirecting("http://127.0.0.1:1");
        let fake = Fake::new("acme.bot", &[TOOLS]);

        GrpcPlugin::with_launcher(fake.launcher())
            .with_test_overrides(overrides.clone())
            .instance(entry(settings()))
            .unwrap();

        assert_eq!(fake.calls()[..3], ["Name", "Apply", "Configure"]);
        assert_eq!(fake.applies()[0].overrides, Some(overrides));
    }

    #[tokio::test]
    async fn a_plugin_that_cannot_take_the_tests_overrides_fails_its_start() {
        let failed = |plugin: GrpcPlugin| async move {
            let instance = plugin.instance(entry(settings())).unwrap();
            instance.start().await.unwrap_err()
        };
        let unserved = Fake::new("acme.bot", &[TOOLS]);
        unserved.on_apply(|_, _| async { Err(Status::unimplemented("Apply")) });
        let error = failed(
            GrpcPlugin::with_launcher(unserved.launcher())
                .with_test_overrides(redirecting("http://127.0.0.1:1")),
        )
        .await;
        assert!(error.message.contains("test-support"), "{error}");
        assert!(!unserved.calls().contains(&"Configure"));

        let refusing = Fake::new("acme.bot", &[TOOLS]);
        refusing.on_apply(|_, _| async {
            Ok(testing::OverridesServiceApplyResponse {
                reply: Some(testing::overrides_service_apply_response::Reply::Refused(
                    testing::Refused {
                        message: "a bad root".to_owned(),
                    },
                )),
            })
        });
        let error = failed(
            GrpcPlugin::with_launcher(refusing.launcher())
                .with_test_overrides(redirecting("http://127.0.0.1:1")),
        )
        .await;
        assert!(error.message.contains("a bad root"), "{error}");

        let silent = Fake::new("acme.bot", &[TOOLS]);
        silent
            .on_apply(|_, _| async { Ok(testing::OverridesServiceApplyResponse { reply: None }) });
        failed(
            GrpcPlugin::with_launcher(silent.launcher())
                .with_test_overrides(redirecting("http://127.0.0.1:1")),
        )
        .await;

        let none = Fake::new("acme.bot", &[TOOLS]);
        assert!(
            GrpcPlugin::with_launcher(none.launcher())
                .instance(entry(settings()))
                .is_ok(),
            "a test without overrides needs no OverridesService"
        );
        assert!(!none.calls().contains(&"Apply"));
    }

    #[tokio::test]
    async fn an_entry_without_overrides_hears_no_apply() {
        let fake = Fake::new("acme.bot", &[TOOLS]);
        let (_instance, _host, _handle) = started(&fake).await;

        assert!(!fake.calls().contains(&"Apply"));
    }

    #[tokio::test]
    async fn an_entry_with_overrides_hears_apply_with_them_on_every_start() {
        let overrides = Overrides {
            traps: vec![RequestTrap {
                origin: "https://sink.example.com".to_owned(),
                nth: 1,
                path_prefix: None,
                method: None,
            }],
            ..redirecting("http://127.0.0.1:1")
        };
        let fake = Fake::new("acme.bot", &[TOOLS]);
        let instance = GrpcPlugin::with_launcher(fake.launcher())
            .with_test_overrides(overrides.clone())
            .instance(entry(settings()))
            .unwrap();
        instance.start().await.unwrap();

        fake.crash();
        fake.served("Apply", 2).await;
        let applied: Vec<_> = fake
            .applies()
            .into_iter()
            .map(|apply| apply.overrides)
            .collect();
        assert_eq!(applied, [Some(overrides.clone()), Some(overrides)]);
    }
}
