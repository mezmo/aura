//! The conformance case for a session's id from its name holds the ids
//! AURA's own `SessionId::from_name` makes, so the SDK's copy, which the
//! case checks, and the server's cannot drift apart unseen.

use std::path::Path;

use serde_json::Value;

#[test]
fn the_case_holds_the_ids_aura_makes_from_each_name() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../sdk/conformance/cases/b24-a-session-id-from-each-form-of-name.json");
    let case: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("the case file"))
        .expect("the case is JSON");
    let operations = case["do"].as_array().expect("a list of operations");
    let results = case["expect"]["result"]
        .as_array()
        .expect("a list of results");
    assert_eq!(operations.len(), results.len(), "one result per operation");
    for (operation, result) in operations.iter().zip(results) {
        assert_eq!(operation["type"], "SessionIdFromName");
        let name = operation["text"].as_str().expect("a name");
        let id_in_case = result["ok"].as_str().expect("an id");
        let id_from_aura = aura_events::SessionId::from_name(
            aura_events::SessionId::new(name).expect("a name AURA takes"),
        );
        assert_eq!(
            id_from_aura.as_str(),
            id_in_case,
            "the id AURA makes from {name:?}"
        );
    }
}
