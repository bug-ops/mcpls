//! Acceptance tests for resource URI rejection reasons.

use mcpls_core::bridge::resources::parse_uri;

// #958
#[test]
fn test_parse_uri_authority_rejection_does_not_claim_the_prefix_is_missing() {
    let error = parse_uri("lsp-diagnostics://evil-host/x").expect_err("authority is refused");

    let message = error.to_string();
    assert!(message.contains("authority"), "{message}");
    assert!(message.contains("evil-host"), "{message}");
    assert!(
        !message.contains("expected 'lsp-diagnostics:///' prefix"),
        "{message}"
    );
}

// #958
#[test]
fn test_parse_uri_error_debug_is_bounded_for_a_long_uri() {
    for prefix in ["https://", "lsp-diagnostics://evil-host/"] {
        let uri = format!("{prefix}{}", "a".repeat(100_000));

        let error = parse_uri(&uri).expect_err("refused");

        let length = format!("{error:?}").len();
        assert!(length < 10_000, "{prefix}: Debug holds {length} bytes");
    }
}
