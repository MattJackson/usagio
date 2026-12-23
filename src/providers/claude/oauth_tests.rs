use super::*;

use crate::lifecycle::needs_refresh;

#[test]
fn needs_refresh_boundaries() {
    let now = 1_000_000_000_000; // arbitrary "now" in millis
    let skew = 300; // 5 min
    assert!(!needs_refresh(now + 3_600_000, now, skew));
    assert!(needs_refresh(now + 60_000, now, skew));
    assert!(needs_refresh(now - 1, now, skew));
}

#[test]
fn needs_refresh_saturates_on_corrupt_expiry() {
    assert!(needs_refresh(i64::MIN, 1_000_000_000_000, 300));
    assert!(!needs_refresh(i64::MAX, 0, 300));
}

#[test]
fn refresh_with_empty_refresh_token_returns_invalid_grant_without_network() {
    // No refresh token to send is treated identically to a rejected grant so
    // the caller flags for re-login instead of hammering the endpoint.
    let err = refresh_grant("")
        .err()
        .expect("empty refresh token must not succeed");
    assert!(matches!(err, RefreshError::InvalidGrant));
}

#[test]
fn refresh_error_display_carries_variant() {
    // Callers log these; make sure the InvalidGrant string is stable enough
    // to be recognized (the fix hinges on catching invalid_grant explicitly).
    assert!(RefreshError::InvalidGrant
        .to_string()
        .contains("invalid_grant"));
    assert!(RefreshError::RateLimited.to_string().contains("429"));
    let s = RefreshError::Transient("boom".into()).to_string();
    assert!(s.contains("boom"));
}

/// robustness-01: a server that accepts the TCP connection but never writes a
/// response must not hang the caller forever. Before the shared
/// `http_agent()` (with `.timeout_read()` set) existed, the default
/// `ureq::Agent` only bounded the TCP *connect*, so this exact scenario
/// (connection accepted, response withheld) would block indefinitely.
#[test]
fn post_token_read_timeout_fails_fast_not_forever() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stalling server");
    let addr = listener.local_addr().expect("local_addr");
    std::thread::spawn(move || {
        // Accept the connection and hold it open well past the client's read
        // timeout without ever writing a response byte.
        if let Ok((stream, _)) = listener.accept() {
            std::thread::sleep(std::time::Duration::from_secs(30));
            drop(stream);
        }
    });
    let url = format!("http://{addr}/oauth/token");
    crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeToken, Some(&url));
    let start = std::time::Instant::now();
    let err = refresh_grant("ref")
        .err()
        .expect("stalled server must not succeed");
    let elapsed = start.elapsed();
    crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeToken, None);
    assert!(
        matches!(err, RefreshError::Transient(_)),
        "expected a transient (timeout) error, got {err:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(20),
        "expected the read timeout to fire well under 20s, took {elapsed:?}"
    );
}

#[test]
fn token_response_allows_missing_refresh_token() {
    // RFC 6749 §6: refresh_token is OPTIONAL in a refresh-grant response.
    let r: TokenResponse =
        serde_json::from_str(r#"{"access_token":"a","expires_in":3600}"#).unwrap();
    assert_eq!(r.access_token, "a");
    assert!(r.refresh_token.is_none());
    // And it still parses when present.
    let r2: TokenResponse =
        serde_json::from_str(r#"{"access_token":"a","refresh_token":"r2","expires_in":10}"#)
            .unwrap();
    assert_eq!(r2.refresh_token.as_deref(), Some("r2"));
}

/// Claude answers 400 both to a dead login and to a client ID it doesn't know.
/// Only the first may flag the account for a new sign-in.
#[test]
fn a_refused_client_is_not_a_dead_login() {
    let refresh_against = |status: u16, body: &str| {
        let (url, _hits) = crate::test_support::spawn_mock_usage_server(status, body.into());
        crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeToken, Some(&url));
        let err = refresh_grant("rt").err().expect("must fail");
        crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeToken, None);
        err
    };
    // The live answer to an unknown client ID (2026-12-23).
    let refused = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Client with id dead not found"}}"#;
    let err = refresh_against(400, refused);
    assert!(matches!(err, RefreshError::Transient(_)), "got {err:?}");
    assert!(err.to_string().contains("needs an update"), "{err}");

    for (status, body) in [
        (400, r#"{"error":"invalid_grant"}"#),
        (400, "{}"),
        (401, "not json"),
    ] {
        let err = refresh_against(status, body);
        assert!(
            matches!(err, RefreshError::InvalidGrant),
            "HTTP {status} {body}: {err:?}"
        );
    }
}
