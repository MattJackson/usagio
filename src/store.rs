//! Persistent, owner-only token store for all captured accounts.
//!
//! Every provider's accounts live in `State::providers[slug]`, keyed by the
//! provider's own account identifier. Each account keeps the *exact*
//! credential blob captured from the vendor CLI's login, so writing it back on
//! a switch always produces a login the vendor CLI accepts. The access/refresh
//! tokens are also mirrored as plain fields for API calls, and patched back
//! into the blob (by the provider's `TokenLifecycle`) whenever we refresh.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Per-thread config-dir override (used by tests to redirect state.json into a
// tempdir without racing against sibling threads mutating the process HOME).
// ---------------------------------------------------------------------------

thread_local! {
    /// Thread-local override for the "$HOME" root that `config_dir()` uses.
    /// When `Some(p)`, every `config_dir()` call on THIS thread resolves to
    /// `p/.config/<APP_SLUG>` instead of consulting the platform Paths
    /// backend (which would otherwise read the process-wide `HOME`).
    ///
    /// Two properties matter:
    ///
    /// 1. **Thread-local** — so parallel tests can hold different overrides
    ///    without racing each other or the process's real `HOME`.
    /// 2. **Explicit** — every unit test MUST install one (`ScopedConfigDir`
    ///    in-crate, or `TestConfigDir` in `tests/common/mod.rs`). When
    ///    compiled with `cfg(test)`, `config_dir()` panics if no override
    ///    is set, so a stray test that forgets the guard can never write
    ///    to the developer's real `~/.config/usagio/state.json`.
    static HOME_OVERRIDE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Current thread's `HOME_OVERRIDE`, or `None` if unset.
pub(crate) fn home_override() -> Option<PathBuf> {
    HOME_OVERRIDE.with(|c| c.borrow().clone())
}

/// Install (or clear) the current thread's `HOME_OVERRIDE`. Public within the
/// crate so tests in any module can build their own guard on top of it —
/// `ScopedConfigDir` (in `store_tests`) is currently the only caller, but
/// keeping the helper `pub(crate)` avoids a new caller having to duplicate
/// the thread-local API on top of it.
pub(crate) fn set_home_override(p: Option<PathBuf>) {
    HOME_OVERRIDE.with(|c| *c.borrow_mut() = p);
}

/// Spawn a worker thread that resolves the config dir the way the calling
/// thread does. In the app no thread has an override, so this is a plain
/// spawn; a unit test's thread-scoped config dir (`ScopedConfigDir`) is
/// carried to the worker, so the worker's state and log writes land in the
/// test's tempdir too, never the real one.
pub(crate) fn spawn_in_config_scope(f: impl FnOnce() + Send + 'static) {
    let home = home_override();
    std::thread::spawn(move || {
        set_home_override(home);
        f();
    });
}

/// The last usage snapshot fetched for an account. Written only by the
/// scheduler's poll; read (never fetched) by `list`, `switch`, and the menu bar
/// so ad-hoc commands never hit the usage API (and never trigger HTTP 429).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct CachedUsage {
    #[serde(default)]
    pub(crate) session_pct: Option<f64>,
    #[serde(default)]
    pub(crate) weekly_pct: Option<f64>,
    #[serde(default)]
    pub(crate) session_reset: Option<String>,
    #[serde(default)]
    pub(crate) weekly_reset: Option<String>,
    /// Unix epoch seconds when this snapshot was fetched.
    pub(crate) fetched_at: i64,
    /// Credits / breakdown / scoped limits the provider reported with this
    /// snapshot. Absent in state written before these existed (defaults to
    /// empty) and omitted from state.json when there's nothing to keep.
    #[serde(
        default,
        skip_serializing_if = "crate::providers::trait_def::ReportedUsage::is_empty"
    )]
    pub(crate) reported: crate::providers::trait_def::ReportedUsage,
}

/// One captured account, for any provider (`State::providers[slug]`).
/// `secret_blob` is the provider's *entire* credential blob verbatim (Claude's
/// keychain JSON, Codex's `auth.json`, …), so writing it back via
/// `ActiveSlot::write_active_account` reproduces exactly what a real login
/// would have produced. `access_token`/`refresh_token`/`expires_at` mirror the
/// blob's tokens for refresh math.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProviderAccount {
    /// The provider's own identifier for this account (email, or a UUID/hash
    /// fallback — see `Provider::account_identifier`). Codex qualifies the
    /// email with the ChatGPT workspace: `email#account_id`.
    pub(crate) key: String,
    /// Verbatim provider credential blob.
    pub(crate) secret_blob: String,
    pub(crate) access_token: String,
    #[serde(default)]
    pub(crate) refresh_token: String,
    /// Unix epoch SECONDS when the access token expires.
    #[serde(default)]
    pub(crate) expires_at: i64,
    #[serde(default)]
    pub(crate) identity_email: Option<String>,
    #[serde(default)]
    pub(crate) identity_uuid: Option<String>,
    #[serde(default)]
    pub(crate) identity_display_name: Option<String>,
    /// Provider-specific identity the vendor CLI keeps beside the credential
    /// (Claude: `{"oauthAccount", "userID"}` from `~/.claude.json`).
    #[serde(default)]
    pub(crate) identity_native_blob: serde_json::Value,
    #[serde(default)]
    pub(crate) cached_usage: Option<CachedUsage>,
    #[serde(default)]
    pub(crate) notif_state: crate::notifications::NotifState,
    /// The provider permanently rejected the refresh grant (invalid_grant):
    /// the menu shows a re-login row, auto-swap skips the account, and the
    /// poller stops refreshing it. Cleared by any successful token write.
    #[serde(default)]
    pub(crate) needs_relogin: bool,
    /// The subscription has lapsed (usage answers 403/429 and the plan check
    /// shows no paid plan): no usage requests, a slow plan re-check instead,
    /// "no subscription" in the menu, never an auto-swap target.
    #[serde(default)]
    pub(crate) no_subscription: bool,
    /// Last plan label the provider reported ("Max 20x", "Plus", …).
    #[serde(default)]
    pub(crate) plan: Option<String>,
    /// Fingerprint of the refresh token whose renewal could not be written to
    /// the vendor's live slot. While it matches the stored refresh token the
    /// active-account adoption rewrites the slot instead of adopting it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) live_write_pending: Option<String>,
    /// Earliest unix second for the next background identity/plan refresh
    /// (`IdentityRefresh::fetch_identity`); persisted so restarts and
    /// concurrent pollers respect the throttle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) identity_refresh_after: Option<i64>,
}

impl ProviderAccount {
    /// A fresh account from a capture or login.
    pub(crate) fn from_captured(
        key: String,
        captured: crate::providers::trait_def::CapturedAccount,
    ) -> ProviderAccount {
        ProviderAccount {
            key,
            secret_blob: captured.secret_blob,
            access_token: captured.tokens.access,
            refresh_token: captured.tokens.refresh.unwrap_or_default(),
            expires_at: chrono::Utc::now()
                .timestamp()
                .saturating_add(captured.tokens.expires_in_secs),
            identity_email: captured.identity.email,
            identity_uuid: captured.identity.uuid,
            identity_display_name: captured.identity.display_name,
            identity_native_blob: captured.identity.native_blob,
            cached_usage: None,
            notif_state: Default::default(),
            needs_relogin: false,
            no_subscription: false,
            plan: None,
            live_write_pending: None,
            identity_refresh_after: None,
        }
    }

    /// Rebuild the `IdentitySnapshot` this account was captured with, for
    /// callers that need to hand it back to `ActiveSlot::write_active_account`.
    pub(crate) fn identity_snapshot(&self) -> crate::providers::trait_def::IdentitySnapshot {
        crate::providers::trait_def::IdentitySnapshot {
            email: self.identity_email.clone(),
            uuid: self.identity_uuid.clone(),
            display_name: self.identity_display_name.clone(),
            native_blob: self.identity_native_blob.clone(),
        }
    }

