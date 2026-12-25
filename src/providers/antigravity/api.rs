//! Google Code Assist ("cloudcode-pa") calls `agy` itself makes, and the pure
//! parsers that turn their JSON into usagio's usage shapes.
//!
//! Request shapes, verified 2026-12-23 against agy 1.6.3's captured requests
//! (`agy -p /usage --output-format json` is the oracle the parse matches):
//!
//! - Every call is `POST https://daily-cloudcode-pa.googleapis.com/v1internal:<rpc>`
//!   with `Authorization: Bearer <access_token>`, `Content-Type:
//!   application/json` and agy's own `User-Agent`, `antigravity/cli/<version>
//!   (aidev_client; os_type=<os>; arch=<arch>; auth_method=consumer)`. The
//!   User-Agent is what the backend keys the client on: a UA without the
//!   `antigravity/` product token gets `loadCodeAssist` answering
//!   `UNSUPPORTED_CLIENT` (no tier, no project) and every quota RPC 403; one
//!   with it but without the `cli/` segment (e.g. `antigravity/1.5.26
//!   darwin/arm64`) is answered, but `retrieveUserQuotaSummary` then omits the
//!   "Gemini Models" group, so agy's default models look unused (verified
//!   2026-12-09 against agy 1.5.27's captured request).
//! - `X-Aicode-Account-Track: consumer`: required for a login made by agy's
//!   unified sign-in (`"unified": true` blobs, agy 1.6). Without it
//!   `loadCodeAssist` answers `GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT` with no tier
//!   or project, although the account has a plan. Older logins accept it too.
//! - `loadCodeAssist` body: `{"metadata":{"ideType":"ANTIGRAVITY"}}`. Returns
//!   `currentTier`, `paidTier` (`id` "free-tier" on the free plan) and
//!   `cloudaicompanionProject`, the project every quota RPC needs. Never send
//!   `"mode":"HEALTH_CHECK"`: it returns a project whose quota summary is a
//!   placeholder reading 100% remaining.
//! - `retrieveUserQuotaSummary` body: `{"project":"<cloudaicompanionProject>"}`
//!   (without `project` it is 403 SUBSCRIPTION_REQUIRED). Response
//!   (`google.internal.cloud.code.v1internal.RetrieveUserQuotaSummaryResponse`):
//!   `groups[{displayName, description, buckets[{bucketId, displayName,
//!   window ("weekly" | "5h"), remainingFraction | remainingAmount, disabled,
//!   resetTime}]}]`, `description`, `modelAvailabilities`, `bankedResets
//!   [{resetId, displayLabel, expireTime, claimable, ineligibleReason,
//!   remainingCount, bucketIds}]`. A bucket nobody has touched yet has no
//!   `resetTime`.
//!
//! `claimBankedQuotaReset` (and every other mutating RPC) is never called.

use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::providers::trait_def::{
    ClearedLimit, Credits, Money, PResult, PlanStatus, ProviderError, ReportedUsage, ResetGrant,
    UsageSnapshot, UsageWindow, SESSION_LIMIT_KEY, WEEKLY_LIMIT_KEY,
};

/// The Code Assist host agy talks to (its logs show every call going here).
pub(crate) const API_BASE: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal";

/// agy version we present as. Keep it a real agy release. The backend does not
/// gate on it (1.5.27 and 1.6.3 get the same answers).
const AGY_VERSION: &str = "1.6.3";

/// The account track agy names on its Code Assist calls (see the module doc).
pub(super) const ACCOUNT_TRACK: (&str, &str) = ("X-Aicode-Account-Track", "consumer");

/// Google's token endpoint, used for refresh grants.
pub(super) const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// agy's consumer-login OAuth client. It is the only one of agy's three
/// embedded clients that accepts agy's refresh tokens.
///
/// Its client secret (an installed-app secret, not confidential by design —
/// RFC 8252 §8.5) is deliberately NOT a constant here: it is read at runtime
/// from the installed `agy` binary (see `client_secret_candidates`), so the
/// source carries no secret and a future agy that rotates it keeps working.
pub(super) const CLIENT_ID: &str =
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";

/// The client behind agy's newer "unified" Google sign-in (blobs it writes
/// with `"unified": true`). Its refresh tokens are rejected by `CLIENT_ID`
/// with `unauthorized_client`, and vice versa, so refresh tries both. Its
/// secret is read from the agy binary like `CLIENT_ID`'s.
pub(super) const UNIFIED_CLIENT_ID: &str =
    "884354919052-36trc1jjb3tguiac32ov6cod268c5blh.apps.googleusercontent.com";

