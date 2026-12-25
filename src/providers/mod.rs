//! Provider registry.
//!
//! `init()` populates a process-wide `Vec<Box<dyn Provider>>` — one entry per
//! feature-gated per-provider module. Callers reach providers through
//! `all()` (iteration order = registration order) or `get(slug)` (lookup by
//! `Provider::provider_id`).
//!
//! Every provider module below is now present. Each `#[cfg(feature = "<slug>")]`
//! gate maps to a slug listed in `Cargo.toml`'s `[features]` table. With zero
//! features enabled this file still compiles: `init` registers an empty vector.

// `providers::state` (a v2-schema scaffold) was superseded by
// `crate::store::State`'s in-place `providers` HashMap. Deleted to keep the
// codebase honest about which schema actually persists.
pub(crate) mod trait_def;
pub(crate) use trait_def::*;

use std::sync::OnceLock;

// Per-provider modules. Each declaration is gated on its Cargo feature so
// downstream builds can compile a subset. The Cargo `[features]` table lists
// every slug used below.
#[cfg(feature = "amazon-q")]
mod amazon_q;
#[cfg(feature = "antigravity")]
pub(crate) mod antigravity;
#[cfg(feature = "claude")]
pub(crate) mod claude;
#[cfg(feature = "cline")]
mod cline;
#[cfg(feature = "codex")]
pub(crate) mod codex;
#[cfg(feature = "copilot-cli")]
mod copilot_cli;
#[cfg(feature = "cursor-agent")]
mod cursor_agent;
#[cfg(feature = "deepseek")]
mod deepseek;
#[cfg(feature = "fireworks")]
mod fireworks;
#[cfg(feature = "gemini-cli")]
mod gemini_cli;
#[cfg(feature = "grok")]
mod grok;
#[cfg(feature = "kimi")]
mod kimi;
#[cfg(feature = "opencode")]
pub(crate) mod opencode;
#[cfg(feature = "openrouter")]
mod openrouter;
#[cfg(feature = "qwen-code")]
mod qwen_code;
#[cfg(feature = "synthetic")]
mod synthetic;
#[cfg(feature = "vertex-ai")]
mod vertex_ai;
#[cfg(feature = "zai")]
mod zai;

static REGISTRY: OnceLock<Vec<Box<dyn Provider>>> = OnceLock::new();

/// Build the registry. Called once from `main` and once from `menubar::run`
/// (idempotent — the second `set` returns `Err` and is discarded).
pub(crate) fn init() {
    let _ = REGISTRY.set(build());
}

/// Whether a token endpoint's error body turns down the *client* (its ID, or
/// the request itself) rather than the login. Vendors answer both with 400/401,
/// but only a rejected login needs a new sign-in: a refused client means
/// usagio's own request is out of date, and flagging on it would ask for a new
/// sign-in on every account usagio refreshes. Seen live 2026-12-23 with an
/// unknown client ID:
/// Claude `{"error":{"type":"invalid_request_error","message":"Client with id
/// … not found"}}`, Codex `{"error":{"code":"invalid_client",…}}`.
///
/// Anything unrecognised is not a refused client, so a dead login is still
/// flagged.
pub(crate) fn oauth_client_refused(body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let error = &v["error"];
    let codes: Vec<&str> = [error, &error["code"], &error["type"]]
        .into_iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    // RFC 6749 §5.2: the grant itself was rejected, whatever the text says.
    if codes.contains(&"invalid_grant") {
        return false;
    }
    let refused = [
        "invalid_client",
        "unauthorized_client",
        "unsupported_grant_type",
    ];
    codes.iter().any(|c| refused.contains(c))
        || error["message"]
            .as_str()
            .or_else(|| v["error_description"].as_str())
            .is_some_and(|m| m.to_ascii_lowercase().starts_with("client "))
}

/// All registered providers in registration order.
///
/// If `init` has not been called yet (e.g. from a unit test that only exercises
/// a pure helper), this lazily populates the registry with the production build
/// so callers never see a panic. Production code paths still `init()` up-front
/// during process start; the lazy path is a safety net.
pub(crate) fn all() -> &'static [Box<dyn Provider>] {
    if REGISTRY.get().is_none() {
        let _ = REGISTRY.set(build());
    }
    REGISTRY.get().map(|v| v.as_slice()).unwrap_or(&[])
}

/// Look up a provider by its `provider_id` slug. Returns `None` if the slug is
/// not registered (either because the feature is disabled or because a caller
/// passed an unknown slug — the caller decides how to treat that).
pub(crate) fn get(id: &str) -> Option<&'static dyn Provider> {
    all().iter().map(|b| &**b).find(|p| p.provider_id() == id)
}

/// Test-only entry point: seed the same `OnceLock` with a fixture set. Safe
/// to call multiple times per process, but only the first call wins (matches
/// production semantics).
#[cfg(test)]
#[allow(dead_code)] // reserved for cross-file provider fixture tests
fn init_for_test(v: Vec<Box<dyn Provider>>) {
    let _ = REGISTRY.set(v);
}