    /// Apply an identity refresh: the new identity, plus the plan and
    /// subscription state when the provider reported them. Returns whether
    /// the subscription state flipped.
    pub(crate) fn apply_identity_update(
        &mut self,
        update: &crate::providers::trait_def::IdentityUpdate,
    ) -> bool {
        self.identity_email = update.identity.email.clone().or(self.identity_email.take());
        self.identity_uuid = update.identity.uuid.clone().or(self.identity_uuid.take());
        self.identity_display_name = update
            .identity
            .display_name
            .clone()
            .or(self.identity_display_name.take());
        if !update.identity.native_blob.is_null() {
            self.identity_native_blob = update.identity.native_blob.clone();
        }
        let flipped = update
            .subscription_active
            .is_some_and(|active| self.no_subscription == active);
        if let Some(active) = update.subscription_active {
            self.no_subscription = !active;
        }
        if update.plan.is_some() {
            self.plan = update.plan.clone();
        }
        flipped
    }
}
/// `State::resolve` found several accounts for a prefix (typed, so callers
/// never match on message text).
#[derive(Debug)]
struct AmbiguousSelector(pub(crate) String);

impl std::fmt::Display for AmbiguousSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AmbiguousSelector {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PendingSwitch {
    pub(crate) key: String,
    pub(crate) manual: bool,
    pub(crate) from: Option<String>,
    #[serde(default)]
    pub(crate) drain_token: Option<String>,
    /// Credential publication completed; retries must verify/start the client,
    /// not drain the replacement instance or overwrite a rotated credential.
    #[serde(default)]
    pub(crate) credentials_written: bool,
    /// A renewed active login waits here until the old client has drained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) renewed_account: Option<ProviderAccount>,
    /// This queued "switch" is a login renewal of the already-active account:
    /// its commit must leave the user's pick/hold alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) renewal: bool,
    #[serde(default)]
    pub(crate) leave_latch: Option<(
        crate::autoswap::memory::LatchKind,
        crate::autoswap::memory::Latch,
    )>,
}

/// One provider's multi-account slot: every captured account plus which one
/// is currently written to the vendor CLI's active credential slot.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct ProviderAccounts {
    /// Explicit selection waiting for a safe client handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending_switch: Option<PendingSwitch>,
    #[serde(default)]
    pub(crate) accounts: Vec<ProviderAccount>,
    /// Key of the account currently written to this provider's active
    /// credential slot, if known.
    #[serde(default)]
    pub(crate) active: Option<String>,
    /// Raw `accounts` entries that failed to deserialize at load. Kept
    /// verbatim and written back so a single malformed entry is never
    /// silently erased by the next save (and the overwrite guard counts them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) unparsed_accounts: Vec<serde_json::Value>,
    /// Sign-in window store an account was added with ("Sign in to a new
    /// account…"), keyed by lowercased account key, so its renewals reopen
    /// that session (see `login::new_store_key`).
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) login_stores: std::collections::HashMap<String, String>,
}

impl ProviderAccounts {
    /// The sign-in store `key` was added with, if remembered.
    pub(crate) fn login_store(&self, key: &str) -> Option<&str> {
        self.login_stores
            .get(&key.to_lowercase())
            .map(String::as_str)
    }
}

/// Parse one `providers.<slug>` value. Fast path is a whole-struct parse; when
/// that fails, fall back to per-field / per-account parsing so one bad account
/// entry only costs that entry (kept raw in `unparsed_accounts`), not the
/// provider's whole slot. Every skipped piece is logged.
fn parse_provider_accounts(slug: &str, val: &serde_json::Value) -> Option<ProviderAccounts> {
    let mut pa = parse_provider_accounts_raw(slug, val)?;
    pa.promote_unparsed(slug);
    Some(pa)
}

fn parse_provider_accounts_raw(slug: &str, val: &serde_json::Value) -> Option<ProviderAccounts> {
    let whole_err = match serde_json::from_value::<ProviderAccounts>(val.clone()) {
        Ok(pa) => return Some(pa),
        Err(e) => e,
    };
    let Some(obj) = val.as_object() else {
        crate::logging::log(&format!(
            "warn: providers.{slug} in state.json is not an object, ignoring it: {whole_err}"
        ));
        return None;
    };
    let mut pa = ProviderAccounts::default();
    if let Some(ps) = obj.get("pending_switch").filter(|x| !x.is_null()) {
        match serde_json::from_value(ps.clone()) {
            Ok(p) => pa.pending_switch = Some(p),
            Err(e) => crate::logging::log(&format!(
                "warn: failed to parse providers.{slug}.pending_switch, dropping it: {e}"
            )),
        }
    }
    pa.active = obj.get("active").and_then(|x| x.as_str()).map(String::from);
    if let Some(stores) = obj.get("login_stores") {
        match serde_json::from_value(stores.clone()) {
            Ok(m) => pa.login_stores = m,
            Err(e) => crate::logging::log(&format!(
                "warn: failed to parse providers.{slug}.login_stores, dropping it: {e}"
            )),
        }
    }
    for (field, is_raw) in [("accounts", false), ("unparsed_accounts", true)] {
        let Some(arr) = obj.get(field).and_then(|x| x.as_array()) else {
            continue;
        };
        for (i, entry) in arr.iter().enumerate() {
            if is_raw {
                pa.unparsed_accounts.push(entry.clone());
                continue;
            }
            match serde_json::from_value::<ProviderAccount>(entry.clone()) {
                Ok(a) => pa.accounts.push(a),
                Err(e) => {
                    crate::logging::log(&format!(
                        "warn: failed to parse providers.{slug}.accounts[{i}] in state.json \
                         ({e}); keeping the raw entry untouched, the account is unusable until \
                         the entry is repaired"
                    ));
                    pa.unparsed_accounts.push(entry.clone());
                }
            }
        }
    }
    Some(pa)
}

/// Lowercased `(slug, key)` of every provider account held in memory,
/// including raw `unparsed_accounts` entries.
fn provider_keys_in_state(state: &State) -> HashSet<(String, String)> {
    let mut out = HashSet::new();
    for (slug, pa) in &state.providers {
        for a in &pa.accounts {
            out.insert((slug.to_lowercase(), a.key.to_lowercase()));
        }
        for e in &pa.unparsed_accounts {
            if let Some(k) = e.get("key").and_then(|x| x.as_str()) {
                out.insert((slug.to_lowercase(), k.to_lowercase()));
            }
        }
    }
    out
}

/// Lowercased `(slug, key)` of every provider account recorded in the raw
/// `state.json` value, including entries that no longer deserialize.
fn raw_provider_account_keys(v: &serde_json::Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(providers) = v.get("providers").and_then(|p| p.as_object()) else {
        return out;
    };
    for (slug, pv) in providers {
        for field in ["accounts", "unparsed_accounts"] {
            let Some(arr) = pv.get(field).and_then(|x| x.as_array()) else {
                continue;
            };
            for entry in arr {
                if let Some(k) = entry.get("key").and_then(|x| x.as_str()) {
                    out.push((slug.to_lowercase(), k.to_lowercase()));
                }
            }
        }
    }
    out
}

impl ProviderAccounts {
    /// Re-attempt every preserved raw entry: those that now parse (hand
    /// repaired, or written by a newer build) become real accounts unless that
    /// key is already present; the rest stay raw.
    fn promote_unparsed(&mut self, slug: &str) {
        if self.unparsed_accounts.is_empty() {
            return;
        }
        let raw = std::mem::take(&mut self.unparsed_accounts);
        for entry in raw {
            match serde_json::from_value::<ProviderAccount>(entry.clone()) {
                Ok(a) => {
                    if self.find(&a.key).is_none() {
                        crate::logging::log(&format!(
                            "providers.{slug}: preserved entry {} now parses; restored",
                            a.key
                        ));
                        self.accounts.push(a);
                    }
                }
                Err(_) => self.unparsed_accounts.push(entry),
            }
        }
    }

    /// Drop any preserved raw entry whose `key` matches `key`.
    fn drop_unparsed(&mut self, key: &str) -> bool {
        let before = self.unparsed_accounts.len();
        self.unparsed_accounts.retain(|e| {
            !e.get("key")
                .and_then(|k| k.as_str())
                .is_some_and(|k| k.eq_ignore_ascii_case(key))
        });
        self.unparsed_accounts.len() != before
    }

    pub(crate) fn find(&self, key: &str) -> Option<&ProviderAccount> {
        self.accounts
            .iter()
            .find(|a| a.key.eq_ignore_ascii_case(key))
    }

    pub(crate) fn find_mut(&mut self, key: &str) -> Option<&mut ProviderAccount> {
        self.accounts
            .iter_mut()
            .find(|a| a.key.eq_ignore_ascii_case(key))
    }

    pub(crate) fn upsert(&mut self, acct: ProviderAccount) {
        // A fresh capture supersedes a stale unparseable copy of the same key.
        self.drop_unparsed(&acct.key);
        if let Some(existing) = self.find_mut(&acct.key) {
            *existing = acct;
        } else {
            self.accounts.push(acct);
        }
    }
}

