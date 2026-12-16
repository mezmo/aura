//! Tools a program defines once and offers a run either way AURA takes
//! them: as client tools the program answers itself, or on an MCP server
//! the program hosts, behind the `hosted-tools` feature.
//!
//! ```no_run
//! # async fn example(aura: aura_sdk::Aura) -> Result<(), Box<dyn std::error::Error>> {
//! use aura_sdk::{Conversation, Reply, StartRun, Tool, ToolFailure, Toolbox, ToolsVia};
//! use serde_json::json;
//!
//! let mut toolbox = Toolbox::<()>::new();
//! toolbox.insert(Tool::new(
//!     "lookup_ticket".parse()?,
//!     "Looks a ticket up by its id.",
//!     json!({
//!         "type": "object",
//!         "properties": { "id": { "type": "string" } },
//!         "required": ["id"]
//!     })
//!     .as_object()
//!     .cloned()
//!     .unwrap_or_default(),
//!     |_run_values, arguments| {
//!         Box::pin(async move {
//!             let Some(id) = arguments["id"].as_str() else {
//!                 return Err(ToolFailure::new("`id` is not text"));
//!             };
//!             Ok(json!({ "id": id, "status": "open" }))
//!         })
//!     },
//! ))?;
//!
//! let conversation = Conversation::new("is ticket 42 open?".parse()?);
//! let start = ToolsVia::ClientTools(&toolbox).offer_to(StartRun::new(conversation), &())?;
//! let run = aura.start_run(start).await?.into_run();
//! if let Reply::ClientToolCalls { calls, .. } = run.reply().await? {
//!     let results = toolbox.answer(&(), calls).await;
//!     println!("{} results to send back", results.len());
//! }
//! # Ok(())
//! # }
//! ```

#[cfg(feature = "hosted-tools")]
mod host;

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use serde_json::{Map, Value};

use crate::client_tools::{ClientTool, ClientToolCall, ClientToolResult, ClientTools};
use crate::error::{
    ClientToolsError, HeaderValueError, ToolContextError, ToolOfferError, ToolboxError,
};
use crate::ids::ToolName;
#[cfg(feature = "hosted-tools")]
use crate::mcp::McpServerName;
use crate::mcp::SecretHeaders;
use crate::start::StartRun;
#[cfg(feature = "hosted-tools")]
pub use host::{HostToken, HostedTools, ToolHost};

/// What AURA puts before an MCP tool's error where the model reads it.
const TOOL_ERROR_PREFIX: &str = "Tool returned an error: ";

/// A tool call's output, still to come: JSON, or the words of its failure.
pub type ToolCallFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, ToolFailure>> + Send + 'a>>;

/// The function a tool calls: the run's values and the call's arguments
/// in, the call's output to come.
type ToolFunction<C> = dyn for<'a> Fn(&'a C, Value) -> ToolCallFuture<'a> + Send + Sync;

/// Why a tool gave no output, in the plain words the model reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolFailure(String);

impl ToolFailure {
    pub fn new(words: impl Into<String>) -> Self {
        Self(words.into())
    }

    pub fn words(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ToolFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a tool call needs from its run, as a program's own type: the values
/// of the run whose call it answers, such as whom the run acts for.
pub trait ToolContext: Sized {
    /// The run's values as headers.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    fn to_headers(&self) -> Result<SecretHeaders, HeaderValueError>;

    /// The run's values read back from the headers of one of its calls.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    fn from_headers(headers: &http::HeaderMap) -> Result<Self, ToolContextError>;
}

impl ToolContext for () {
    /// No values, so no headers.
    fn to_headers(&self) -> Result<SecretHeaders, HeaderValueError> {
        Ok(SecretHeaders::new())
    }

    /// No values to read, so any headers give them.
    fn from_headers(_headers: &http::HeaderMap) -> Result<Self, ToolContextError> {
        Ok(())
    }
}

/// A tool a program defines once: its name, what it does, the JSON Schema
/// of its arguments, and its call, which takes the values of the run that
/// calls it (`C`) and the call's arguments.
pub struct Tool<C> {
    definition: ClientTool,
    call: Box<ToolFunction<C>>,
}

impl<C> Tool<C> {
    /// A tool whose call is the given function. The function returns its
    /// output boxed and pinned, as `Box::pin(async move { ... })`, so a
    /// toolbox can hold tools of different kinds.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    pub fn new<F>(
        name: ToolName,
        description: impl Into<String>,
        parameters: Map<String, Value>,
        call: F,
    ) -> Self
    where
        F: for<'a> Fn(&'a C, Value) -> ToolCallFuture<'a> + Send + Sync + 'static,
    {
        Self {
            definition: ClientTool::new(name, description, parameters),
            call: Box::new(call),
        }
    }