// One `#[cfg(feature = "<slug>")] v.push(<slug>::new());` per provider. The
// `vec![]` macro can't express these per-element feature gates, so the
// `vec_init_then_push` lint is intentionally allowed here.
#[allow(clippy::vec_init_then_push)]
fn build() -> Vec<Box<dyn Provider>> {
    #[allow(unused_mut)]
    let mut v: Vec<Box<dyn Provider>> = Vec::new();

    #[cfg(feature = "claude")]
    v.push(claude::new());
    #[cfg(feature = "codex")]
    v.push(codex::new());
    #[cfg(feature = "opencode")]
    v.push(opencode::new());
    #[cfg(feature = "gemini-cli")]
    v.push(gemini_cli::new());
    #[cfg(feature = "qwen-code")]
    v.push(qwen_code::new());
    #[cfg(feature = "copilot-cli")]
    v.push(copilot_cli::new());
    #[cfg(feature = "cursor-agent")]
    v.push(cursor_agent::new());
    #[cfg(feature = "amazon-q")]
    v.push(amazon_q::new());
    #[cfg(feature = "cline")]
    v.push(cline::new());
    #[cfg(feature = "grok")]
    v.push(grok::new());
    #[cfg(feature = "kimi")]
    v.push(kimi::new());
    #[cfg(feature = "openrouter")]
    v.push(openrouter::new());
    #[cfg(feature = "deepseek")]
    v.push(deepseek::new());
    #[cfg(feature = "zai")]
    v.push(zai::new());
    #[cfg(feature = "fireworks")]
    v.push(fireworks::new());
    #[cfg(feature = "synthetic")]
    v.push(synthetic::new());
    #[cfg(feature = "vertex-ai")]
    v.push(vertex_ai::new());
    #[cfg(feature = "antigravity")]
    v.push(antigravity::new());

    v
}

/// The non-null values among `paths` (dotted, e.g. `seven_day.locked_reason`)
/// in a provider response, as `path=json`. `false` and `0` count as empty: the
/// point is to catch a field that starts carrying real data.
fn watched_values(body: &serde_json::Value, paths: &[&str]) -> Vec<String> {
    paths
        .iter()
        .filter_map(|path| {
            let v = path.split('.').try_fold(body, |v, k| v.get(k))?;
            if is_blank(v) {
                return None;
            }
            let mut json = v.to_string();
            if json.chars().count() > 300 {
                json = json.chars().take(300).chain(['…']).collect();
            }
            Some(format!("{path}={json}"))
        })
        .collect()
}

/// Null, `false`, `0`, `[]`, or an object of nothing but those.
fn is_blank(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null | serde_json::Value::Bool(false) => true,
        serde_json::Value::Number(n) => n.as_f64() == Some(0.0),
        serde_json::Value::Array(a) => a.is_empty(),
        serde_json::Value::Object(o) => o.values().all(is_blank),
        _ => false,
    }
}

/// Log the first appearance of each value of fields usagio doesn't use yet
/// (`api-watch: claude seven_day.locked_reason="…"`), so whether they're worth
/// using can be decided from real data. Each distinct value is logged once per
/// process, not every poll.
fn log_watched_fields(provider: &str, body: &serde_json::Value, paths: &[&str]) {
    use std::collections::HashSet;
    use std::sync::Mutex;
    static SEEN: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let found = watched_values(body, paths);
    if found.is_empty() {
        return;
    }
    let Ok(mut seen) = SEEN.lock() else {
        return;
    };
    let seen = seen.get_or_insert_with(HashSet::new);
    for f in found {
        let key = format!("{provider} {f}");
        if seen.len() < 1000 && seen.insert(key.clone()) {
            crate::logging::log(&format!("api-watch: {key}"));
        }
    }
}

/// A real provider slug for core tests' fixtures. Core code never names a
/// provider.
#[cfg(test)]
pub(crate) const CLAUDE_SLUG: &str = "claude";

/// Owner rule: every account-switching provider has the same user-facing
/// features as Claude and Codex. A gap fails here, not in a user's hands.
#[cfg(test)]
mod parity_tests {
    use super::*;

    #[test]
    fn every_switching_provider_has_full_parity() {
        let switching: Vec<_> = all()
            .iter()
            .filter(|p| p.capabilities().supports_switching)
            .collect();
        assert!(!switching.is_empty());
        for p in switching {
            let id = p.provider_id();
            let caps = p.capabilities();
            let gaps: Vec<&str> = [
                ("usage", caps.supports_usage && p.usage_source().is_some()),
                (
                    "launch (start/continue)",
                    caps.supports_launch && p.launcher().is_some(),
                ),
                ("remove", caps.supports_remove),
                ("email capture", caps.supports_email_capture),
                ("capture", p.login_capture().is_some()),
                ("browser login/renew", p.login_flow().is_some()),
                ("token refresh", p.token_lifecycle().is_some()),
                ("switch", p.active_slot().is_some()),
                ("credential sync", p.credential_sync().is_some()),
                ("context audit", p.context_source().is_some()),
                ("menu icon", p.icon_png16().is_some()),
            ]
            .into_iter()
            .filter(|(_, ok)| !ok)
            .map(|(name, _)| name)
            .collect();
            assert!(gaps.is_empty(), "{id} lacks parity: {gaps:?}");
        }
    }
}

#[cfg(test)]
mod watch_tests {
    use super::watched_values;

    #[test]
    fn watched_values_reports_only_real_data() {
        let body = serde_json::json!({
            "seven_day": { "locked_reason": "weekly_cap", "limit_dollars": null },
            "pace": null,
            "spend_control": { "reached": false, "individual_limit": null },
            "additional_rate_limits": [],
            "code_review_rate_limit": { "used_percent": 12 },
        });
        let got = watched_values(
            &body,
            &[
                "seven_day.locked_reason",
                "seven_day.limit_dollars",
                "pace",
                "spend_control",
                "spend_control.reached",
                "additional_rate_limits",
                "code_review_rate_limit",
                "missing.path",
            ],
        );
        assert_eq!(
            got,
            [
                "seven_day.locked_reason=\"weekly_cap\"",
                "code_review_rate_limit={\"used_percent\":12}",
            ]
        );
    }
}
