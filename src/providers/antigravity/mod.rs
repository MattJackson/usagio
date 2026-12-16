//! Antigravity (Google's `agy` CLI — Gemini models on Google AI plans).
//!
//! ## Where agy keeps its login
//!
//! An OS keychain item written by go-keyring under service `gemini`. Current
//! agy reads and writes account `antigravity-unified` (log line "keyringAuth:
//! loaded unified token"); older builds used account `antigravity`, which
//! current agy ignores. On macOS go-keyring stores `go-keyring-base64:` +
//! base64(JSON); other backends may store the JSON as-is. The JSON is a Go
//! `oauth2.Token` plus identity:
//!
//! ```json
//! {"token":{"access_token":"ya29…","token_type":"Bearer","refresh_token":"1//…",
//!           "expiry":"2026-12-08T11:22:27.791225-08:00","expires_in":3599},
//!  "auth_method":"consumer","id_token_email":"user@example.com"}
//! ```
//!
//! usagio stores that keychain value verbatim as the account's secret blob
//! and writes it back verbatim to switch, to both items, so either agy
//! generation reads the chosen login. Never add `"unified": true` to a blob
//! usagio minted: agy then refreshes it with its separate unified-sign-in
//! OAuth client, which rejects usagio's refresh tokens (`unauthorized_client`).
//! Without the flag agy loads it as a consumer token ("keyringAuth: loaded
//! token") and refreshes it with `api::CLIENT_ID`, the client usagio uses.
//! A new `agy` reads the item at startup. A running agy CLI does not: it
//! keeps its login in memory (the "Stored token changed externally" reload
//! lives only in agy's IDE language server), so after a switch usagio tells
//! the user to restart it with `agy -c` (`Provider::restart_notice`).
//!
//! Refresh: Google's token endpoint with agy's consumer OAuth client
//! (`api::CLIENT_ID`). Its installed-app client secret is not in this source:
//! it is read at runtime from the installed `agy` binary, so refreshing a
//! stored login needs agy installed. Google refresh tokens are not
//! single-use, so a usagio refresh never invalidates the copy agy holds.
//!
//! Usage: direct RPCs against Google Code Assist with each account's own
//! token, so inactive accounts are polled too — see `api`.

mod api;
mod context;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;

use crate::providers::trait_def::{
    AccountKey, ActiveSlot, Capabilities, CaptureMode, CapturedAccount, ContextSource,
    CredentialFreshness, CredentialSync, IdentitySnapshot, LaunchMode, Launcher, LoginCapture,
    LoginFlow, LoginSpec, PResult, PlanCheck, PlanStatus, Provider, ProviderError, SecretBackend,
    TokenGrant, TokenLifecycle, TokenRequestStyle, UsageSnapshot, UsageSource,
};

/// go-keyring's service for agy's login.
const KEYRING_SERVICE: &str = "gemini";
/// The item current agy reads and writes.
const KEYRING_ACCOUNT_UNIFIED: &str = "antigravity-unified";
/// The item older agy builds used; current agy ignores it.
const KEYRING_ACCOUNT_LEGACY: &str = "antigravity";

/// go-keyring's marker for a base64-encoded value (macOS backend).
const B64_PREFIX: &str = "go-keyring-base64:";

pub(crate) fn new() -> Box<dyn Provider> {
    Box::new(AntigravityProvider)
}

pub(crate) struct AntigravityProvider;

// ---------------------------------------------------------------------------
// Blob codec
// ---------------------------------------------------------------------------

/// The keychain value decoded: its JSON, and whether it was base64-wrapped
/// (so a patched blob is written back in the same encoding).
#[derive(Debug, Clone, PartialEq)]
struct Decoded {
    json: Value,
    wrapped: bool,
}

fn decode_blob(blob: &str) -> PResult<Decoded> {
    let blob = blob.trim();
    let (text, wrapped) = match blob.strip_prefix(B64_PREFIX) {
        Some(b64) => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|e| ProviderError::Other(format!("agy credential is not base64: {e}")))?;
            let text = String::from_utf8(bytes)
                .map_err(|e| ProviderError::Other(format!("agy credential is not UTF-8: {e}")))?;
            (text, true)
        }
        None => (blob.to_string(), false),
    };
    let json: Value = serde_json::from_str(&text)
        .map_err(|e| ProviderError::Other(format!("agy credential is not JSON: {e}")))?;
    if !json.is_object() {
        return Err(ProviderError::Other(
            "agy credential is not a JSON object".into(),
        ));
    }
    Ok(Decoded { json, wrapped })
}