    pub fn name(&self) -> &ToolName {
        self.definition.name()
    }

    pub fn description(&self) -> &str {
        self.definition.description()
    }

    /// The JSON Schema of the tool's arguments.
    pub fn parameters(&self) -> &Map<String, Value> {
        self.definition.parameters()
    }
}

impl<C> fmt::Debug for Tool<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tool")
            .field("name", self.name())
            .finish_non_exhaustive()
    }
}

/// The tools a program offers its runs: no name twice, in the order they
/// were added.
pub struct Toolbox<C> {
    definitions: ClientTools,
    calls: Vec<Box<ToolFunction<C>>>,
}

impl<C> Default for Toolbox<C> {
    fn default() -> Self {
        Self {
            definitions: ClientTools::new(),
            calls: Vec::new(),
        }
    }
}

impl<C> Toolbox<C> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a tool, or refuses it and leaves the toolbox as it was.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    pub fn insert(&mut self, tool: Tool<C>) -> Result<(), ToolboxError> {
        match self.definitions.insert(tool.definition) {
            Ok(()) => {
                self.calls.push(tool.call);
                Ok(())
            }
            Err(ClientToolsError::DuplicateName(name)) => Err(ToolboxError::DuplicateName(name)),
        }
    }

    /// The tools as a start offers them to run as client tools.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    pub fn client_tools(&self) -> ClientTools {
        self.definitions.clone()
    }

    /// Answers one run's client tool calls, in the order the run made them.
    /// A call that gives no output is answered with the words of its
    /// failure, after the words AURA puts before an MCP tool's error, so the
    /// model reads a failed call alike whichever way the tool was offered.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    pub async fn answer(
        &self,
        run_values: &C,
        calls: Vec<ClientToolCall>,
    ) -> Vec<ClientToolResult> {
        let mut results = Vec::with_capacity(calls.len());
        for call in calls {
            let outcome = match self.call_of(call.tool().as_ref()) {
                None => Err(FailedCall::NoSuchTool),
                Some(tool_function) => match serde_json::from_str(call.arguments()) {
                    Ok(arguments) => tool_function(run_values, arguments)
                        .await
                        .map_err(FailedCall::Failed),
                    Err(error) => Err(FailedCall::ArgumentsNotJson(error)),
                },
            };
            let result = match outcome {
                Ok(output) => output.to_string(),
                Err(failed) => format!("{TOOL_ERROR_PREFIX}{}", failed.words(call.tool().as_ref())),
            };
            results.push(call.with_result(result));
        }
        results
    }

    /// The call of the tool with the given name, if the toolbox holds one.
    fn call_of(&self, tool: &str) -> Option<&ToolFunction<C>> {
        self.definitions
            .iter()
            .position(|definition| definition.name().as_ref() == tool)
            .map(|place| self.calls[place].as_ref())
    }
}

impl<C> fmt::Debug for Toolbox<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.definitions.iter().map(ClientTool::name))
            .finish()
    }
}

/// Why a call of a tool gave no output.
enum FailedCall {
    NoSuchTool,
    ArgumentsNotJson(serde_json::Error),
    #[cfg(feature = "hosted-tools")]
    NoRunValues(ToolContextError),
    #[cfg(feature = "hosted-tools")]
    HostStopped,
    Failed(ToolFailure),
}