/// Current on-disk `state.json` schema version.
///
/// - v1: one provider's accounts in top-level `accounts`/`active`.
/// - v2: added `providers.<slug>` for every other provider.
/// - v3: every provider lives in `providers.<slug>`; nothing else holds
///   accounts. `State::from_value` adopts a v1/v2 file's top-level accounts
///   through `Provider::adopt_legacy_state` (one-way: the next save writes v3
///   only; rolling backups keep the old file).
const STATE_SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct State {
    /// Schema version this in-memory `State` represents. Always
    /// [`STATE_SCHEMA_VERSION`] once loaded via `State::load`/`from_value`.
    #[serde(default)]
    pub(crate) schema_version: u32,
    /// Every provider's multi-account slot, keyed by `Provider::provider_id`.
    #[serde(default)]
    pub(crate) providers: std::collections::HashMap<String, ProviderAccounts>,
    /// Menu-bar: auto-swap is on unless this is set (defaults to enabled).
    #[serde(default)]
    pub(crate) autoswap_disabled: bool,
    /// The swap trigger older versions saved from the menu (70/85/95/98).
    /// Kept so the file round-trips, but ignored: auto-swap always leaves at
    /// [`TRIGGER_PCT`](crate::watch::cadence::TRIGGER_PCT) (see [`State::trigger`]).
    #[serde(default)]
    pub(crate) trigger_pct: Option<f64>,
    /// Auto-swap may move onto an account that runs on usage credits (paid
    /// extra usage) once every account's plan usage is used up. Off by
    /// default: it spends real money. Plan usage always wins when there is
    /// any, and the swap leaves credits as soon as a plan account frees up.
    #[serde(default)]
    pub(crate) use_credits_when_exhausted: bool,
    /// Menu-bar: what the tray icon/title reflects. `None` (the default) =
    /// "at risk" — the captured agent closest to its limit across every
    /// provider. `Some(slug)` pins the tray to one registered provider's
    /// active account (e.g. `"claude"`, `"codex"`). Set from Settings ▸ Tray
    /// Icon; read by `menubar::tray::tray_target`/`title_for`.
    #[serde(default)]
    pub(crate) tray_icon_mode: Option<String>,
    /// Menu-bar: Settings ▸ Notifications ▸ per-trigger enable checkboxes
    /// (threshold crossings / reset-back / weekly-pace projection). Read by
    /// `watch_cycle` on every poll so a menu toggle takes effect on the next
    /// cycle without a restart.
    #[serde(default)]
    pub(crate) notification_config: crate::notifications::NotificationConfig,
    /// Accounts the user switched to by hand while at/over the trigger, keyed
    /// by provider slug. While a provider's active account is its held one,
    /// auto-swap leaves it alone until it is exhausted or lapses. Shared by
    /// the CLI and the menu bar so a manual choice made in either sticks the
    /// same way.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) manual_holds: std::collections::HashMap<String, String>,
    /// Every account the user switched to by hand, keyed by provider slug.
    /// While it is still active, auto-swap makes no optional (proactive)
    /// move off it; reaching the trigger still swaps as usual.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) manual_picks: std::collections::HashMap<String, String>,
    /// When each provider's manual pick was made (unix secs), until the first
    /// reading taken after it settles whether the pick holds. The reading the
    /// switch decided on may be minutes old (see `settle_manual_pick`).
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) manual_pick_at: std::collections::HashMap<String, i64>,
    /// The settled tier of each provider's manual pick (`"ready"`,
    /// `"draining"`, `"blocked"`), from the switch-time reading and re-settled
    /// by the first fresh one (auto-swap v2). A pick holds while its tier is
    /// Draining or worse. Migrated from `manual_holds` (a held key maps to
    /// Draining) when absent; `manual_holds` is still written for rollback.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) manual_pick_tier: std::collections::HashMap<String, String>,
    /// Auto-swap v2's persisted swap memory, keyed by provider slug (left
    /// times, latches, cooldown, stuck notice).
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) swap_memory: std::collections::HashMap<String, crate::autoswap::SwapMemory>,
    /// Usage-history aliases, keyed by provider slug: account key (lowercase)
    /// → the key its older history rows were written under, for accounts
    /// renamed by a keying upgrade (Codex: email → `email#account_id`).
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) history_aliases:
        std::collections::HashMap<String, std::collections::BTreeMap<String, String>>,
    /// Fetch-tracker keys of logins renewed since their last poll (written by
    /// any process: `usagio renew` included). The poller fetches each once
    /// and drops it, so a renewal shows at once even on a locked account.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) renewed_logins: std::collections::BTreeSet<String>,
    /// `(provider slug, account key)` pairs (lowercased) this in-memory state
    /// has explicitly dropped via `remove_provider_account`. NOT serialized —
    /// transient authorization consumed by `save_state_safe`, so `save()` can
    /// distinguish "the caller meant to drop this account" from "a stale/blank
    /// load is about to wipe the entire config". Any other account on disk but
    /// missing in memory causes the save to be refused.
    #[serde(skip)]
    pub(crate) pending_provider_removals: HashSet<(String, String)>,
}

/// Hand a pre-v3 file's top-level accounts to whichever registered provider
/// recognises them (`Provider::adopt_legacy_state`). A provider whose
/// `providers.<slug>` slot already holds accounts keeps them; legacy entries
/// with keys it lacks are added, so nothing on disk is lost either way.
fn adopt_legacy_accounts(
    v: &serde_json::Value,
    providers: &mut std::collections::HashMap<String, ProviderAccounts>,
) {
    let legacy_present = ["accounts", "unparsed_accounts", "active"]
        .iter()
        .any(|k| v.get(*k).is_some_and(|x| !x.is_null()));
    if !legacy_present {
        return;
    }
    for provider in crate::providers::all() {
        let Some(legacy) = provider.adopt_legacy_state(v) else {
            continue;
        };
        let slug = provider.provider_id();
        let pa = providers.entry(slug.to_string()).or_default();
        let had_accounts = !pa.accounts.is_empty();
        for acct in legacy.accounts {
            if pa.find(&acct.key).is_none() {
                pa.accounts.push(acct);
            }
        }
        for raw in legacy.unparsed {
            let key = raw.get("key").and_then(|k| k.as_str()).unwrap_or("");
            if pa.find(key).is_none() {
                pa.unparsed_accounts.push(raw);
            }
        }
        if pa.active.is_none() || !had_accounts {
            if let Some(active) = legacy.active {
                pa.active = Some(active);
            }
        }
        for (k, store) in legacy.login_stores {
            pa.login_stores.entry(k).or_insert(store);
        }
    }
}

/// `manual_pick_tier` from state.json, migrating 0.12.1's `manual_holds`: a
/// held pick (the held key is still the pick) maps to tier Draining.
fn migrate_manual_pick_tier(v: &serde_json::Value) -> std::collections::HashMap<String, String> {
    let mut tiers: std::collections::HashMap<String, String> = v
        .get("manual_pick_tier")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default();
    let holds: std::collections::HashMap<String, String> = v
        .get("manual_holds")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default();
    let picks: std::collections::HashMap<String, String> = v
        .get("manual_picks")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default();
    for (slug, held) in holds {
        let still_the_pick = picks
            .get(&slug)
            .is_none_or(|p| p.eq_ignore_ascii_case(&held));
        if still_the_pick && !tiers.contains_key(&slug) {
            tiers.insert(slug, "draining".to_string());
        }
    }
    tiers
}

/// Parse `v[field]` into `T`, defaulting when absent; a present-but-malformed
/// value is logged (not silently dropped) before defaulting.
fn parse_field_or_warn<T: serde::de::DeserializeOwned + Default>(
    v: &serde_json::Value,
    field: &str,
) -> T {
    match v.get(field) {
        None => T::default(),
        Some(x) => serde_json::from_value(x.clone()).unwrap_or_else(|e| {
            crate::logging::log(&format!(
                "warn: failed to parse {field} in state.json, resetting it: {e}"
            ));
            T::default()
        }),
    }
}

