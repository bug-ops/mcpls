//! #1033: `skills/get` does not echo an unbounded URI.

use serde_json::json;

use crate::harness::Workspace;

#[test]
fn test_skills_get_of_a_long_non_skill_uri_has_a_bounded_error() {
    let workspace = Workspace::new(&[]);
    let mut mcp = workspace.start();
    let uri = format!("skill://x/{}", "a".repeat(100_000));

    let response = mcp.request("skills/get", &json!({"uri": uri}));

    assert_eq!(response["error"]["code"], json!(-32602));
    let length = response.to_string().len();
    assert!(length <= 1024, "the response holds {length} bytes");
    let message = response["error"]["message"].as_str().expect("message");
    assert!(message.contains("SKILL.md"), "{message}");
}