impl FailedCall {
    /// The words the model reads for a failed call of the named tool. None
    /// repeats the call's arguments or a header's value.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    fn words(&self, tool: &str) -> String {
        match self {
            Self::NoSuchTool => format!("no tool named `{tool}`"),
            Self::ArgumentsNotJson(error) => {
                format!("the arguments of `{tool}` are wrong: {error}")
            }
            #[cfg(feature = "hosted-tools")]
            Self::NoRunValues(error) => format!("`{tool}` was not called: {error}"),
            #[cfg(feature = "hosted-tools")]
            Self::HostStopped => {
                format!("`{tool}` was stopped: the tools' host stopped before the call finished")
            }
            Self::Failed(failure) => format!("`{tool}` failed: {failure}"),
        }
    }
}

/// How a start offers a toolbox's tools to its run.
pub enum ToolsVia<'a, C> {
    /// As client tools, which the program answers with [`Toolbox::answer`].
    ClientTools(&'a Toolbox<C>),
    /// On the hosted server, under the given name on the run: every tool
    /// of the host ([`ToolHost::every_tool`]) or some of them
    /// ([`ToolHost::only_tools`]).
    #[cfg(feature = "hosted-tools")]
    HostedServer {
        tools: HostedTools<'a, C>,
        name: McpServerName,
    },
}

impl<C: ToolContext> ToolsVia<'_, C> {
    /// The start with the tools offered to its run: the toolbox's client
    /// tools in place of any it offered, or the run's entry for the hosted
    /// server beside its other MCP servers.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    pub fn offer_to(
        &self,
        start: StartRun,
        #[cfg_attr(
            not(feature = "hosted-tools"),
            expect(
                unused_variables,
                reason = "only a hosted server carries the run's values"
            )
        )]
        run_values: &C,
    ) -> Result<StartRun, ToolOfferError> {
        match self {
            Self::ClientTools(toolbox) => Ok(start.client_tools(toolbox.client_tools())),
            #[cfg(feature = "hosted-tools")]
            Self::HostedServer { tools, name } => {
                Ok(start.mcp_server(tools.mcp_server(name.clone(), run_values)?)?)
            }
        }
    }

    /// The toolbox whose tools are offered.
    pub fn toolbox(&self) -> &Toolbox<C> {
        match self {
            Self::ClientTools(toolbox) => toolbox,
            #[cfg(feature = "hosted-tools")]
            Self::HostedServer { tools, .. } => tools.host().toolbox(),
        }
    }
}

impl<C> fmt::Debug for ToolsVia<'_, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClientTools(toolbox) => f.debug_tuple("ClientTools").field(toolbox).finish(),
            #[cfg(feature = "hosted-tools")]
            Self::HostedServer { tools, name } => f
                .debug_struct("HostedServer")
                .field("tools", tools)
                .field("name", name)
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::start::{Conversation, Prompt};

    pub(super) fn echo_toolbox() -> Toolbox<()> {
        let mut toolbox = Toolbox::new();
        toolbox
            .insert(Tool::new(
                ToolName::try_from("echo").expect("a tool name"),
                "Gives its arguments back.",
                Map::new(),
                |_run_values, arguments| Box::pin(async move { Ok(arguments) }),
            ))
            .expect("the echo tool");
        toolbox
    }

    pub(super) fn start() -> StartRun {
        StartRun::new(Conversation::new(Prompt::try_from("hi").expect("a prompt")))
    }

    #[test]
    fn offered_as_client_tools_the_start_carries_the_toolbox_tools() {
        let toolbox = echo_toolbox();
        let start = ToolsVia::ClientTools(&toolbox)
            .offer_to(start(), &())
            .expect("client tools are offered");
        let (request, _, _) = start.into_request(None);
        let offered: Vec<&str> = request
            .client_tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert_eq!(offered, ["echo"]);
        assert!(request.mcp_servers.is_empty());
    }
}