/// Per-app config directory. Delegates to the platform Paths backend so the
/// path resolves to the OS-appropriate location (`~/.config/usagio` on
/// macOS, XDG on Linux, `%APPDATA%\usagio` on Windows). Kept as a
/// `Result` for callsite stability; the underlying trait call is infallible
/// today.
pub(crate) fn config_dir() -> Result<PathBuf> {
    // Test-only tripwire: every unit test that lands here MUST have installed
    // a `ScopedConfigDir` / `TestConfigDir` first. Without one, a stray
    // `State::load()` or `state.save()` inside a test would resolve to the
    // developer's real `~/.config/usagio`. That's how one prior test
    // wiped a live account list. Panic loudly instead of silently corrupting
    // real data.
    #[cfg(test)]
    {
        assert!(
            home_override().is_some(),
            "store::config_dir() called from a unit test with no HOME_OVERRIDE \
             installed — wrap the test in ScopedConfigDir (in-crate) or \
             TestConfigDir (integration) so state.json writes stay in a tempdir."
        );
    }

    if let Some(home) = home_override() {
        let p = home.join(".config").join(crate::paths::APP_SLUG);
        // security-01 (v0.5.2 audit): harden the top-level config dir itself,
        // not just `backups/` beneath it — see the non-override branch below
        // for the full rationale.
        let _ = ensure_dir_0700(&p);
        return Ok(p);
    }

    let p = crate::platform().paths().config_dir(crate::paths::APP_SLUG);
    // Guard against a platform Paths impl returning an empty or relative path
    // because e.g. HOME is unset. Every downstream call to `config_dir()`
    // joins onto this, so a bad root would silently create state under CWD —
    // fail loudly with actionable context instead.
    if p.as_os_str().is_empty() || p.is_relative() {
        anyhow::bail!(
            "cannot resolve config directory: platform returned {p:?} \
             (is $HOME set?)"
        );
    }
    // security-01 (v0.5.2 audit): `backups/` under this dir was hardened to
    // 0700 (`ensure_dir_0700`) but the parent `~/.config/usagio` itself was
    // never chmod'd — it's created ad hoc by whichever caller happens to
    // `create_dir_all` it first (e.g. `with_state_lock`'s lock file,
    // `save_state_safe`'s state.json), under the process umask, so it can
    // land world-readable (0755) and expose account emails / metadata (not
    // token bytes, those live only in 0600 files, but still directory
    // listing + timestamps) to other local users. Best-effort: a chmod
    // failure here must not break every caller of `config_dir()`.
    let _ = ensure_dir_0700(&p);
    Ok(p)
}

fn state_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("state.json"))
}

impl State {
    /// The auto-swap trigger percent. Always [`TRIGGER_PCT`] (99): the
    /// saved `trigger_pct` from older versions' menu is ignored.
    ///
    /// [`TRIGGER_PCT`]: crate::watch::cadence::TRIGGER_PCT
    pub(crate) fn trigger(&self) -> f64 {
        crate::watch::cadence::TRIGGER_PCT
    }

