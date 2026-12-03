use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use aura_plugin::{PluginError, RunId, RunScope, ToolCall, ToolFailure};
use aura_plugin_proto::v1::{
    self, ToolsServiceBeginRunRequest, ToolsServiceCallToolRequest,
    tools_service_begin_run_response, tools_service_call_tool_response,
};
use tokio::sync::{Mutex, oneshot};
use tokio::time::Instant;

use crate::calls::{CallError, CallSpec, Export};
use crate::client;
use crate::convert;
use crate::entry::EntryShared;
use crate::limits::{MAX_SCOPE_STATE_LEN, MAX_TOOL_OUTPUT_LEN};

const BEGIN_WAIT: Duration = Duration::from_secs(4);

/// With `BEGIN_WAIT`, stays below the host's 10 s bound on `begin_run`.
const BEGIN_BUDGET: Duration = Duration::from_secs(4);

/// How long a tool call waits for its run's earlier calls and a process.
const CALL_WAIT: Duration = Duration::from_secs(30);

/// With `CALL_WAIT`, stays below the host's 120 s bound on a tool call.
const CALL_BUDGET: Duration = Duration::from_secs(80);

const WAITED: &str = "the grpc plugin's tool call waited too long for its run's earlier calls";

/// Runs `ToolsService.BeginRun` on a task of its own, so the call runs to its
/// end when the caller has stopped waiting. `run_id` and `session` name the
/// run in the scope's call logs, `session` when the host knows it.
pub(crate) async fn begin(
    entry: &Arc<EntryShared>,
    run: v1::RunInfo,
    run_id: RunId,
    session: Option<String>,
) -> Result<Arc<dyn RunScope>, PluginError> {
    let scope = Scope {
        entry: Arc::clone(entry),
        session,
        run_id,
    };
    let (sent, begun) = oneshot::channel();
    // Each call is named here, under the caller's span, since the task has
    // none.
    let spec = scope.spec(Export::BeginRun).within(BEGIN_BUDGET);
    let begin = scope.clone();
    tokio::spawn(async move {
        let _ = sent.send(begin.begin_on(run, spec).await);
    });
    let begun = begun
        .await
        .map_err(|_| PluginError::new("the grpc plugin's ToolsService.BeginRun task ended"))??;
    Ok(Arc::new(GrpcScope {
        scope,
        state: Arc::new(Mutex::new(begun.state)),
        guidance: begun.guidance,
    }))
}

#[derive(Clone)]
struct Scope {
    entry: Arc<EntryShared>,
    session: Option<String>,
    run_id: RunId,
}

impl Scope {
    fn spec(&self, export: Export) -> CallSpec {
        CallSpec::new(export)
            .session(self.session.clone())
            .run(Some(self.run_id))
    }

    async fn begin_on(&self, run: v1::RunInfo, spec: CallSpec) -> Result<v1::Begun, PluginError> {
        let channel = self
            .entry
            .channel(Some(Instant::now() + BEGIN_WAIT))
            .await
            .map_err(|error| PluginError::new(error.to_string()))?;
        let response = client::on(
            channel,
            &self.entry,
            spec,
            ToolsServiceBeginRunRequest { run: Some(run) },
            |channel, request| async move { client::tools(channel).begin_run(request).await },
        )
        .await
        .map_err(|error| PluginError::new(error.to_string()))?;
        let begun = match response.reply {
            Some(tools_service_begin_run_response::Reply::Begun(begun)) => begun,
            Some(tools_service_begin_run_response::Reply::Error(error)) => {
                return Err(convert::plugin_error(Some(error)));
            }
            None => return Err(convert::plugin_error(None)),
        };
        if begun.state.len() > MAX_SCOPE_STATE_LEN {
            return Err(PluginError::new(format!(
                "the grpc plugin's ToolsService.BeginRun returned {} bytes of scope state, over \
                 the limit of {} KiB",
                begun.state.len(),
                MAX_SCOPE_STATE_LEN / 1024
            )));
        }
        Ok(begun)
    }

