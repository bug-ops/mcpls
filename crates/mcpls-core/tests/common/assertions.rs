//! Assertion helpers for e2e test sub-cases.

use serde_json::Value;

/// Extract the text content from an MCP tool call response.
///
/// MCP tool responses have the shape:
/// `{"result": {"content": [{"type": "text", "text": "<json string>"}]}}`
///
/// Returns the inner text string or an empty string if absent.
pub fn content_text(response: &Value) -> String {
    response["result"]["content"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|item| item["text"].as_str())
        .unwrap_or("")
        .to_owned()
}

/// Assert that the MCP response is not an MCP-level error (isError = true).
///
/// Returns the text content on success.
pub fn assert_tool_ok(response: &Value) -> String {
    let is_error = response["result"]["isError"].as_bool().unwrap_or(false);
    assert!(
        !is_error,
        "Expected successful tool response, got isError=true: {}",
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("<no text>")
    );
    content_text(response)
}