    pub(crate) fn load() -> Result<State> {
        let path = state_path()?;
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
            Err(e) => return Err(e).context("reading state.json"),
        };
        let v: serde_json::Value =
            serde_json::from_slice(&bytes).context("state.json is corrupt; edit or remove it")?;
        Ok(State::from_value(&v))
    }

    /// Build a State from parsed JSON. A pre-v3 file's top-level accounts are
    /// adopted into `providers.<slug>` by the provider that owns them
    /// (`Provider::adopt_legacy_state`).
    pub(crate) fn from_value(v: &serde_json::Value) -> State {
        // Parse problems below are logged via `logging::log`, which resolves
        // `config_dir()` — under `cfg(test)` that panics without a
        // `HOME_OVERRIDE`, so tests that feed malformed input here must hold a
        // `ScopedConfigDir`.
        if let Some(sv) = v.get("schema_version").and_then(|x| x.as_u64()) {
            if sv > u64::from(STATE_SCHEMA_VERSION) {
                crate::logging::log(&format!(
                    "warn: state.json schema_version {sv} is newer than this build \
                     understands ({STATE_SCHEMA_VERSION}); fields added by the newer \
                     version will be lost on the next save"
                ));
            }
        }
        let mut providers: std::collections::HashMap<String, ProviderAccounts> = v
            .get("providers")
            .and_then(|p| p.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(slug, val)| {
                        parse_provider_accounts(slug, val).map(|pa| (slug.clone(), pa))
                    })
                    .collect()
            })
            .unwrap_or_default();
        adopt_legacy_accounts(v, &mut providers);

        let mut state = State {
            schema_version: STATE_SCHEMA_VERSION,
            providers,
            autoswap_disabled: v
                .get("autoswap_disabled")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            trigger_pct: v.get("trigger_pct").and_then(|x| x.as_f64()),
            use_credits_when_exhausted: v
                .get("use_credits_when_exhausted")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            tray_icon_mode: v
                .get("tray_icon_mode")
                .and_then(|x| x.as_str())
                .map(String::from),
            notification_config: v
                .get("notification_config")
                .and_then(|x| match serde_json::from_value(x.clone()) {
                    Ok(cfg) => Some(cfg),
                    Err(e) => {
                        crate::logging::log(&format!(
                            "warn: failed to parse notification_config, resetting to defaults: {e}"
                        ));
                        None
                    }
                })
                .unwrap_or_default(),
            manual_holds: parse_field_or_warn(v, "manual_holds"),
            manual_picks: parse_field_or_warn(v, "manual_picks"),
            manual_pick_at: parse_field_or_warn(v, "manual_pick_at"),
            manual_pick_tier: migrate_manual_pick_tier(v),
            swap_memory: v
                .get("swap_memory")
                .and_then(|x| x.as_object())
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(slug, val)| match serde_json::from_value(val.clone()) {
                            Ok(m) => Some((slug.clone(), m)),
                            Err(e) => {
                                crate::logging::log(&format!(
                                    "warn: failed to parse swap_memory.{slug} in \
                                         state.json, dropping it: {e}"
                                ));
                                None
                            }
                        })
                        .collect()
                })
                .unwrap_or_default(),
            history_aliases: parse_field_or_warn(v, "history_aliases"),
            renewed_logins: parse_field_or_warn(v, "renewed_logins"),
            pending_provider_removals: HashSet::new(),
        };
        state.upgrade_provider_keys();
        state.register_history_aliases();
        state
    }

    /// Rename every provider account whose provider now keys it differently
    /// (see `Provider::upgraded_account_key`).
    fn upgrade_provider_keys(&mut self) {
        let mut renames = Vec::new();
        for (slug, pa) in &self.providers {
            let Some(provider) = crate::providers::get(slug) else {
                continue;
            };
            for a in &pa.accounts {
                if let Some(to) = provider.upgraded_account_key(a) {
                    renames.push((slug.clone(), a.key.clone(), to));
                }
            }
        }
        for (slug, from, to) in renames {
            if self.rename_provider_account(&slug, &from, &to) {
                crate::logging::log(&format!(
                    "event=account_key_upgraded provider={slug} from={from} to={to}"
                ));
            }
        }
    }

    /// If `key` has no account in `slug` but its email-only (pre-workspace)
    /// form does, rename that account to `key`: a capture of a legacy entry
    /// whose workspace could not be derived on load.
    pub(crate) fn adopt_legacy_provider_key(&mut self, slug: &str, key: &str) {
        let email = crate::providers::trait_def::key_email(key);
        if email.len() == key.len() || self.find_provider_account(slug, key).is_some() {
            return;
        }
        if self.find_provider_account(slug, email).is_some() {
            self.rename_provider_account(slug, email, key);
        }
    }

    /// Rename `slug`'s account `from` to `to` everywhere state refers to it
    /// (active, queued switch, manual pick/hold, swap memory), authorise the
    /// old key's disappearance for the save guard, and keep its usage
    /// history reachable. Refuses when `to` already exists.
    fn rename_provider_account(&mut self, slug: &str, from: &str, to: &str) -> bool {
        if from.eq_ignore_ascii_case(to) || self.find_provider_account(slug, to).is_some() {
            return false;
        }
        let Some(pa) = self.providers.get_mut(slug) else {
            return false;
        };
        let Some(acct) = pa.find_mut(from) else {
            return false;
        };
        let old = std::mem::replace(&mut acct.key, to.to_string());
        let same = |k: &str| k.eq_ignore_ascii_case(&old);
        let fix = |k: &mut String| {
            if same(k) {
                *k = to.to_string();
            }
        };
        if let Some(active) = pa.active.as_mut() {
            fix(active);
        }
        // The sign-in store it was added with, so renewals keep reopening it
        // and the store sweep keeps it.
        if let Some(store) = pa.login_stores.remove(&old.to_lowercase()) {
            pa.login_stores.insert(to.to_lowercase(), store);
        }
        if let Some(pending) = pa.pending_switch.as_mut() {
            fix(&mut pending.key);
            if let Some(from) = pending.from.as_mut() {
                fix(from);
            }
            if let Some(renewed) = pending.renewed_account.as_mut() {
                fix(&mut renewed.key);
            }
        }
        for map in [&mut self.manual_holds, &mut self.manual_picks] {
            if let Some(k) = map.get_mut(slug) {
                fix(k);
            }
        }
        if let Some(memory) = self.swap_memory.get_mut(slug) {
            let (old_lc, new_lc) = (old.to_ascii_lowercase(), to.to_ascii_lowercase());
            if let Some(v) = memory.left_at.remove(&old_lc) {
                memory.left_at.insert(new_lc.clone(), v);
            }
            if let Some(v) = memory.trigger_left.remove(&old_lc) {
                memory.trigger_left.insert(new_lc.clone(), v);
            }
            if let Some(v) = memory.drained.remove(&old_lc) {
                memory.drained.insert(new_lc.clone(), v);
            }
            for k in [&mut memory.last_seen_active, &mut memory.draining]
                .into_iter()
                .flatten()
            {
                fix(k);
            }
        }
        self.pending_provider_removals
            .insert((slug.to_lowercase(), old.to_lowercase()));
        let aliases = self.history_aliases.entry(slug.to_string()).or_default();
        // A chain of renames keeps pointing at the original history key.
        let history = aliases
            .remove(&old.to_ascii_lowercase())
            .unwrap_or_else(|| old.clone());
        aliases.insert(to.to_ascii_lowercase(), history);
        self.register_history_aliases();
        true
    }

    fn register_history_aliases(&self) {
        for (slug, aliases) in &self.history_aliases {
            for (key, legacy) in aliases {
                crate::usage_log::register_history_alias(slug, key, legacy);
            }
        }
    }

    /// The account `slug` is held on, if the hold still applies: the user's
    /// manual choice is still that provider's active account. A hold left
    /// behind by a later vendor-CLI login (or any other switch we didn't
    /// record) is ignored.
    pub(crate) fn manual_hold(&self, slug: &str) -> Option<&str> {
        self.still_active(slug, self.manual_holds.get(slug)?)
    }

    /// The account the user picked by hand for `slug`, if it is still that
    /// provider's active account (see `manual_hold`).
    pub(crate) fn manual_pick(&self, slug: &str) -> Option<&str> {
        self.still_active(slug, self.manual_picks.get(slug)?)
    }

    fn still_active<'a>(&self, slug: &str, key: &'a str) -> Option<&'a str> {
        self.active_key(slug)
            .is_some_and(|a| a.eq_ignore_ascii_case(key))
            .then_some(key)
    }

    /// Hold `slug` on `key` (a manual switch), or clear its hold (`None`: an
    /// auto-swap or auto-pick moved it).
    pub(crate) fn set_manual_hold(&mut self, slug: &str, key: Option<&str>) {
        set_or_clear(&mut self.manual_holds, slug, key);
    }

    /// Record `key` as `slug`'s manual pick, or clear it (`None`: an
    /// auto-swap or auto-pick moved it).
    pub(crate) fn set_manual_pick(&mut self, slug: &str, key: Option<&str>) {
        set_or_clear(&mut self.manual_picks, slug, key);
        match key {
            Some(_) => {
                self.manual_pick_at
                    .insert(slug.to_string(), chrono::Utc::now().timestamp());
            }
            None => {
                self.manual_pick_at.remove(slug);
                self.manual_pick_tier.remove(slug);
            }
        }
    }

    /// Record `slug`'s manual-pick tier (`None` clears it).
    pub(crate) fn set_manual_pick_tier(&mut self, slug: &str, tier: Option<&str>) {
        set_or_clear(&mut self.manual_pick_tier, slug, tier);
    }

    /// Record a change of `slug`'s active account in its swap memory (§3.5):
    /// `left_at[from]`, `last_switch_at`, `last_seen_active`. Only when the key
    /// actually changed — same-account token adoption is not a change.
    pub(crate) fn note_active_change(
        &mut self,
        slug: &str,
        from: Option<&str>,
        to: &str,
        kind: crate::autoswap::memory::ChangeKind,
    ) {
        if from.is_some_and(|f| f.eq_ignore_ascii_case(to)) {
            return;
        }
        let m = self.swap_memory.entry(slug.to_string()).or_default();
        m.note_active_change(from, to, chrono::Utc::now().timestamp(), kind);
        // An engine switch hands its leave latch over so it lands in the same
        // locked write as the switch itself (§3.5).
        if let Some(from) = from {
            if let Some((k, l)) = crate::autoswap::shell::take_leave_latch(slug, from) {
                m.apply_latch(from, k, l);
            }
        }
    }

    /// Persist this state to `~/.config/usagio/state.json`.
    ///
    /// Delegates to [`save_state_safe`], which:
    /// * refuses to write if the new state DROPS any account not marked in
    ///   `pending_provider_removals` (guards against a stale/blank load wiping the
    ///   config), and
    /// * writes a rolling backup of the previous `state.json` under
    ///   `backups/state-YYYYMMDD-HHMMSS.json` (keeping the last 20) before
    ///   overwriting.
    ///
    /// The atomic tmp+rename semantics of the underlying writer are preserved.
    pub(crate) fn save(&self) -> Result<()> {
        save_state_safe(self)
    }

    /// Key of `slug`'s active account (the one in the vendor CLI's slot).
    pub(crate) fn active_key(&self, slug: &str) -> Option<&str> {
        self.provider_accounts(slug)?.active.as_deref()
    }

    /// Resolve a user-supplied selector (a full key or a unique prefix) to one
    /// of `slug`'s account keys. Ambiguous prefixes and misses are errors.
    pub(crate) fn resolve_in(&self, slug: &str, selector: &str) -> Result<String> {
        let sel = selector.trim();
        if sel.is_empty() {
            return Err(anyhow!("no account specified"));
        }
        let keys: Vec<&str> = self
            .provider_accounts(slug)
            .map(|pa| pa.accounts.iter().map(|a| a.key.as_str()).collect())
            .unwrap_or_default();
        if let Some(k) = keys.iter().find(|k| k.eq_ignore_ascii_case(sel)) {
            return Ok((*k).to_string());
        }
        let sel_lc = sel.to_lowercase();
        let matches: Vec<&str> = keys
            .into_iter()
            .filter(|k| k.to_lowercase().starts_with(&sel_lc))
            .collect();
        match matches.as_slice() {
            [one] => Ok((*one).to_string()),
            [] => Err(anyhow!("no {slug} account matches '{sel}'")),
            many => Err(anyhow::Error::new(AmbiguousSelector(format!(
                "'{sel}' is ambiguous — matches: {}",
                many.join(", ")
            )))),
        }
    }

    // -----------------------------------------------------------------
    // Per-provider account slots.
    // -----------------------------------------------------------------

    /// Read-only view of `slug`'s multi-account slot, or `None` if nothing has
    /// ever been captured for that provider.
    pub(crate) fn provider_accounts(&self, slug: &str) -> Option<&ProviderAccounts> {
        self.providers.get(slug)
    }

    /// Mutable view of `slug`'s multi-account slot, creating an empty one if
    /// this is the first account ever captured for that provider.
    pub(crate) fn provider_accounts_mut(&mut self, slug: &str) -> &mut ProviderAccounts {
        self.providers.entry(slug.to_string()).or_default()
    }

    /// Look up one account within `slug`'s slot by key (case-insensitive).
    pub(crate) fn find_provider_account(&self, slug: &str, key: &str) -> Option<&ProviderAccount> {
        self.providers.get(slug)?.find(key)
    }

    pub(crate) fn find_provider_account_mut(
        &mut self,
        slug: &str,
        key: &str,
    ) -> Option<&mut ProviderAccount> {
        self.providers.get_mut(slug)?.find_mut(key)
    }

    /// Insert or replace an account within `slug`'s slot, keyed on
    /// `acct.key`.
    pub(crate) fn upsert_provider_account(&mut self, slug: &str, acct: ProviderAccount) {
        self.provider_accounts_mut(slug).upsert(acct);
    }

    /// Drop `key` from `slug`'s slot AND authorise the drop for the next
    /// `save()` (see `pending_provider_removals`).
    pub(crate) fn remove_provider_account(&mut self, slug: &str, key: &str) -> bool {
        let Some(pa) = self.providers.get_mut(slug) else {
            return false;
        };
        let before = pa.accounts.len();
        pa.accounts.retain(|a| !a.key.eq_ignore_ascii_case(key));
        let dropped_raw = pa.drop_unparsed(key);
        let changed = pa.accounts.len() != before || dropped_raw;
        if changed {
            pa.login_stores.remove(&key.to_lowercase());
            if pa
                .active
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(key))
            {
                pa.active = None;
            }
            self.pending_provider_removals
                .insert((slug.to_lowercase(), key.to_lowercase()));
        }
        changed
    }
}