fn encode_blob(d: &Decoded) -> String {
    let text = d.json.to_string();
    if d.wrapped {
        format!(
            "{B64_PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
        )
    } else {
        text
    }
}

fn token_str<'a>(d: &'a Decoded, field: &str) -> Option<&'a str> {
    d.json["token"][field].as_str().filter(|s| !s.is_empty())
}

fn access_token(d: &Decoded) -> PResult<String> {
    token_str(d, "access_token")
        .map(String::from)
        .ok_or_else(|| ProviderError::Other("agy credential has no access_token".into()))
}

fn email_of(d: &Decoded) -> Option<String> {
    d.json["id_token_email"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// The access token's absolute expiry (unix seconds) from `token.expiry`.
fn expires_at(d: &Decoded) -> Option<i64> {
    d.json["token"]["expiry"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.timestamp())
}

fn expires_in_secs(d: &Decoded) -> i64 {
    // Unknown expiry reads as expired so callers refresh eagerly.
    expires_at(d)
        .map(|exp| exp.saturating_sub(Utc::now().timestamp()))
        .unwrap_or(0)
}

/// Write a fresh grant into the blob, keeping every other field (and the
/// keychain encoding) as agy wrote it.
fn patch_blob(blob: &str, grant: &TokenGrant) -> PResult<String> {
    let mut d = decode_blob(blob)?;
    let obj = d
        .json
        .as_object_mut()
        .ok_or_else(|| ProviderError::Other("agy credential is not a JSON object".into()))?;
    let token = obj
        .entry("token")
        .or_insert_with(|| Value::Object(Default::default()));
    let token = token
        .as_object_mut()
        .ok_or_else(|| ProviderError::Other("agy credential `token` is not an object".into()))?;
    token.insert("access_token".into(), Value::String(grant.access.clone()));
    if let Some(rt) = grant.refresh.as_ref().filter(|r| !r.is_empty()) {
        token.insert("refresh_token".into(), Value::String(rt.clone()));
    }
    token
        .entry("token_type")
        .or_insert_with(|| Value::String("Bearer".into()));
    let expiry = Utc::now() + chrono::Duration::seconds(grant.expires_in_secs.max(0));
    // Go's time.Time JSON form (RFC 3339 with fractional seconds).
    token.insert(
        "expiry".into(),
        Value::String(expiry.to_rfc3339_opts(SecondsFormat::Micros, true)),
    );
    token.insert(
        "expires_in".into(),
        Value::from(grant.expires_in_secs.max(0)),
    );
    Ok(encode_blob(&d))
}

fn identity_of(d: &Decoded, email: Option<String>) -> IdentitySnapshot {
    IdentitySnapshot {
        email,
        uuid: None,
        display_name: None,
        native_blob: serde_json::json!({
            "auth_method": d.json["auth_method"],
        }),
    }
}

/// Decode a captured blob into an account. The email comes from the blob's
/// `id_token_email`, else (one network call) Google's userinfo endpoint.
fn capture_blob(blob: String) -> PResult<CapturedAccount> {
    let d = decode_blob(&blob)?;
    let access = access_token(&d)?;
    let email = match email_of(&d) {
        Some(e) => Some(e),
        None => api::fetch_email(&access).ok().flatten(),
    };
    let tokens = TokenGrant {
        access,
        refresh: token_str(&d, "refresh_token").map(String::from),
        expires_in_secs: expires_in_secs(&d),
    };
    Ok(CapturedAccount {
        identity: identity_of(&d, email),
        secret_blob: blob,
        tokens,
    })
}

// ---------------------------------------------------------------------------
// Keychain slot
// ---------------------------------------------------------------------------

/// Whether usagio's secret store reaches the item agy uses. macOS (security(1)
/// generic password) and Linux (Secret Service, attributes service/username)
/// address it by the same (service, account) pair go-keyring does; Windows'
/// Credential Manager target names differ (go-keyring: `gemini:antigravity`),
/// so the slot is not wired there.
fn slot_supported() -> bool {
    crate::platform::current().os_display_name() != "Windows"
}

/// The login agy reads: the unified item, else (older agy) the legacy one.
fn slot_read() -> PResult<Option<String>> {
    if !slot_supported() {
        return Ok(None);
    }
    let platform = crate::platform::current();
    let secrets = platform.secrets();
    let get = |account: &str| {
        secrets
            .get(KEYRING_SERVICE, account)
            .map_err(|e| ProviderError::Other(format!("reading agy keychain item: {e:#}")))
    };
    pick_slot(get(KEYRING_ACCOUNT_UNIFIED)?, || {
        get(KEYRING_ACCOUNT_LEGACY)
    })
}

/// Prefer the unified item; fall back to the legacy one only when it's absent.
fn pick_slot(
    unified: Option<String>,
    legacy: impl FnOnce() -> PResult<Option<String>>,
) -> PResult<Option<String>> {
    match unified.filter(|b| !b.trim().is_empty()) {
        Some(b) => Ok(Some(b)),
        None => legacy(),
    }
}

/// Write the login to both items: current agy reads only the unified one,
/// older agy only the legacy one.
fn slot_write(blob: &str) -> PResult<()> {
    if !slot_supported() {
        return Err(ProviderError::Unsupported);
    }
    let platform = crate::platform::current();
    let secrets = platform.secrets();
    let set = |account: &str, value: &str| {
        secrets
            .set(KEYRING_SERVICE, account, value.trim())
            .map_err(|e| ProviderError::Other(format!("writing agy keychain item: {e:#}")))
    };
    set(KEYRING_ACCOUNT_UNIFIED, blob)?;
    set(KEYRING_ACCOUNT_LEGACY, blob)
}

// ---------------------------------------------------------------------------
// Provider
// ---------------------------------------------------------------------------

impl Provider for AntigravityProvider {
    fn provider_id(&self) -> &'static str {
        "antigravity"
    }

    fn display_name(&self) -> &'static str {
        "Antigravity"
    }

    fn icon_png16(&self) -> Option<&'static [u8]> {
        Some(include_bytes!("../../../assets/icons/16/antigravity.png"))
    }

    fn cli_login_hint(&self) -> Option<&'static str> {
        Some("agy")
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_usage: true,
            supports_switching: true,
            supports_launch: true,
            supports_remove: true,
            supports_email_capture: true,
            secret_backend: SecretBackend::Keychain,
            capture_mode: CaptureMode::CredsOnDisk,
        }
    }

    /// Google reports exact remaining fractions (99.38% still serves), so
    /// only a window within a hundredth of a point of the limit is used up.
    fn blocked_pct(&self) -> f64 {
        99.99
    }

    /// Google answers `retrieveUserQuotaSummary` from replicas that lag:
    /// seconds apart the same account reads used up (weekly 0 left, 5h
    /// disabled) and then 99.45% from an older copy. Within one reset a
    /// bucket only fills, so the lower reading is the stale one.
    fn usage_only_rises(&self) -> bool {
        true
    }

    /// Remaining fractions are exact, not rounded to whole percents.
    fn whole_percent(&self) -> bool {
        false
    }

    /// A running agy CLI keeps its login in memory: it never re-reads the
    /// keychain mid-session (only agy's IDE language server does), so it stays
    /// on the old account until restarted.
    fn restart_notice(&self, key: &str) -> Option<String> {
        agy_running().then(|| restart_notice_text(key))
    }

    fn window_order(&self) -> &'static [&'static str] {
        &["session", "weekly"]
    }

    fn login_capture(&self) -> Option<&dyn LoginCapture> {
        Some(self)
    }

    fn token_lifecycle(&self) -> Option<&dyn TokenLifecycle> {
        Some(self)
    }

    fn usage_source(&self) -> Option<&dyn UsageSource> {
        Some(self)
    }

    fn plan_check(&self) -> Option<&dyn PlanCheck> {
        Some(self)
    }

    fn active_slot(&self) -> Option<&dyn ActiveSlot> {
        Some(self)
    }

    fn credential_sync(&self) -> Option<&dyn CredentialSync> {
        Some(self)
    }

    fn login_flow(&self) -> Option<&dyn LoginFlow> {
        Some(self)
    }

    fn launcher(&self) -> Option<&dyn Launcher> {
        Some(self)
    }

    fn context_source(&self) -> Option<&dyn ContextSource> {
        Some(self)
    }
}