/// The clients tried first for a stored refresh token. Any other client ID
/// found in the installed agy is tried after these (see `refresh_clients`), so
/// a sign-in client a later agy adds works without a usagio release.
const KNOWN_CLIENTS: &[&str] = &[CLIENT_ID, UNIFIED_CLIENT_ID];

/// Google's OpenID userinfo endpoint (email fallback when a blob lacks
/// `id_token_email`).
const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";

const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Code Assist often accepts a request and never answers it (up to a third of
/// polls some hours, 2026-12-23), while a healthy answer takes well under a
/// second and a second attempt normally gets one. So give up on an attempt
/// early and ask again, rather than spend one long timeout on a dead request.
const RPC_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(4);
pub(super) const RPC_ATTEMPTS: u32 = 4;
const RPC_RETRY_PAUSE: Duration = Duration::from_millis(250);

fn http_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        // No pooled connections: Google's front end drops idle keep-alive
        // connections without a close ureq sees, so a POST on a reused one
        // (a token refresh ~50 min after the last) died with "Connection
        // reset by peer", and ureq never retries a POST. Polls are minutes
        // apart, so a fresh connection per call costs nothing that matters.
        ureq::AgentBuilder::new()
            .timeout_read(HTTP_TIMEOUT)
            .timeout_write(HTTP_TIMEOUT)
            .max_idle_connections(0)
            .max_idle_connections_per_host(0)
            .build()
    })
}

/// `<os>/<arch>` in Go's spelling, as agy reports itself.
fn go_os_arch() -> (&'static str, &'static str) {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    };
    (os, arch)
}

/// agy's own User-Agent (minus its build `cl=` number). The `cli/` segment
/// matters: without it `retrieveUserQuotaSummary` leaves out the Gemini group.
pub(super) fn user_agent() -> String {
    let (os, arch) = go_os_arch();
    format!(
        "antigravity/cli/{AGY_VERSION} (aidev_client; os_type={os}; arch={arch}; \
         auth_method=consumer)"
    )
}

pub(super) fn load_code_assist_body() -> Value {
    json!({ "metadata": { "ideType": "ANTIGRAVITY" } })
}

fn status_error(rpc: &str, code: u16, resp: ureq::Response) -> ProviderError {
    let body = resp.into_string().unwrap_or_default();
    match code {
        401 => ProviderError::Auth,
        429 => ProviderError::RateLimited {
            retry_after_secs: None,
        },
        500..=599 => ProviderError::Transient(format!("antigravity {rpc} returned HTTP {code}")),
        _ => {
            // Google's error envelope: {"error":{"status":"PERMISSION_DENIED",
            // "details":[{"reason":"SUBSCRIPTION_REQUIRED"}]}}. Keep the
            // reason codes only; the message can echo account details.
            let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let status = v["error"]["status"].as_str().unwrap_or("");
            let reasons: Vec<&str> = v["error"]["details"]
                .as_array()
                .map(|d| d.iter().filter_map(|x| x["reason"].as_str()).collect())
                .unwrap_or_default();
            ProviderError::Other(format!(
                "antigravity {rpc} returned HTTP {code} {status} {}",
                reasons.join(",")
            ))
        }
    }
}

/// Run `call` until it answers, up to [`RPC_ATTEMPTS`] times. Only transient
/// failures (a timeout, a dropped connection, a 5xx) are asked again; a 429 or
/// a rejected token is an answer.
pub(super) fn with_retries<T>(pause: Duration, mut call: impl FnMut() -> PResult<T>) -> PResult<T> {
    let mut result = call();
    for _ in 1..RPC_ATTEMPTS {
        if !matches!(result, Err(ProviderError::Transient(_))) {
            break;
        }
        std::thread::sleep(pause);
        result = call();
    }
    result
}

/// Call a read-only RPC (safe to repeat).
fn post_rpc(rpc: &str, access_token: &str, body: &Value) -> PResult<Value> {
    with_retries(RPC_RETRY_PAUSE, || post_rpc_once(rpc, access_token, body))
}