fn set_or_clear(
    map: &mut std::collections::HashMap<String, String>,
    slug: &str,
    key: Option<&str>,
) {
    match key {
        Some(k) => {
            map.insert(slug.to_string(), k.to_string());
        }
        None => {
            map.remove(slug);
        }
    }
}

// ---------------------------------------------------------------------------
// save_state_safe: overwrite protection + rolling backups
// ---------------------------------------------------------------------------

/// Cap on rolling `state.json` backups kept under `backups/`. 20 is a middle
/// ground between "one botched save can't erase everything" and disk cost —
/// each backup is a few KB even with a dozen accounts.
const BACKUP_KEEP_COUNT: usize = 20;

/// Minimum spacing between rolling backups for saves that keep the same set
/// of accounts. Without it every poll (each rewrites usage snapshots) rotated
/// the whole 20-file history out within minutes.
const BACKUP_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Whether a routine (same-accounts) save should write a rolling backup: no
/// backup yet, the newest is at least [`BACKUP_MIN_INTERVAL`] old, or it is
/// dated in the future (the clock went back), so its age can't be trusted.
fn backup_due(backups_dir: &Path, now: std::time::SystemTime) -> bool {
    let Ok(rd) = std::fs::read_dir(backups_dir) else {
        return true;
    };
    let newest = rd
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with("state-")
                && name.ends_with(".json")
                && !name.starts_with("state-rejected-")
        })
        .filter_map(|e| e.metadata().and_then(|m| m.modified()).ok())
        .max();
    match newest {
        None => true,
        Some(m) => match now.duration_since(m) {
            Ok(age) => age >= BACKUP_MIN_INTERVAL,
            // Slack for filesystem timestamp rounding; beyond it, a future
            // mtime means the clock moved back.
            Err(e) => e.duration() > std::time::Duration::from_secs(60),
        },
    }
}

/// Persist `state` to `state.json` with two guards on top of the atomic
/// tmp+rename write path:
///
/// 1. **Overwrite protection.** Reads the existing `state.json` from disk,
///    diffs its `(provider, account)` keys against `state.providers`, and REFUSES the
///    write if any old account is missing without being marked in
///    `state.pending_provider_removals`. On refusal, dumps the rejected in-memory
///    state to `backups/state-rejected-<unix_ts>.json` (owner-only; account
///    keys only, tokens redacted) so the user has both the "before" (on
///    disk) and a token-free picture of the rejected in-memory state.
/// 2. **Rolling backups.** Before overwriting, copies the current
///    `state.json` to `backups/state-YYYYMMDD-HHMMSS.json` (mode 0600 under
///    a 0700 dir), then prunes so at most [`BACKUP_KEEP_COUNT`] survive.
fn save_state_safe(state: &State) -> Result<()> {
    let dir = config_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = state_path()?;

    // (1) Overwrite protection.
    //
    // If the existing state.json can't be READ (non-NotFound I/O error) or can't
    // be PARSED (corruption / partial write), the guard below can't run — and
    // that must NOT be silent: a corrupt or unreadable file is exactly when a
    // stale/empty in-memory state could otherwise wipe accounts. Log it loudly
    // so the situation is diagnosable (the rolling backup still preserves the old
    // bytes in the parse-fail case, so the accounts are recoverable from
    // backups/, but the operator needs to know the safety net was bypassed).
    // Always written as the current schema: a `State::default()` holds 0.
    let mut value = serde_json::to_value(state)?;
    value["schema_version"] = STATE_SCHEMA_VERSION.into();
    let json = serde_json::to_vec_pretty(&value)?;
    let existing = std::fs::read(&path);
    // Nothing to do when the file already holds this state: no rewrite, and
    // no rolling backup that would push real history out. "This state" means
    // what loading the file would give: callers save under the state lock,
    // so a state that equals its own load is unchanged. Compared as JSON
    // values, not bytes, because the map fields serialize in per-process hash
    // order. This is the one place every save passes through, so no caller
    // has to remember to skip an unchanged save itself.
    // A file of an older schema is always rewritten: it may still hold
    // accounts in a pre-v3 shape that only the in-memory adoption moved.
    if existing.as_deref().is_ok_and(|old| {
        old == json.as_slice()
            || serde_json::from_slice::<serde_json::Value>(old).is_ok_and(|on_disk| {
                on_disk.get("schema_version").and_then(|x| x.as_u64())
                    == Some(u64::from(STATE_SCHEMA_VERSION))
                    && serde_json::to_value(State::from_value(&on_disk)).ok()
                        == serde_json::to_value(state).ok().map(|mut v| {
                            v["schema_version"] = STATE_SCHEMA_VERSION.into();
                            v
                        })
            })
    }) {
        return Ok(());
    }
    if let Err(ref e) = existing {
        if e.kind() != std::io::ErrorKind::NotFound {
            crate::logging::log(&format!(
                "save_state: could not read existing state.json for overwrite protection \
                 ({e}); guard AND rolling backup SKIPPED for this write"
            ));
        }
    }
    if let Ok(old_bytes) = existing {
        // Whether the set of accounts differs from the file's: such a save is
        // always backed up; other changes (usage snapshots, token refreshes)
        // are backed up at most once per BACKUP_MIN_INTERVAL.
        let mut membership_changed = true;
        let parsed = serde_json::from_slice::<serde_json::Value>(&old_bytes);
        if let Err(ref e) = parsed {
            crate::logging::log(&format!(
                "save_state: existing state.json is unparseable ({e}); overwrite-protection \
                 guard SKIPPED — writing anyway (the unparseable file is rolled to backups/ first)"
            ));
        }
        if let Ok(v) = parsed {
            // A provider-account key present on disk but missing from the
            // in-memory state (without an explicit `remove_provider_account`
            // authorization) is refused: a stale/blank load must never
            // silently wipe a captured account.
            //
            // The on-disk side is read both from the RAW json (so an entry
            // that failed to deserialize is still protected; it survives in
            // memory as `unparsed_accounts`) and from the adopted load (so a
            // pre-v3 file's top-level accounts are protected under the
            // provider that owns them).
            let old = State::from_value(&v);
            let old_provider_keys: HashSet<(String, String)> = raw_provider_account_keys(&v)
                .into_iter()
                .chain(provider_keys_in_state(&old))
                .collect();
            let new_provider_keys = provider_keys_in_state(state);
            let mut unauthorized_provider: Vec<String> = old_provider_keys
                .iter()
                .filter(|k| {
                    !new_provider_keys.contains(*k) && !state.pending_provider_removals.contains(*k)
                })
                .map(|(slug, k)| format!("{slug}:{k}"))
                .collect();
            unauthorized_provider.sort();
            membership_changed = old_provider_keys != new_provider_keys;
            if !unauthorized_provider.is_empty() {
                // Dump a REDACTED diagnostic (account keys/emails only, no
                // tokens) into config_dir/backups/ with owner-only permissions.
                // The old path wrote plaintext OAuth tokens to /tmp (shared,
                // default umask, world-readable on macOS multi-user systems).
                // See H2 in the round-1 codeaudit findings.
                let ts = chrono::Utc::now().timestamp();
                let backups_dir = dir.join("backups");
                let _ = ensure_dir_0700(&backups_dir);
                // R2-2 (round-2 codeaudit): uniquify with `-N` if two refusals
                // land in the same second, mirroring write_rolling_backup, so
                // the second dump doesn't silently overwrite the first.
                let mut dump_path = backups_dir.join(format!("state-rejected-{ts}.json"));
                let mut n: u32 = 1;
                while dump_path.exists() {
                    dump_path = backups_dir.join(format!("state-rejected-{ts}-{n}.json"));
                    n += 1;
                }
                let redacted = redact_state_for_dump(state);
                let dump_bytes = serde_json::to_vec_pretty(&redacted).unwrap_or_default();
                let dump_note = match write_private(&dump_path, &dump_bytes) {
                    Ok(()) => format!(
                        "Redacted (token-free) diagnostic written to {}",
                        dump_path.display()
                    ),
                    Err(e) => format!(
                        "Redacted diagnostic could NOT be written to {} ({e})",
                        dump_path.display()
                    ),
                };
                // R2-1: cap the rejected-dump family separately so a run of
                // consecutive refusals cannot grow unbounded, and cannot
                // dilute the BACKUP_KEEP_COUNT cap shared with real backups
                // (prune_backups matches both `state-*` prefixes).
                let _ = prune_rejected_dumps(&backups_dir, BACKUP_KEEP_COUNT, Some(&dump_path));
                let msg = format!(
                    "REFUSED save_state: would drop {} account(s) without an explicit \
                     remove_provider_account(): {:?}. {}. On-disk state.json is UNCHANGED.",
                    unauthorized_provider.len(),
                    unauthorized_provider,
                    dump_note,
                );
                crate::logging::log(&msg);
                return Err(anyhow!("{msg}"));
            }
        }

        // (2) Rolling backup of the (still-current) state.json. Best-effort:
        // a backup failure logs but does NOT block the save — losing a backup
        // is far less bad than blocking a legitimate write.
        if membership_changed || backup_due(&dir.join("backups"), std::time::SystemTime::now()) {
            if let Err(e) = write_rolling_backup(&dir, &path, &old_bytes) {
                crate::logging::log(&format!("backup: rolling copy failed: {e:#}"));
            }
        }
    }

    let tmp = path.with_extension("json.tmp");
    // Create the temp file owner-only from the start (no umask window), then
    // rename it into place; clean up the temp file on any failure.
    if let Err(e) = write_private(&tmp, &json) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).context("writing state.json.tmp");
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).context("renaming state.json");
    }
    // Durability: the tmp file's data was fsync'd in write_private, but the
    // rename itself (the directory entry) is not durable until the containing
    // directory is fsync'd. Without this, a crash right after this returns can
    // leave the directory pointing at neither the old nor the new file. Best-
    // effort — the rename already gives readers an atomic old-or-new view, so a
    // fsync hiccup must not fail a legitimate save (same philosophy as the
    // rolling-backup step above).
    if let Err(e) = fsync_dir(&dir) {
        crate::logging::log(&format!("state.json: parent dir fsync failed: {e:#}"));
    }
    Ok(())
}