impl LoginCapture for AntigravityProvider {
    fn capture_current_login(&self) -> PResult<Option<CapturedAccount>> {
        match slot_read()? {
            Some(blob) => capture_blob(blob).map(Some),
            None => Ok(None),
        }
    }
}

impl TokenLifecycle for AntigravityProvider {
    fn parse_stored_blob(&self, blob: &str) -> PResult<TokenGrant> {
        let d = decode_blob(blob)?;
        Ok(TokenGrant {
            access: access_token(&d)?,
            refresh: token_str(&d, "refresh_token").map(String::from),
            expires_in_secs: expires_in_secs(&d),
        })
    }

    fn patch_stored_blob(&self, blob: &str, grant: &TokenGrant) -> PResult<String> {
        patch_blob(blob, grant)
    }

    fn refresh_token(&self, refresh: &str) -> PResult<TokenGrant> {
        let r = api::refresh(refresh)?;
        Ok(TokenGrant {
            access: r.access_token,
            // Google keeps the refresh token unless it says otherwise.
            refresh: Some(r.refresh_token.unwrap_or_else(|| refresh.to_string())),
            expires_in_secs: r.expires_in,
        })
    }

    /// Google refresh tokens are reusable, so refreshing the active login
    /// while agy holds the same refresh token is safe.
    fn supports_active_refresh(&self) -> bool {
        true
    }