fn post_rpc_once(rpc: &str, access_token: &str, body: &Value) -> PResult<Value> {
    let base = crate::endpoints::url(crate::endpoints::Endpoint::AntigravityApi);
    let url = format!("{base}:{rpc}");
    match http_agent()
        .post(&url)
        .timeout(RPC_ATTEMPT_TIMEOUT)
        .set("Authorization", &format!("Bearer {access_token}"))
        .set("Content-Type", "application/json")
        .set("User-Agent", &user_agent())
        .set(ACCOUNT_TRACK.0, ACCOUNT_TRACK.1)
        .send_json(body.clone())
    {
        // A body cut off by the timeout is as retryable as no answer.
        Ok(r) => r
            .into_json()
            .map_err(|e| ProviderError::Transient(format!("reading antigravity {rpc}: {e}"))),
        Err(ureq::Error::Status(code, resp)) => Err(status_error(rpc, code, resp)),
        Err(e) => Err(ProviderError::Transient(e.to_string())),
    }
}

pub(super) fn load_code_assist(access_token: &str) -> PResult<Value> {
    post_rpc("loadCodeAssist", access_token, &load_code_assist_body())
}

pub(super) fn retrieve_quota_summary(access_token: &str, project: &str) -> PResult<Value> {
    post_rpc(
        "retrieveUserQuotaSummary",
        access_token,
        &json!({ "project": project }),
    )
}

/// The account's email from Google's userinfo endpoint.
pub(super) fn fetch_email(access_token: &str) -> PResult<Option<String>> {
    match http_agent()
        .get(USERINFO_URL)
        .set("Authorization", &format!("Bearer {access_token}"))
        .call()
    {
        Ok(r) => {
            let v: Value = r
                .into_json()
                .map_err(|e| ProviderError::Other(format!("parsing userinfo: {e}")))?;
            Ok(v["email"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from))
        }
        Err(ureq::Error::Status(401, _)) => Err(ProviderError::Auth),
        Err(ureq::Error::Status(code, _)) => Err(ProviderError::Other(format!(
            "userinfo returned HTTP {code}"
        ))),
        Err(e) => Err(ProviderError::Transient(e.to_string())),
    }
}

/// A Google refresh-token grant's response, reduced to what the blob stores.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Refreshed {
    pub(super) access_token: String,
    /// Google normally keeps the refresh token; present only if it rotated.
    pub(super) refresh_token: Option<String>,
    pub(super) expires_in: i64,
}