/// fsync a directory so a preceding `rename` into it is durable across a crash.
/// Opening a directory read-only and calling `sync_all` is the portable-on-unix
/// way to flush its entries; on non-unix it's a no-op (the atomic-replace still
/// holds for readers, only crash-durability is best-effort there).
#[cfg(unix)]
fn fsync_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}
#[cfg(not(unix))]
fn fsync_dir(_dir: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// Compute the accounts (`slug:key`) present in the on-disk `state.json` but absent
/// from `new_state` — i.e. exactly what a restore to `new_state` would drop.
/// Used by the Restore… dialog (`menubar::backup::handle_backup_restore_dialog`) to
/// build a confirmation that names the accounts, rather than just a bare
/// count (H2, v0.5.0 codeaudit — "will drop 2 account(s)" told the user
/// nothing about *which* two).
pub(crate) fn accounts_dropped_by(new_state: &State) -> Result<Vec<String>> {
    let path = state_path()?;
    let old_bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("reading state.json"),
    };
    let v: serde_json::Value =
        serde_json::from_slice(&old_bytes).context("state.json is corrupt")?;
    let old = State::from_value(&v);
    let new_provider_keys = provider_keys_in_state(new_state);
    let old_keys: HashSet<(String, String)> = raw_provider_account_keys(&v)
        .into_iter()
        .chain(provider_keys_in_state(&old))
        .collect();
    // Reported as "<slug>:<key>".
    let mut dropped: Vec<String> = old_keys
        .into_iter()
        .filter(|k| !new_provider_keys.contains(k))
        .map(|(slug, k)| format!("{slug}:{k}"))
        .collect();
    // `old.providers` is a HashMap: sort so repeated calls (and the Restore
    // re-check under the lock) compare equal when nothing changed.
    dropped.sort();
    Ok(dropped)
}

/// Restore `state.json` from `new_state`, explicitly authorising any account
/// drops relative to the current on-disk state before delegating to
/// [`save_state_safe`]. The caller (the Restore… dialog) MUST already have
/// confirmed those drops with the user — see [`accounts_dropped_by`] — this
/// function's job is only to carry that authorization through the same
/// drop-protection guard every other write goes through, rather than
/// bypassing it. Runs under the state lock (H2, v0.5.0 codeaudit: the prior
/// restore path took no lock at all, racing the daemon poll / a concurrent
/// CLI command).
pub(crate) fn save_state_restore(
    _lock: &crate::credentials::StateGuard,
    mut new_state: State,
) -> Result<()> {
    let dropped = accounts_dropped_by(&new_state).unwrap_or_default();
    for entry in dropped {
        // `accounts_dropped_by` reports every drop as "<slug>:<key>".
        if let Some((slug, key)) = entry.split_once(':') {
            new_state
                .pending_provider_removals
                .insert((slug.to_lowercase(), key.to_lowercase()));
        }
    }
    save_state_safe(&new_state)
}

/// Stash the live `state.json` (if any) to
/// `<config_dir>/backups/pre-restore-<unix_ts>.json` (owner-only: `0700` dir,
/// `0600` file) ahead of a Restore… overwrite. Returns the stash path, or
/// `None` if there was no live file to preserve.
///
/// H2 (v0.5.0 codeaudit): the prior implementation stashed to
/// `/tmp/usagio-state-pre-restore-<ts>.json` — a world-writable shared
/// directory with a default umask — which briefly exposed the full,
/// non-redacted OAuth tokens (access/refresh/id_token) to any other local
/// user. This mirrors the fix already applied to the "REFUSED save" dump
/// path (see `save_state_safe`'s doc comment) but had not been applied here
/// because this restore flow was written fresh for v0.5.0's "Restore…"
/// dialog.
pub(crate) fn stash_pre_restore(config_dir: &Path) -> Result<Option<PathBuf>> {
    let live = state_path()?;
    if !live.exists() {
        return Ok(None);
    }
    let backups_dir = config_dir.join("backups");
    ensure_dir_0700(&backups_dir).context("preparing backups directory")?;
    let ts = chrono::Utc::now().timestamp();
    let mut dst = backups_dir.join(format!("pre-restore-{ts}.json"));
    let mut n: u32 = 1;
    while dst.exists() {
        dst = backups_dir.join(format!("pre-restore-{ts}-{n}.json"));
        n += 1;
    }
    // Copy (never rename away) so lock-free `State::load` readers always see
    // the live file; the restore's own tmp+rename write then replaces it
    // atomically. `write_private` creates the stash owner-only.
    let bytes = std::fs::read(&live).context("reading live state.json for pre-restore stash")?;
    write_private(&dst, &bytes).context("writing pre-restore stash")?;
    // Keep only a small number of stashes; they are not covered by
    // `prune_backups` (which matches `state-*`).
    let _ = prune_pre_restore_stashes(&backups_dir, PRE_RESTORE_KEEP_COUNT, &dst);
    Ok(Some(dst))
}

/// Number of `pre-restore-*.json` stashes kept under `backups/`.
const PRE_RESTORE_KEEP_COUNT: usize = 5;

/// Delete the oldest `pre-restore-*.json` stashes beyond `keep`, never
/// touching `just_written`.
fn prune_pre_restore_stashes(dir: &Path, keep: usize, just_written: &Path) -> Result<()> {
    let mut entries: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for e in std::fs::read_dir(dir)
        .context("read backups dir")?
        .flatten()
    {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("pre-restore-") || !name.ends_with(".json") {
            continue;
        }
        let mtime = e
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        entries.push((e.path(), mtime));
    }
    entries.sort_by_key(|(_, m)| *m);
    while entries.len() > keep {
        let (p, _) = entries.remove(0);
        if p != just_written {
            let _ = std::fs::remove_file(&p);
        }
    }
    Ok(())
}

