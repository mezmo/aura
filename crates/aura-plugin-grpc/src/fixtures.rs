//! Requests built from the contract's descriptors, as a peer writes them,
//! replayed into the host. They pin defaults no descriptor comparison can see.

use std::sync::{Arc, LazyLock, Mutex};

use aura_plugin::{HostHandle, PluginInstance, RunId, RunInfo, RunOrigin, ToolCall};
use aura_plugin_proto::v1::{self, records_service_server::RecordsService, tools_service_server};
use prost::Message;
use prost_reflect::{DescriptorPool, DynamicMessage, MessageDescriptor, Value};

use crate::host::tests::{services, within};
use crate::testing::{Fake, FakeHost};

/// Compiles the files these fixtures write with protox, as `build.rs` does.
fn contract() -> DescriptorPool {
    static POOL: LazyLock<DescriptorPool> = LazyLock::new(|| {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../aura-plugin-proto/proto");
        let mut compiler = protox::Compiler::new([root]).expect("the contract's root opens");
        compiler.include_imports(true);
        compiler
            .open_files([
                "aura/plugin/v1/http.proto",
                "aura/plugin/v1/log.proto",
                "aura/plugin/v1/records.proto",
                "aura/plugin/v1/tools.proto",
            ])
            .expect("the contract compiles");
        let mut pool = DescriptorPool::global();
        pool.decode_file_descriptor_set(compiler.encode_file_descriptor_set().as_slice())
            .expect("the contract's descriptors decode beside the well-known types");
        pool
    });
    POOL.clone()
}

fn message(pool: &DescriptorPool, name: &str) -> MessageDescriptor {
    pool.get_message_by_name(name)
        .unwrap_or_else(|| panic!("the contract names {name}"))
}

fn written<T: Message + Default>(name: &str, fields: &[(&str, Value)]) -> T {
    let pool = contract();
    let mut dynamic = DynamicMessage::new(message(&pool, name));
    for (field, value) in fields {
        dynamic.set_field_by_name(field, value.clone());
    }
    T::decode(dynamic.encode_to_vec().as_slice()).expect("the host reads the contract")
}

fn ttl(pool: &DescriptorPool) -> Value {
    let mut duration = DynamicMessage::new(message(pool, "google.protobuf.Duration"));
    duration.set_field_by_name("seconds", Value::I64(60));
    Value::Message(duration)
}

#[tokio::test]
async fn an_unset_expect_reads_as_any() {
    let entry = crate::entry::tests::entry();
    let host = FakeHost::new();
    let handle: HostHandle = Arc::clone(&host) as _;
    entry.attach(&handle, true, None::<fn() -> _>);
    let services = services(&entry);
    let pool = contract();
    let put = || -> v1::RecordsServicePutRequest {
        written(
            "aura.plugin.v1.RecordsServicePutRequest",
            &[
                ("key", Value::String("r".to_owned())),
                ("value", Value::Bytes(b"v".to_vec().into())),
                ("ttl", ttl(&pool)),
            ],
        )
    };

    for _ in 0..2 {
        let written = RecordsService::put(&services, within(put(), None))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            written.reply,
            Some(v1::records_service_put_response::Reply::Written(()))
        );
    }
}

#[test]
fn an_unset_log_span_logs_inside_the_calls_own_span() {
    use aura_plugin_proto::v1::{LogServiceEmitRequest, log_service_emit_request};

    use crate::calls::{CallSpec, Export};

    tracing::subscriber::with_default(tracing_subscriber::registry(), || {
        let entry = crate::entry::tests::entry();
        let call_span = tracing::info_span!("the_call");
        let call = call_span.in_scope(|| entry.begin(CallSpec::new(Export::Handle)));
        let pool = contract();
        let mut line = DynamicMessage::new(message(&pool, "aura.plugin.v1.LogLine"));
        line.set_field_by_name("level", Value::EnumNumber(9));
        line.set_field_by_name("message", Value::String("placed".to_owned()));
        let record: LogServiceEmitRequest = written(
            "aura.plugin.v1.LogServiceEmitRequest",
            &[
                ("call_id", Value::String(call.id.clone())),
                ("line", Value::Message(line)),
            ],
        );
        let Some(log_service_emit_request::Kind::Line(line)) = record.kind else {
            panic!("a line");
        };

        assert_eq!(line.span, None);
        let placed = entry.parent(entry.spans.stream(), line.span, Some(call.call()));
        assert!(placed.is_some());
        assert_eq!(placed.and_then(|span| span.id()), call_span.id());
    });
}

#[tokio::test]
async fn an_unset_tool_state_keeps_the_scopes_state() {
    let fake = Fake::new("acme.bot", &[tools_service_server::SERVICE_NAME]);
    fake.on_begin_run(|_, _| async {
        Ok(v1::ToolsServiceBeginRunResponse {
            reply: Some(v1::tools_service_begin_run_response::Reply::Begun(
                v1::Begun {
                    state: b"kept".to_vec(),
                    guidance: None,
                },
            )),
        })
    });
    let states = Arc::new(Mutex::new(Vec::new()));
    let states_in = Arc::clone(&states);
    fake.on_call_tool(move |_, request| {
        states_in.lock().unwrap().push(request.state);
        async {
            Ok(written(
                "aura.plugin.v1.ToolsServiceCallToolResponse",
                &[("json", Value::String("{}".to_owned()))],
            ))
        }
    });
    let instance = crate::plugin::GrpcPlugin::with_launcher(fake.launcher())
        .instance(crate::entry::tests::plugin_entry_on("/bin/sh"))
        .unwrap();
    instance.start().await.unwrap();
    let host = FakeHost::new();
    let handle: HostHandle = Arc::clone(&host) as _;
    let scope = instance
        .begin_run(
            handle,
            RunInfo {
                run_id: RunId::mint(),
                origin: RunOrigin::Chat,
            },
        )
        .await
        .unwrap();
    let call = || ToolCall {
        name: "count".to_owned(),
        args: serde_json::json!({}),
    };

    scope.call_tool(call()).await.unwrap();
    scope.call_tool(call()).await.unwrap();

    assert_eq!(
        *states.lock().unwrap(),
        [b"kept".to_vec(), b"kept".to_vec()]
    );
}