pub(super) fn parse_refresh_response(v: &Value) -> PResult<Refreshed> {
    let access_token = v["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ProviderError::Other("token response has no access_token".into()))?
        .to_string();
    Ok(Refreshed {
        access_token,
        refresh_token: v["refresh_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from),
        expires_in: v["expires_in"].as_i64().unwrap_or(3599),
    })
}

// --- OAuth clients, read from the installed agy -------------------------------

/// Google installed-app client secrets: this prefix plus 28 URL-safe chars.
const SECRET_PREFIX: &[u8] = b"GOCSPX-";
const SECRET_BODY_LEN: usize = 28;

fn is_secret_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Every distinct client-secret-shaped string in `bytes`, in order.
pub(super) fn scan_client_secrets(bytes: &[u8]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while let Some(pos) = bytes[i..]
        .windows(SECRET_PREFIX.len())
        .position(|w| w == SECRET_PREFIX)
    {
        let start = i + pos;
        let body_start = start + SECRET_PREFIX.len();
        let body_len = bytes[body_start..]
            .iter()
            .take_while(|b| is_secret_char(**b))
            .count();
        // Go packs string literals back to back, so the secret is usually
        // followed by more identifier-like bytes: take the first 28. A wrong
        // guess is harmless (the token endpoint answers invalid_client).
        if body_len >= SECRET_BODY_LEN {
            let s =
                String::from_utf8_lossy(&bytes[start..body_start + SECRET_BODY_LEN]).into_owned();
            if !out.contains(&s) {
                out.push(s);
            }
        }
        i = body_start;
    }
    out
}

/// A Google OAuth client ID: `<project number>-<32 chars>` and this suffix.
const CLIENT_ID_SUFFIX: &[u8] = b".apps.googleusercontent.com";
const CLIENT_ID_BODY_LEN: usize = 32;
const PROJECT_NUMBER_MIN: usize = 10;
const PROJECT_NUMBER_MAX: usize = 14;

/// Every distinct OAuth client ID in `bytes`, in order.
pub(super) fn scan_client_ids(bytes: &[u8]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while let Some(pos) = bytes[i..]
        .windows(CLIENT_ID_SUFFIX.len())
        .position(|w| w == CLIENT_ID_SUFFIX)
    {
        let body_end = i + pos;
        i = body_end + CLIENT_ID_SUFFIX.len();
        let Some(dash) = body_end.checked_sub(CLIENT_ID_BODY_LEN + 1) else {
            continue;
        };
        let body_ok = bytes[dash + 1..body_end]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        if bytes[dash] != b'-' || !body_ok {
            continue;
        }
        let digits = bytes[..dash]
            .iter()
            .rev()
            .take(PROJECT_NUMBER_MAX)
            .take_while(|b| b.is_ascii_digit())
            .count();
        // Digits running into the start of `bytes` may be cut short by a chunk
        // boundary; the previous chunk held that ID whole.
        if digits < PROJECT_NUMBER_MIN || digits == dash {
            continue;
        }
        let id = String::from_utf8_lossy(&bytes[dash - digits..i]).into_owned();
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// Where the `agy` binary may be: every `$PATH` entry, then `~/.local/bin`
/// (agy's installer default).
fn agy_binary_paths() -> Vec<std::path::PathBuf> {
    let name = format!("agy{}", std::env::consts::EXE_SUFFIX);
    let mut paths: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).map(|d| d.join(&name)).collect())
        .unwrap_or_default();
    for home in ["HOME", "USERPROFILE"] {
        if let Some(h) = std::env::var_os(home) {
            paths.push(std::path::Path::new(&h).join(".local/bin").join(&name));
        }
    }
    paths
}

/// The OAuth clients embedded in an agy binary. Which secret belongs to which
/// ID isn't recorded there; the token endpoint tells (`refresh_via`).
#[derive(Debug, Clone, Default)]
struct AgyClients {
    ids: Vec<String>,
    secrets: Vec<String>,
}

/// Scan a file for OAuth clients without loading it whole (agy is ~300MB).
fn scan_file(path: &std::path::Path) -> std::io::Result<AgyClients> {
    use std::io::Read;
    const CHUNK: usize = 8 << 20;
    // Longer than any ID or secret.
    const OVERLAP: usize = 128;
    fn add(to: &mut Vec<String>, found: Vec<String>) {
        for s in found {
            if !to.contains(&s) {
                to.push(s);
            }
        }
    }
    let mut f = std::fs::File::open(path)?;
    let mut out = AgyClients::default();
    let mut buf: Vec<u8> = Vec::with_capacity(CHUNK + OVERLAP);
    let mut chunk = vec![0u8; CHUNK];
    loop {
        let n = f.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        add(&mut out.secrets, scan_client_secrets(&buf));
        add(&mut out.ids, scan_client_ids(&buf));
        // Keep a tail so a match straddling two chunks is still seen whole.
        let keep = buf.len().min(OVERLAP);
        buf.drain(..buf.len() - keep);
    }
    Ok(out)
}

/// The installed `agy` binary, if any (first of `agy_binary_paths`).
pub(super) fn agy_binary() -> Option<std::path::PathBuf> {
    agy_binary_paths().into_iter().find(|p| p.is_file())
}

/// A binary's path, modification time and size: agy updates itself in place
/// while the menu-bar app keeps running, so a change means scan again.
type BinaryStamp = (std::path::PathBuf, Option<std::time::SystemTime>, u64);

/// The installed agy's OAuth clients, scanned once per agy version.
fn installed_clients() -> AgyClients {
    static CACHE: std::sync::Mutex<Option<(BinaryStamp, AgyClients)>> = std::sync::Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    for path in agy_binary_paths() {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let stamp = (path.clone(), meta.modified().ok(), meta.len());
        if let Some((seen, clients)) = cache.as_ref() {
            if *seen == stamp {
                return clients.clone();
            }
        }
        if let Ok(clients) = scan_file(&path) {
            if !clients.secrets.is_empty() {
                *cache = Some((stamp, clients.clone()));
                return clients;
            }
        }
    }
    AgyClients::default()
}

/// Client ID -> its secret, once the token endpoint has accepted the pair.
static CONFIRMED_SECRETS: std::sync::Mutex<std::collections::BTreeMap<String, String>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Secrets to try for `client_id`: its confirmed one first, then the rest.
fn secrets_for(client_id: &str, found: &[String]) -> Vec<String> {
    let mut out: Vec<String> = CONFIRMED_SECRETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(client_id)
        .cloned()
        .into_iter()
        .collect();
    for s in found {
        if !out.contains(s) {
            out.push(s.clone());
        }
    }
    out
}

/// Client secrets to try for the browser login, which uses `CLIENT_ID`.
pub(super) fn client_secrets() -> Vec<String> {
    secrets_for(CLIENT_ID, &installed_clients().secrets)
}

/// Every client a stored refresh token may belong to: the known ones, then
/// any other the installed agy carries.
pub(super) fn refresh_clients(found: &[String]) -> Vec<String> {
    let mut out: Vec<String> = KNOWN_CLIENTS.iter().map(|s| (*s).to_string()).collect();
    for id in found {
        if !out.contains(id) {
            out.push(id.clone());
        }
    }
    out
}

pub(super) enum Attempt {
    Done(PResult<Refreshed>),
    /// `invalid_client`: this secret isn't the client's; try the next one.
    WrongSecret,
    /// `unauthorized_client`: the token was issued to another client.
    WrongClient,
}

fn refresh_with(client_id: &str, refresh_token: &str, secret: &str) -> Attempt {
    let resp = http_agent().post(TOKEN_URL).send_form(&[
        ("client_id", client_id),
        ("client_secret", secret),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ]);
    Attempt::Done(match resp {
        Ok(r) => r
            .into_json::<Value>()
            .map_err(|e| ProviderError::Transient(format!("parsing token response: {e}")))
            .and_then(|v| parse_refresh_response(&v)),
        // RFC 6749 §5.2: invalid_grant (revoked / expired refresh token) is
        // terminal; Google answers it with 400. A wrong secret is 401
        // invalid_client; a token issued to another client is
        // unauthorized_client.
        Err(ureq::Error::Status(400 | 401, r)) => {
            let body = r.into_string().unwrap_or_default();
            return classify_rejection(&body);
        }
        Err(ureq::Error::Status(429, _)) => Err(ProviderError::RateLimited {
            retry_after_secs: None,
        }),
        Err(ureq::Error::Status(code, _)) => Err(ProviderError::Transient(format!(
            "Google token endpoint returned HTTP {code}"
        ))),
        Err(e) => Err(ProviderError::Transient(e.to_string())),
    })
}

/// What a 400/401 from the token endpoint means for the next attempt.
pub(super) fn classify_rejection(body: &str) -> Attempt {
    if body.contains("invalid_client") {
        Attempt::WrongSecret
    } else if body.contains("unauthorized_client") {
        Attempt::WrongClient
    } else if body.contains("invalid_grant") {
        Attempt::Done(Err(ProviderError::Auth))
    } else {
        Attempt::Done(Err(ProviderError::Other(
            "Google token endpoint rejected the refresh".into(),
        )))
    }
}

/// POST a refresh-token grant to Google's token endpoint with each OAuth client
/// a stored login may belong to, using what the installed agy carries.
pub(super) fn refresh(refresh_token: &str) -> PResult<Refreshed> {
    if refresh_token.trim().is_empty() {
        return Err(ProviderError::Auth);
    }
    let installed = installed_clients();
    refresh_via(
        &refresh_clients(&installed.ids),
        |id| secrets_for(id, &installed.secrets),
        |id, secret| {
            let attempt = refresh_with(id, refresh_token, secret);
            // `unauthorized_client` is about the token: the secret was right.
            if matches!(attempt, Attempt::WrongClient | Attempt::Done(Ok(_))) {
                CONFIRMED_SECRETS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id.to_string(), secret.to_string());
            }
            attempt
        },
    )
}

/// Find the client (and its secret) that a refresh token belongs to.
pub(super) fn refresh_via(
    client_ids: &[String],
    secrets: impl Fn(&str) -> Vec<String>,
    mut attempt: impl FnMut(&str, &str) -> Attempt,
) -> PResult<Refreshed> {
    let mut tried = false;
    let mut without_secret = false;
    'clients: for id in client_ids {
        for secret in secrets(id) {
            tried = true;
            match attempt(id, &secret) {
                Attempt::WrongSecret => continue,
                Attempt::WrongClient => continue 'clients,
                Attempt::Done(result) => return result,
            }
        }
        without_secret = true;
    }
    if !tried {
        return Err(ProviderError::Other(
            "cannot refresh Antigravity login: agy is not installed (its OAuth client secret is read from the agy binary)".into(),
        ));
    }
    if without_secret {
        // The token may belong to a client that couldn't be asked, so this
        // says nothing about the login: don't flag it for re-login.
        return Err(ProviderError::Other(
            "cannot refresh Antigravity login: no client secret in the installed agy matched"
                .into(),
        ));
    }
    // Every client was asked and none accepts this token.
    Err(ProviderError::Auth)
}