    fn refresh_token_reusable(&self) -> bool {
        true
    }
}

impl UsageSource for AntigravityProvider {
    fn fetch_usage(&self, access_token: &str) -> PResult<UsageSnapshot> {
        api::fetch_usage(access_token)
    }
}

impl PlanCheck for AntigravityProvider {
    fn check_plan(&self, access_token: &str) -> Option<PlanStatus> {
        api::load_code_assist(access_token)
            .ok()
            .and_then(|load| api::parse_plan(&load))
    }
}

impl ActiveSlot for AntigravityProvider {
    fn write_active_account(&self, blob: &str, _identity: &IdentitySnapshot) -> PResult<()> {
        if blob.trim().is_empty() {
            return Err(ProviderError::NotLoggedIn);
        }
        // Refuse anything agy couldn't load rather than break its login.
        let d = decode_blob(blob)?;
        access_token(&d)?;
        slot_write(blob)
    }

    fn read_active_identity(&self) -> PResult<Option<IdentitySnapshot>> {
        let Some(blob) = slot_read()? else {
            return Ok(None);
        };
        let d = decode_blob(&blob)?;
        Ok(Some(identity_of(&d, email_of(&d))))
    }

    fn read_active_slot(&self) -> PResult<Option<String>> {
        slot_read()
    }
}

