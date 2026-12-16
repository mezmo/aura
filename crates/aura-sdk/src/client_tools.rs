//! Tools a program offers a run and runs itself, the calls a run makes of
//! them, and the results the program hands back.

use aura_runtime_proto::aura::runtime::v1 as pb;
use buffa::MessageField;

use crate::error::ClientToolsError;
use crate::ids::{ToolCallId, ToolName};

/// A tool the program offers a run and runs itself, as an OpenAI function
/// tool describes one: its name, what it does, and the JSON Schema of its
/// arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientTool {
    name: ToolName,
    description: String,
    parameters: serde_json::Map<String, serde_json::Value>,
}

impl ClientTool {
    pub fn new(
        name: ToolName,
        description: impl Into<String>,
        parameters: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        Self {
            name,
            description: description.into(),
            parameters,
        }
    }

    pub fn name(&self) -> &ToolName {
        &self.name
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    /// The JSON Schema of the tool's arguments.
    pub fn parameters(&self) -> &serde_json::Map<String, serde_json::Value> {
        &self.parameters
    }

    /// The tool as a start offers it.
    ///
    /// Behaviour rule B32, client tools (`BEHAVIOUR.md`).
    fn to_message(&self) -> pb::ClientTool {
        let parameters = serde_json::from_value(serde_json::Value::Object(self.parameters.clone()))
            .expect("every JSON object reads as a protobuf Struct");
        pb::ClientTool {
            name: self.name.to_string(),
            description: self.description.clone(),
            parameters: MessageField::some(parameters),
            ..Default::default()
        }
    }
}

/// The tools one start offers its run: no name twice, in the order they
/// were added.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClientTools(Vec<ClientTool>);

impl ClientTools {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a tool, or refuses it and leaves the tools as they were.
    ///
    /// Behaviour rule B32, client tools (`BEHAVIOUR.md`).
    pub fn insert(&mut self, tool: ClientTool) -> Result<(), ClientToolsError> {
        if self.0.iter().any(|offered| offered.name == tool.name) {
            return Err(ClientToolsError::DuplicateName(tool.name));
        }
        self.0.push(tool);
        Ok(())
    }

    pub fn iter(&self) -> impl Iterator<Item = &ClientTool> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The tools as a start offers them.
    pub(crate) fn to_messages(&self) -> Vec<pb::ClientTool> {
        self.0.iter().map(ClientTool::to_message).collect()
    }
}

/// A call a run made of a tool its client runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientToolCall {
    id: ToolCallId,
    tool: ToolName,
    arguments: String,
}

impl ClientToolCall {
    /// A call of the given tool, with its arguments as JSON text, as the
    /// model wrote them.
    pub fn new(id: ToolCallId, tool: ToolName, arguments: impl Into<String>) -> Self {
        Self {
            id,
            tool,
            arguments: arguments.into(),
        }
    }

    pub fn id(&self) -> &ToolCallId {
        &self.id
    }

    pub fn tool(&self) -> &ToolName {
        &self.tool
    }

    /// The call's arguments as JSON text, as the model wrote them. Text that
    /// is not JSON is the model's, kept as it wrote it.
    pub fn arguments(&self) -> &str {
        &self.arguments
    }

    /// The call with the result the program's tool gave it.
    ///
    /// Behaviour rule B32, client tools (`BEHAVIOUR.md`).
    pub fn with_result(self, result: impl Into<String>) -> ClientToolResult {
        ClientToolResult {
            call: self,
            result: result.into(),
        }
    }
}

/// A call of a client tool and the result the program's tool gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientToolResult {
    call: ClientToolCall,
    result: String,
}

impl ClientToolResult {
    pub fn call(&self) -> &ClientToolCall {
        &self.call
    }

    pub fn result(&self) -> &str {
        &self.result
    }
}

/// The messages a start sends for one run's client tool calls and their
/// results: the assistant's message that makes the calls, then one tool
/// message for each result, whose content is sent even when the result is
/// empty, since AURA refuses a tool message with none. No results send no
/// message.
///
/// Behaviour rule B32, client tools (`BEHAVIOUR.md`).
pub(crate) fn chat_messages(results: Vec<ClientToolResult>) -> Vec<pb::ChatMessage> {
    if results.is_empty() {
        return Vec::new();
    }
    let calls = pb::ChatMessage {
        role: pb::ChatRole::CHAT_ROLE_ASSISTANT.into(),
        tool_calls: results
            .iter()
            .map(|answered| pb::ChatToolCall {
                id: answered.call.id.to_string(),
                name: answered.call.tool.to_string(),
                arguments: answered.call.arguments.clone(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let answers = results.into_iter().map(|answered| pb::ChatMessage {
        role: pb::ChatRole::CHAT_ROLE_TOOL.into(),
        content: Some(answered.result),
        tool_call_id: Some(answered.call.id.into()),
        ..Default::default()
    });
    std::iter::once(calls).chain(answers).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> ClientTool {
        ClientTool::new(
            ToolName::try_from(name).expect("a tool name"),
            "Looks a thing up.",
            serde_json::Map::new(),
        )
    }

    #[test]
    fn a_tool_named_twice_is_refused_and_the_tools_stay_as_they_were() {
        let mut tools = ClientTools::new();
        assert!(tools.is_empty());
        tools.insert(tool("lookup")).expect("the first tool");
        let refused = tools.insert(tool("lookup")).expect_err("the second");
        assert_eq!(
            refused,
            ClientToolsError::DuplicateName(ToolName::try_from("lookup").expect("a tool name"))
        );
        assert_eq!(tools.iter().count(), 1);
    }

    #[test]
    fn an_empty_result_is_sent_as_empty_content() {
        let call = ClientToolCall::new(
            ToolCallId::try_from("call_1").expect("a call id"),
            ToolName::try_from("lookup").expect("a tool name"),
            "{}",
        );
        let messages = chat_messages(vec![call.with_result("")]);
        let written = serde_json::to_value(&messages[1]).expect("a message writes as JSON");
        assert_eq!(
            written,
            serde_json::json!({ "role": "CHAT_ROLE_TOOL", "content": "", "toolCallId": "call_1" })
        );
    }

    #[test]
    fn an_empty_schema_is_sent_as_an_empty_object() {
        let message = tool("lookup").to_message();
        let written = serde_json::to_value(&message).expect("a message writes as JSON");
        assert_eq!(
            written,
            serde_json::json!({ "name": "lookup", "description": "Looks a thing up.", "parameters": {} })
        );
    }
}