// ---------------------------------------------------------------------------
// Pure parsers
// ---------------------------------------------------------------------------

/// The quota project `loadCodeAssist` assigned this account.
pub(super) fn project_of(load: &Value) -> Option<String> {
    load["cloudaicompanionProject"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
        // Older shapes nest it as a `Project` message.
        .or_else(|| {
            load["cloudaicompanionProject"]["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
}

/// The tier id that decides the account's quota (`paidTier`, which is what
/// agy's usage screen reflects, else `currentTier`).
pub(super) fn tier_id(load: &Value) -> Option<&str> {
    load["paidTier"]["id"]
        .as_str()
        .or_else(|| load["currentTier"]["id"].as_str())
        .filter(|s| !s.is_empty())
}

pub(super) fn is_free_tier(load: &Value) -> bool {
    tier_id(load) == Some("free-tier")
}

/// The plan from `loadCodeAssist`. Free accounts still get a weekly Gemini
/// allowance, so every tier is `active`; only an account `loadCodeAssist`
/// reports no tier for at all (ineligible) is not.
/// The account's Google AI (G1) credit balance, as agy's `/credits` shows it:
/// `paidTier.availableCredits[]` entry of type `GOOGLE_ONE_AI`, whose
/// `creditAmount` proto3 JSON leaves out when it is 0. Reported as a balance
/// only: whether agy spends credits past the quota is an agy setting, so
/// credits are never treated as switched on. `None` for a zero balance
/// (Claude and Codex hide an all-zero report too).
pub(super) fn parse_credits(load: &Value) -> Option<Credits> {
    let entry = load["paidTier"]["availableCredits"]
        .as_array()?
        .iter()
        .find(|c| c["creditType"].as_str() == Some("GOOGLE_ONE_AI"))?;
    let amount = match &entry["creditAmount"] {
        Value::Null => 0,
        v => v
            .as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))?,
    };
    let credits = Credits {
        balance: Some(Money {
            amount_minor: amount,
            exponent: 0,
            unit: Money::CREDITS.to_string(),
        }),
        ..Credits::default()
    };
    credits.is_meaningful().then_some(credits)
}

/// Why `loadCodeAssist` gave the account no tier (its reason codes).
fn ineligible_reasons(load: &Value) -> Vec<&str> {
    load["ineligibleTiers"]
        .as_array()
        .map(|a| a.iter().filter_map(|t| t["reasonCode"].as_str()).collect())
        .unwrap_or_default()
}

/// Whether Google turned down the *client* (`UNSUPPORTED_CLIENT`,
/// `GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT`): usagio's request is out of date. That
/// says nothing about the account's plan.
fn client_refused(load: &Value) -> bool {
    ineligible_reasons(load)
        .iter()
        .any(|r| r.contains("CLIENT"))
}

/// What to report when `loadCodeAssist` names no project.
pub(super) fn no_project_error(load: &Value) -> ProviderError {
    let reasons = ineligible_reasons(load).join(",");
    ProviderError::Other(if client_refused(load) {
        format!("Google refused usagio's Antigravity request ({reasons}); usagio needs an update")
    } else if reasons.is_empty() {
        "Antigravity has no Code Assist project for this account; run `agy` once".into()
    } else {
        format!("Antigravity is not available for this account ({reasons})")
    })
}

pub(super) fn parse_plan(load: &Value) -> Option<PlanStatus> {
    let Some(id) = tier_id(load) else {
        // An ineligible account: no tier, a reason code instead. A refused
        // client leaves the plan unknown, never lapsed.
        return load["ineligibleTiers"]
            .as_array()
            .filter(|a| !a.is_empty() && !client_refused(load))
            .map(|_| PlanStatus {
                label: None,
                active: false,
            });
    };
    let lower = id.to_ascii_lowercase();
    let label = if lower == "free-tier" {
        "Free".to_string()
    } else if lower.contains("ultra") {
        "Ultra".to_string()
    } else if lower.contains("pro") {
        "Pro".to_string()
    } else if lower.contains("plus") {
        "Plus".to_string()
    } else {
        load["paidTier"]["name"]
            .as_str()
            .or_else(|| load["currentTier"]["name"].as_str())
            .unwrap_or(id)
            .to_string()
    };
    Some(PlanStatus {
        label: Some(label),
        active: true,
    })
}

/// Which of usagio's fixed windows a bucket's `window` value is.
fn window_kind(window: &str) -> Option<&'static str> {
    match window.to_ascii_lowercase().as_str() {
        "5h" | "five_hour" | "five-hour" | "5_hour" | "session" => Some("session"),
        "weekly" | "week" | "7d" | "seven_day" => Some("weekly"),
        _ => None,
    }
}

fn short_window_label(window: &str) -> String {
    match window_kind(window) {
        Some("session") => "5h".to_string(),
        Some("weekly") => "7d".to_string(),
        _ => window.to_string(),
    }
}

/// One parsed bucket, before it is placed as a fixed window or a scoped one.
#[derive(Debug, Clone, PartialEq)]
struct Bucket {
    id: String,
    window: String,
    utilization: Option<f64>,
    resets_at: Option<DateTime<Utc>>,
}

fn parse_bucket(b: &Value) -> Option<Bucket> {
    if b["disabled"].as_bool() == Some(true) {
        return None;
    }
    let window = b["window"].as_str().unwrap_or("").to_string();
    let id = b["bucketId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("bucket-{window}"));
    // Utilization is what's used: (1 - remaining) * 100. `remainingAmount`
    // alone has no denominator, so it yields no percentage.
    let utilization = b["remainingFraction"]
        .as_f64()
        .map(|r| ((1.0 - r.clamp(0.0, 1.0)) * 100.0).clamp(0.0, 100.0));
    let resets_at = b["resetTime"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc));
    Some(Bucket {
        id,
        window,
        utilization,
        resets_at,
    })
}

/// The index of the group that drives the fixed session/weekly windows: the
/// Gemini group (agy's default models). There is no fallback: every plan agy
/// serves has a Gemini group, so a summary without one means the backend did
/// not recognise the client, and promoting another group (an untouched
/// "Claude and GPT models" reads 0%) would pass that off as unused quota.
/// With no primary group the fixed windows stay unknown.
fn primary_group(groups: &[Value]) -> Option<usize> {
    let is_gemini = |g: &Value| {
        g["displayName"]
            .as_str()
            .is_some_and(|n| n.to_ascii_lowercase().contains("gemini"))
            || g["buckets"].as_array().is_some_and(|bs| {
                bs.iter().any(|b| {
                    b["bucketId"]
                        .as_str()
                        .is_some_and(|id| id.starts_with("gemini"))
                })
            })
    };
    groups.iter().position(is_gemini)
}

/// The quota summary as usagio windows.
///
/// The primary (Gemini) group's `5h` bucket becomes the `session` window and
/// its `weekly` bucket the `weekly` window — the pair the core's lock and
/// auto-switch logic reads. Every other group's buckets (e.g. "Claude and
/// GPT models" on paid plans) become `scoped_limits`, labelled with the group.
///
/// `free_tier`: free accounts are sent groups their plan can't use (the
/// third-party model group comes back full, with its models disabled); agy's
/// own usage screen hides them, so only the primary group is kept.
pub(super) fn parse_quota_summary(
    body: &Value,
    free_tier: bool,
) -> (Vec<UsageWindow>, ReportedUsage) {
    let groups: Vec<Value> = body["groups"].as_array().cloned().unwrap_or_default();
    let primary = primary_group(&groups);
    let mut windows: Vec<UsageWindow> = Vec::new();
    let mut scoped: Vec<UsageWindow> = Vec::new();
    // bucketId -> the key a reset grant reports it as clearing, plus its pct.
    let mut clear_keys: Vec<(String, String, Option<f64>)> = Vec::new();

    for (gi, g) in groups.iter().enumerate() {
        let is_primary = Some(gi) == primary;
        if free_tier && !is_primary {
            continue;
        }
        let group_name = g["displayName"].as_str().unwrap_or("Models");
        for b in g["buckets"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let Some(bucket) = parse_bucket(b) else {
                continue;
            };
            let kind = window_kind(&bucket.window);
            match (is_primary, kind) {
                (true, Some(id)) if !windows.iter().any(|w| w.id == id) => {
                    windows.push(UsageWindow {
                        id: id.to_string(),
                        label: short_window_label(&bucket.window),
                        utilization: bucket.utilization,
                        resets_at: bucket.resets_at,
                    });
                    let key = if id == "session" {
                        SESSION_LIMIT_KEY
                    } else {
                        WEEKLY_LIMIT_KEY
                    };
                    clear_keys.push((bucket.id.clone(), key.to_string(), bucket.utilization));
                }
                _ => {
                    scoped.push(UsageWindow {
                        id: bucket.id.clone(),
                        label: format!("{group_name} {}", short_window_label(&bucket.window)),
                        utilization: bucket.utilization,
                        resets_at: bucket.resets_at,
                    });
                    clear_keys.push((bucket.id.clone(), bucket.id.clone(), bucket.utilization));
                }
            }
        }
    }
    // Fixed windows in session, weekly order.
    windows.sort_by_key(|w| w.id != "session");

    let reset_grants = parse_banked_resets(body, &clear_keys);
    (
        windows,
        ReportedUsage {
            scoped_limits: scoped,
            reset_grants,
            ..ReportedUsage::default()
        },
    )
}

/// `bankedResets` as reset grants (read-only: usagio never claims them).
fn parse_banked_resets(
    body: &Value,
    clear_keys: &[(String, String, Option<f64>)],
) -> Vec<ResetGrant> {
    let Some(resets) = body["bankedResets"].as_array() else {
        return Vec::new();
    };
    resets
        .iter()
        .filter_map(|r| {
            let id = r["resetId"].as_str().filter(|s| !s.is_empty())?;
            // proto3 JSON drops a zero count, but a listed reset with no count
            // is still one reset; an explicit 0 is spent.
            let resets_left = match &r["remainingCount"] {
                Value::Null => 1,
                v => v
                    .as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or(0),
            };
            let clears = r["bucketIds"]
                .as_array()
                .map(|ids| {
                    ids.iter()
                        .filter_map(Value::as_str)
                        .map(|bid| match clear_keys.iter().find(|(b, _, _)| b == bid) {
                            Some((_, key, pct)) => ClearedLimit {
                                key: key.clone(),
                                pct: *pct,
                            },
                            None => ClearedLimit {
                                key: bid.to_string(),
                                pct: None,
                            },
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(ResetGrant {
                id: format!("antigravity-{id}-{resets_left}"),
                label: r["displayLabel"]
                    .as_str()
                    .unwrap_or("Antigravity quota reset")
                    .to_string(),
                resets_left,
                usable_now: r["claimable"].as_bool().unwrap_or(false),
                expires_at: r["expireTime"]
                    .as_str()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|d| d.with_timezone(&Utc)),
                clears,
            })
        })
        .collect()
}

/// Quota-summary fields usagio doesn't read yet, logged when they carry data.
pub(super) const WATCHED_FIELDS: &[&str] = &["buckets", "modelAvailabilities", "bankedResets"];

/// Fetch the account's usage: `loadCodeAssist` (plan + project), then
/// `retrieveUserQuotaSummary`.
pub(super) fn fetch_usage(access_token: &str) -> PResult<UsageSnapshot> {
    let load = load_code_assist(access_token)?;
    let plan = parse_plan(&load);
    let project = project_of(&load).ok_or_else(|| no_project_error(&load))?;
    let body = retrieve_quota_summary(access_token, &project)?;
    crate::providers::log_watched_fields("antigravity", &body, WATCHED_FIELDS);
    let (windows, mut reported) = parse_quota_summary(&body, is_free_tier(&load));
    reported.credits = parse_credits(&load);
    if windows.is_empty() {
        let groups: Vec<&str> = body["groups"]
            .as_array()
            .map(|gs| {
                gs.iter()
                    .filter_map(|g| g["displayName"].as_str())
                    .collect()
            })
            .unwrap_or_default();
        crate::logging::log(&format!(
            "antigravity quota summary has no Gemini group (groups: {groups:?}); \
             session/weekly left unknown"
        ));
    }
    Ok(UsageSnapshot {
        windows,
        fetched_at: Utc::now(),
        plan,
        reported,
    })
}