impl CredentialSync for AntigravityProvider {
    /// agy keeps its login in the keychain, not a file: nothing to watch.
    /// The active login's rotations are adopted through `ActiveSlot` instead.
    fn credential_paths(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    fn identify_credential(&self, blob: &str) -> Option<AccountKey> {
        let d = decode_blob(blob).ok()?;
        let email = email_of(&d)?;
        Some(AccountKey::new(self.provider_id(), email))
    }

    fn credential_freshness(&self, blob: &str) -> CredentialFreshness {
        let Ok(d) = decode_blob(blob) else {
            return CredentialFreshness::Invalid;
        };
        if token_str(&d, "access_token").is_none() || email_of(&d).is_none() {
            return CredentialFreshness::Invalid;
        }
        let Some(exp) = expires_at(&d) else {
            return CredentialFreshness::Unknown;
        };
        let remaining = exp.saturating_sub(Utc::now().timestamp());
        if remaining <= 0 {
            CredentialFreshness::Expired
        } else if remaining < crate::credentials::REFRESH_SKEW_SECS {
            CredentialFreshness::ExpiresIn(Duration::from_secs(remaining as u64))
        } else {
            CredentialFreshness::Fresh
        }
    }

    /// Absorb a newer blob for an already-captured account (never creates
    /// one), and only if its expiry is at least as new as what's stored.
    fn absorb_credential(&self, account: &AccountKey, blob: &str) -> PResult<()> {
        if account.provider != self.provider_id() {
            return Ok(());
        }
        if self.identify_credential(blob).as_ref() != Some(account) {
            return Err(ProviderError::Other(
                "credential identity does not match the destination account".into(),
            ));
        }
        let Ok(d) = decode_blob(blob) else {
            return Ok(());
        };
        let Ok(access) = access_token(&d) else {
            return Ok(());
        };
        let Some(refresh) = token_str(&d, "refresh_token").map(String::from) else {
            return Ok(());
        };
        let exp = expires_at(&d).unwrap_or(0);
        let blob_owned = blob.to_string();
        crate::credentials::with_state_lock_absorb(|st| {
            if let Some(a) = st.find_provider_account_mut(self.provider_id(), &account.key) {
                if exp >= a.expires_at {
                    a.secret_blob = blob_owned;
                    a.access_token = access;
                    a.refresh_token = refresh;
                    a.expires_at = exp;
                    a.needs_relogin = false;
                }
            }
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// Browser login, launch, context
// ---------------------------------------------------------------------------

/// agy's OAuth scopes (what its own consumer login is granted).
const LOGIN_SCOPES: &[&str] = &[
    "openid",
    "email",
    "profile",
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/aicode",
    "https://www.googleapis.com/auth/cclog",
    "https://www.googleapis.com/auth/experimentsandconfigs",
];

/// Whether go-keyring base64-wraps values here (its macOS backend does).
fn keyring_wraps() -> bool {
    crate::platform::current().os_display_name() == "macOS"
}

/// A fresh keychain blob in agy's format for a new login. go-keyring's macOS
/// backend base64-wraps the value; Secret Service stores it as-is.
fn new_blob(grant: &TokenGrant, email: &str) -> PResult<String> {
    let skeleton = Decoded {
        json: serde_json::json!({
            "token": {},
            "auth_method": "consumer",
            "id_token_email": email,
        }),
        wrapped: keyring_wraps(),
    };
    patch_blob(&encode_blob(&skeleton), grant)
}

impl LoginFlow for AntigravityProvider {
    /// agy's client is a Google installed-app client, so any loopback
    /// redirect is accepted. `access_type=offline` + `prompt=consent` make
    /// Google issue a refresh token on every sign-in, renewals included.
    fn login_spec(&self) -> LoginSpec {
        LoginSpec {
            authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
            token_url: api::TOKEN_URL,
            client_id: api::CLIENT_ID,
            scopes: LOGIN_SCOPES,
            redirect_port: None,
            fallback_redirect_port: None,
            redirect_host: "127.0.0.1",
            redirect_path: "/callback",
            extra_authorize_params: &[("access_type", "offline"), ("prompt", "consent")],
            login_hint_param: Some("login_hint"),
            token_request: TokenRequestStyle::Form,
        }
    }

    /// The installed-app secret, read from the installed agy (as refresh does).
    fn client_secrets(&self) -> Vec<String> {
        api::client_secrets()
    }

    fn complete_login(&self, response: &Value) -> PResult<CapturedAccount> {
        let field = |f: &str| {
            response
                .get(f)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .ok_or_else(|| ProviderError::Other(format!("Google sign-in returned no {f}")))
        };
        let grant = TokenGrant {
            access: field("access_token")?,
            refresh: Some(field("refresh_token")?),
            expires_in_secs: response["expires_in"].as_i64().unwrap_or(3599),
        };
        // Identity from Google, never from the browser window.
        let email = api::fetch_email(&grant.access)?.ok_or_else(|| {
            ProviderError::Other("Google sign-in did not say which account it was".into())
        })?;
        capture_blob(new_blob(&grant, &email)?)
    }

    fn account_page_url(&self) -> Option<&'static str> {
        Some("https://myaccount.google.com/")
    }

    /// Google blocks sign-in in embedded web views; `login_hint` still picks
    /// the account in the browser's account chooser.
    fn embedded_window_allowed(&self) -> bool {
        false
    }
}

/// `agy`, or `agy --continue` (its most recent conversation).
fn launch_command(mode: LaunchMode) -> std::process::Command {
    let bin = api::agy_binary().unwrap_or_else(|| PathBuf::from("agy"));
    let mut command = std::process::Command::new(bin);
    if matches!(mode, LaunchMode::Continue) {
        command.arg("--continue");
    }
    command
}

impl Launcher for AntigravityProvider {
    fn launch_client(&self, mode: LaunchMode) -> PResult<std::process::ExitStatus> {
        launch_command(mode).status().map_err(ProviderError::Io)
    }
}

impl ContextSource for AntigravityProvider {
    fn collect_context(
        &self,
        project: Option<&std::path::Path>,
    ) -> Result<Vec<crate::context_ledger::LedgerItem>, crate::context_ledger::LedgerError> {
        context::collect(project)
    }

    fn input_usd_per_million(&self) -> f64 {
        2.0 // ballpark Gemini Pro-class input; not tied to one model
    }

    fn context_aliases(&self) -> &'static [&'static str] {
        &["agy"]
    }
}

/// The notice for a running agy after a switch to `key`.
fn restart_notice_text(key: &str) -> String {
    format!(
        "Antigravity switched to {key}. Running agy sessions stay on the old \
         account: quit agy and run `agy -c` to continue on {key}."
    )
}

/// Whether an `agy` process is running (exact process-name match).
fn agy_running() -> bool {
    if !slot_supported() {
        return false;
    }
    std::process::Command::new("pgrep")
        .args(["-x", "agy"])
        .output()
        .is_ok_and(|o| o.status.success())
}
