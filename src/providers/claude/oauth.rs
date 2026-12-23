//! OAuth refresh-token grant. We only ever refresh here; new accounts come
//! from the provider's own browser login (`ClaudeProvider::login_spec` /
//! `complete_login`) or from capturing a real `claude` login.

use serde::Deserialize;

use super::config;
use crate::providers::trait_def::{ProviderError, TokenGrant};

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    /// OPTIONAL in a refresh-grant response (RFC 6749 §6): when the server does
    /// not rotate the refresh token it may omit this, and the old one stays valid.
    #[serde(default)]
    refresh_token: Option<String>,
    /// Lifetime of the access token, in seconds.
    expires_in: i64,
    /// Lifetime of the refresh token, in seconds. Claude Code turns this into
    /// the keychain's `refreshTokenExpiresAt` and warns "Your login expires in
    /// N days" off it, so every rotation must carry it forward.
    #[serde(default)]
    refresh_token_expires_in: Option<i64>,
}

/// Refresh outcomes distinguished so callers can react correctly.
///
/// The critical signal is `InvalidGrant`: Anthropic's OAuth server rotates
/// the refresh token on every successful refresh and single-uses the old
/// one, so a stale copy — most often produced when the user runs the real
/// `claude` CLI, which refreshes and rotates behind our back — comes back
/// as HTTP 400 invalid_grant and is permanently dead for that grant family.
/// The account needs a fresh `/login`; no amount of retrying will help.
#[derive(Debug)]
pub(crate) enum RefreshError {
    /// Anthropic said 400 (or the account has no refresh token to send).
    /// The stored refresh token is now permanently dead; user must re-login.
    InvalidGrant,
    /// Anthropic said 429. Back off; retry later.
    RateLimited,
    /// Network / 5xx / parse error. Retry with backoff is fine.
    Transient(String),
}

impl From<anyhow::Error> for RefreshError {
    fn from(error: anyhow::Error) -> Self {
        Self::Transient(format!("cannot serialize credential refresh: {error}"))
    }
}

impl std::fmt::Display for RefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RefreshError::InvalidGrant => write!(f, "refresh token rejected (invalid_grant)"),
            RefreshError::RateLimited => write!(f, "token endpoint rate-limited (429)"),
            RefreshError::Transient(s) => write!(f, "transient: {s}"),
        }
    }
}

impl std::error::Error for RefreshError {}

/// One refresh grant's result: the new tokens plus the refresh token's own
/// lifetime when the server states it.
pub(crate) struct Refreshed {
    pub(crate) grant: TokenGrant,
    pub(crate) refresh_token_expires_in: Option<i64>,
}

/// Spend `refresh` on a new access token (not persisted — the lifecycle
/// engine serializes refreshers and saves the rotation). Errors are typed so
/// the caller can decide policy: `InvalidGrant` means the account needs a
/// fresh `/login`; anything else is worth another try on the next tick.
pub(crate) fn refresh_grant(refresh: &str) -> Result<Refreshed, RefreshError> {
    if refresh.is_empty() {
        // Nothing to send. Treat identically to a rejected grant so the
        // account gets flagged and skipped consistently.
        return Err(RefreshError::InvalidGrant);
    }
    let body = serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh,
        "client_id": config::CLIENT_ID,
    });
    let tok = post_token(&body)?;
    crate::logging::log(&format!(
        "event=token_refreshed provider=claude rt_expires_in={}",
        tok.refresh_token_expires_in
            .map_or_else(|| "none".to_string(), |s| format!("{s}s"))
    ));
    Ok(Refreshed {
        grant: TokenGrant {
            access: tok.access_token,
            // RFC 6749 §6: keep the old refresh token if none was rotated.
            refresh: Some(tok.refresh_token.unwrap_or_else(|| refresh.to_string())),
            expires_in_secs: tok.expires_in,
        },
        refresh_token_expires_in: tok.refresh_token_expires_in,
    })
}

impl From<RefreshError> for ProviderError {
    fn from(e: RefreshError) -> Self {
        match e {
            RefreshError::InvalidGrant => ProviderError::Auth,
            RefreshError::RateLimited => ProviderError::RateLimited {
                retry_after_secs: None,
            },
            RefreshError::Transient(s) => ProviderError::Transient(s),
        }
    }
}

fn token_url() -> String {
    crate::endpoints::url(crate::endpoints::Endpoint::ClaudeToken)
}

fn post_token(body: &serde_json::Value) -> Result<TokenResponse, RefreshError> {
    let resp = super::http_agent()
        .post(&token_url())
        .set("Content-Type", "application/json")
        .set("anthropic-beta", config::OAUTH_BETA)
        .send_json(body.clone());
    match resp {
        Ok(r) => r
            .into_json::<TokenResponse>()
            .map_err(|e| RefreshError::Transient(format!("parsing token response: {e}"))),
        Err(ureq::Error::Status(code @ (400 | 401), r)) => {
            // Read for its error code only; never logged (see below).
            let body = r.into_string().unwrap_or_default();
            Err(if crate::providers::oauth_client_refused(&body) {
                RefreshError::Transient(format!(
                    "token endpoint refused usagio's client (HTTP {code}); usagio needs an update"
                ))
            } else {
                RefreshError::InvalidGrant
            })
        }
        Err(ureq::Error::Status(429, _)) => Err(RefreshError::RateLimited),
        Err(ureq::Error::Status(code, _)) => {
            // Don't include the raw response body — it can echo submitted request
            // data and ends up in the debug log. The status code is enough.
            Err(RefreshError::Transient(format!(
                "token endpoint returned HTTP {code}"
            )))
        }
        Err(e) => Err(RefreshError::Transient(format!(
            "token request failed: {e}"
        ))),
    }
}

#[cfg(test)]
#[path = "oauth_tests.rs"]
mod tests;