    /// Keeps the state the plugin returns. Any failure keeps the old state.
    async fn call_on(
        &self,
        state: &mut Vec<u8>,
        call: v1::ToolCall,
        spec: CallSpec,
        wait: Instant,
    ) -> Result<Result<serde_json::Value, String>, String> {
        use tools_service_call_tool_response::Output;

        let request = ToolsServiceCallToolRequest {
            state: state.clone(),
            call: Some(call),
        };
        let channel = self
            .entry
            .channel(Some(wait))
            .await
            .map_err(|error| error.to_string())?;
        let called = client::on(
            channel,
            &self.entry,
            spec.within(CALL_BUDGET),
            request,
            |channel, request| async move { client::tools(channel).call_tool(request).await },
        )
        .await
        .map_err(|error| error.to_string())?;
        if let Some(next) = &called.state
            && next.len() > MAX_SCOPE_STATE_LEN
        {
            return Err(format!(
                "the grpc plugin's tool call returned {} bytes of scope state, over the limit \
                 of {} KiB",
                next.len(),
                MAX_SCOPE_STATE_LEN / 1024
            ));
        }
        let output_len = match &called.output {
            Some(Output::Json(json)) => json.len(),
            Some(Output::Error(error)) => error.message.len(),
            None => 0,
        };
        if output_len > MAX_TOOL_OUTPUT_LEN {
            return Err(format!(
                "the grpc plugin's tool returned {output_len} bytes of output, over the limit of \
                 {} MiB",
                MAX_TOOL_OUTPUT_LEN / (1024 * 1024)
            ));
        }
        let output = match called.output {
            Some(Output::Json(json)) => match serde_json::from_str(&json) {
                Ok(output) => Ok(output),
                Err(error) => {
                    return Ok(Err(format!(
                        "the grpc plugin's tool returned output that is not JSON: {error}"
                    )));
                }
            },
            Some(Output::Error(error)) => Err(error.message),
            None => {
                let error = CallError::shape(Export::CallTool, "no output");
                return Err(error.to_string());
            }
        };
        if let Some(next) = called.state {
            *state = next;
        }
        Ok(output)
    }
}

struct GrpcScope {
    scope: Scope,
    state: Arc<Mutex<Vec<u8>>>,
    guidance: Option<String>,
}

#[async_trait]
impl RunScope for GrpcScope {
    /// Holds the scope's state from the wait on, so one run's calls run in
    /// turn. The call runs on a task of its own, so a caller that stops waiting
    /// loses only the output.
    async fn call_tool(&self, call: ToolCall) -> Result<serde_json::Value, ToolFailure> {
        let call = v1::ToolCall {
            name: call.name,
            arguments: call.args.to_string(),
        };
        let wait = Instant::now() + CALL_WAIT;
        let called = match tokio::time::timeout_at(wait, Arc::clone(&self.state).lock_owned()).await
        {
            Err(_) => Err(WAITED.to_owned()),
            Ok(mut state) => {
                let scope = self.scope.clone();
                let spec = scope.spec(Export::CallTool);
                let (sent, called) = oneshot::channel();
                tokio::spawn(async move {
                    let _ = sent.send(scope.call_on(&mut state, call, spec, wait).await);
                });
                called
                    .await
                    .unwrap_or_else(|_| Err("the grpc plugin's tool call task ended".to_owned()))
            }
        };
        match called {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(message)) => Err(ToolFailure::new(message)),
            Err(error) => {
                tracing::warn!(
                    entry = %self.scope.entry.entry_id,
                    %error,
                    "a grpc plugin's tool call failed"
                );
                Err(ToolFailure::new(error))
            }
        }
    }

    fn guidance(&self) -> Option<String> {
        self.guidance.clone()
    }
}
