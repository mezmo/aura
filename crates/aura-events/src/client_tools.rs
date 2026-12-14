//! Tools a run's client offers it, which the client runs itself, as the
//! run's `Accepted` records them.

use serde::{Deserialize, Serialize};

/// A tool the client offers a run and runs itself: the model sees it and
/// may call it, and the call goes back to the client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClientTool {
    pub name: String,
    pub description: String,
    /// The JSON Schema of the tool's arguments.
    pub parameters: serde_json::Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_client_tool_reads_back_as_it_was_written() {
        let tool = ClientTool {
            name: "Read".to_owned(),
            description: "Reads a file.".to_owned(),
            parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
        };
        let written = serde_json::to_value(&tool).unwrap();
        assert_eq!(
            written,
            json!({
                "name": "Read",
                "description": "Reads a file.",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
            })
        );
        assert_eq!(serde_json::from_value::<ClientTool>(written).unwrap(), tool);
    }
}