/// Build a token-free serialisation of `state` suitable for a diagnostic
/// dump when `save_state_safe` refuses a write. Preserves account keys,
/// emails, `active`, and `pending_provider_removals` so the developer can reason
/// about what was rejected — replaces every secret string with "<redacted>".
pub(crate) fn redact_state_for_dump(state: &State) -> serde_json::Value {
    let providers: serde_json::Value = state
        .providers
        .iter()
        .map(|(slug, pa)| {
            let accts: Vec<serde_json::Value> = pa
                .accounts
                .iter()
                .map(|a| {
                    serde_json::json!({
                        "key": a.key,
                        "expires_at": a.expires_at,
                        "secret_blob": "<redacted>",
                        "access_token": "<redacted>",
                        "refresh_token": "<redacted>",
                        "identity_email": a.identity_email,
                        "needs_relogin": a.needs_relogin,
                        "no_subscription": a.no_subscription,
                    })
                })
                .collect();
            (
                slug.clone(),
                serde_json::json!({ "accounts": accts, "active": pa.active }),
            )
        })
        .collect();
    serde_json::json!({
        // Always the current schema: a `State::default()` holds 0.
        "schema_version": STATE_SCHEMA_VERSION,
        "providers": providers,
        "autoswap_disabled": state.autoswap_disabled,
        "trigger_pct": state.trigger_pct,
        "use_credits_when_exhausted": state.use_credits_when_exhausted,
        "tray_icon_mode": state.tray_icon_mode,
        "pending_provider_removals": state
            .pending_provider_removals
            .iter()
            .map(|(s, k)| format!("{s}:{k}"))
            .collect::<Vec<_>>(),
    })
}

/// Copy the bytes we just read for `state_path` into a timestamped file under
/// `<dir>/backups/`, then prune so at most `BACKUP_KEEP_COUNT` survive.
fn write_rolling_backup(dir: &Path, _state_path: &Path, current_bytes: &[u8]) -> Result<()> {
    let backups_dir = dir.join("backups");
    ensure_dir_0700(&backups_dir).context("preparing backups directory")?;
    let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    // Uniquify with a per-boot counter suffix if two saves land in the same
    // second — otherwise the second save silently overwrites the first
    // (defeating the "20 rolling backups" guarantee).
    let mut dst = backups_dir.join(format!("state-{ts}.json"));
    let mut n: u32 = 1;
    while dst.exists() {
        dst = backups_dir.join(format!("state-{ts}-{n}.json"));
        n += 1;
    }
    if let Err(e) = write_private(&dst, current_bytes) {
        // Don't leave a truncated/empty backup that would count against (and
        // eventually evict) good ones.
        let _ = std::fs::remove_file(&dst);
        return Err(e).context("writing backup file");
    }
    prune_backups(&backups_dir, BACKUP_KEEP_COUNT, Some(&dst))?;
    Ok(())
}

/// Enumerate `state-*.json` under `dir`, sort by mtime ascending, and delete
/// the oldest until at most `keep` survive.
///
/// Never evicts `just_written` (a skewed clock can make the newest backup
/// sort as the oldest). Backups dated in the future (written before the clock
/// went back) are evicted first, so post-jump history is not reduced to the
/// one file just written.
fn prune_backups(dir: &Path, keep: usize, just_written: Option<&Path>) -> Result<()> {
    let mut entries: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for e in std::fs::read_dir(dir).context("read backups dir")? {
        let e = match e {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("state-") || !name.ends_with(".json") {
            continue;
        }
        // R2-1: rolling-backup cap must not evict/count rejected dumps —
        // they have their own cap via `prune_rejected_dumps`.
        if name.starts_with("state-rejected-") {
            continue;
        }
        let mtime = e
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        entries.push((e.path(), mtime));
    }
    // A little slack for filesystem timestamp rounding.
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    entries.sort_by_key(|(_, m)| (*m <= future, *m));
    let mut i = 0;
    while entries.len() > keep && i < entries.len() {
        if Some(entries[i].0.as_path()) == just_written {
            i += 1;
            continue;
        }
        let (p, _) = entries.remove(i);
        let _ = std::fs::remove_file(&p);
    }
    Ok(())
}

/// R2-1: cap `state-rejected-*.json` diagnostic dumps at `keep` so a run of
/// consecutive save refusals cannot grow unbounded. Oldest are evicted first,
/// never `just_written` (the dump the REFUSED log line points at).
fn prune_rejected_dumps(dir: &Path, keep: usize, just_written: Option<&Path>) -> Result<()> {
    let mut entries: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for e in std::fs::read_dir(dir).context("read backups dir")? {
        let e = match e {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("state-rejected-") || !name.ends_with(".json") {
            continue;
        }
        let mtime = e
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        entries.push((e.path(), mtime));
    }
    entries.sort_by_key(|(_, m)| *m);
    let mut i = 0;
    while entries.len() > keep && i < entries.len() {
        if Some(entries[i].0.as_path()) == just_written {
            i += 1;
            continue;
        }
        let (p, _) = entries.remove(i);
        let _ = std::fs::remove_file(&p);
    }
    Ok(())
}

/// List backup files (name, mtime) newest-first. v0.5.0 dropped the menu-bar
/// "Restore from backup ▸ <list>" submenu that used to render these directly
/// (replaced by a native file panel defaulting to the backups directory —
/// see `menubar::backup::handle_backup_restore_dialog`), but this stays a public,
/// tested entry point for anything that wants to enumerate rolling backups
/// (a future `usagio backups list` CLI command, or a test).
#[allow(dead_code)]
fn list_backups() -> Result<Vec<(PathBuf, std::time::SystemTime)>> {
    let dir = config_dir()?.join("backups");
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for e in std::fs::read_dir(&dir).context("read backups dir")? {
        let e = match e {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("state-") || !name.ends_with(".json") {
            continue;
        }
        // Redacted diagnostic dumps live alongside rolling backups but must
        // NOT appear as a restore candidate — restoring one would clobber the
        // live state with `<redacted>` tokens.
        if name.starts_with("state-rejected-") {
            continue;
        }
        let mtime = e
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        out.push((e.path(), mtime));
    }
    out.sort_by_key(|(_, mt)| std::cmp::Reverse(*mt));
    Ok(out)
}

/// Path of the live state.json for callers that need to render or open it
/// (menu bar "Copy current state" / "Restore" flows).
pub(crate) fn state_json_path() -> Result<PathBuf> {
    state_path()
}

fn ensure_dir_0700(p: &Path) -> Result<()> {
    std::fs::create_dir_all(p).context("creating dir")?;
    // Best-effort, matching the prior `#[cfg(unix)]` behavior: a chmod
    // failure here shouldn't fail the caller, only the mkdir above should.
    // No-op on Windows — see `Platform::secure_permissions`.
    let _ = crate::platform::current().secure_permissions(p);
    Ok(())
}

/// Write `bytes` to `path`, creating the file owner-only (0600) from the start
/// (no umask window). Shared by every writer of token-bearing files.
#[cfg(unix)]
pub(crate) fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // `mode` only applies on creation; tighten a pre-existing wider file.
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(bytes)?;
    // Flush the data to disk before the handle drops. For the state.json
    // atomic-replace path this is what makes the tmp file's contents durable
    // BEFORE `save_state_safe` renames it into place — without it a crash can
    // leave a zero-length / half-written state.json that fails to parse on the
    // next load. write_private only ever handles small secret/state blobs, so
    // the fsync cost is negligible and durability is the right default here.
    f.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

// ---------------------------------------------------------------------------
// In-crate test guard. Every unit test that ends up calling `config_dir()`
// (directly or via `State::load()` / `state.save()` / `with_state_lock`) MUST
// install one of these first — the tripwire in `config_dir()` panics
// otherwise, so a bug can never wipe the developer's real state.json.
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) struct ScopedConfigDir {
    _home: tempfile::TempDir,
    prev: Option<PathBuf>,
}

#[cfg(test)]
impl ScopedConfigDir {
    /// Allocate a fresh tempdir and repoint the thread-local `HOME_OVERRIDE`
    /// at it. Old override (if any) is restored on drop.
    pub(crate) fn new() -> Self {
        let home = tempfile::tempdir().expect("tempdir for ScopedConfigDir");
        let prev = home_override();
        set_home_override(Some(home.path().to_path_buf()));
        Self { _home: home, prev }
    }

    /// Path of the tempdir this guard is pinning as `$HOME`.
    pub(crate) fn home(&self) -> PathBuf {
        self._home.path().to_path_buf()
    }
}

#[cfg(test)]
impl Drop for ScopedConfigDir {
    fn drop(&mut self) {
        set_home_override(self.prev.take());
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
