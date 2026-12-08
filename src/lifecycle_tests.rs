use super::*;
use crate::cli::capture::capture_current_generic;
use crate::providers::trait_def::ClientHandoff;
use crate::providers::{Provider, CLAUDE_SLUG};
use crate::store::State;
use crate::test_support::locked_prepare_handoff;
use crate::test_support::{
    claude_account_with_identity, codex_account, codex_auth_json, codex_id_token, hit_count,
    mock_claude_blob, prime_active_account, read_log, seed_claude_state, spawn_mock_token_server,
    spawn_mock_usage_server, with_claude_home, MockActiveSlotProvider, POLL_ACTIVE_LOCK,
};
use crate::{providers, store};
use chrono::Utc;

// --- Active-account adoption (`refresh_provider_active_account`) -----------
//
// Driven through the real Claude provider inside a scratch `$HOME`: the
// vendor slot is the test keychain store (macOS) or the scratch
// `~/.claude/.credentials.json` (elsewhere), and `~/.claude.json` carries the
// slot identity. `POLL_ACTIVE_LOCK` serializes use of the shared slot.

/// A Claude account whose stored credential is exactly `blob`'s tokens.
fn claude_acct(email: &str, access: &str, refresh: &str, expires_ms: i64) -> ProviderAccount {
    let mut a = claude_account_with_identity(email, 3_600_000);
    a.secret_blob = mock_claude_blob(access, refresh, expires_ms);
    a.access_token = access.into();
    a.refresh_token = refresh.into();
    a.expires_at = expires_ms.div_euclid(1000);
    a
}

/// Save `stored` as Claude's active account while the vendor slot holds
/// `slot` (credential + identity), then run `f`.
fn with_active_claude<R>(
    stored: &ProviderAccount,
    slot: &ProviderAccount,
    f: impl FnOnce() -> R,
) -> R {
    let _poll = POLL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    with_claude_home(&slot.key, |_| {
        prime_active_account(slot);
        seed_claude_state(vec![stored.clone()], Some(&stored.key));
        f()
    })
}

fn stored_claude(key: &str) -> ProviderAccount {
    State::load()
        .unwrap()
        .find_provider_account(CLAUDE_SLUG, key)
        .cloned()
        .unwrap()
}

fn claude_slot_blob() -> String {
    providers::get(CLAUDE_SLUG)
        .unwrap()
        .active_slot()
        .unwrap()
        .read_active_slot()
        .unwrap()
        .unwrap()
}

// The mock-server bootstrap race that used to flake this path on macOS CI
// ("parsing token response: Failed to read JSON: Invalid argument (os error
// 22)") is fixed: `spawn_mock_token_server` now drains the full request before
// responding and half-closes the write side gracefully (see its doc comment).
#[test]
fn active_refresh_never_posts_token_for_active_account() {
    // The whole point of the v0.5.5 fix is that usagio NEVER mints a token for
    // the active account (a POST would rotate Anthropic's single-use refresh
    // token and burn the copy Claude Code holds → /login). So this server must
    // receive ZERO hits, even though the stored token is long expired.
    let acct = claude_acct("active@example.com", "active-at", "active-rt", 0);
    with_active_claude(&acct, &acct, || {
        let (base_url, hits) = spawn_mock_token_server();
        crate::endpoints::set_test_override(
            crate::endpoints::Endpoint::ClaudeToken,
            Some(&format!("{base_url}/v1/oauth/token")),
        );
        refresh_provider_active_account(CLAUDE_SLUG);
        crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeToken, None);

        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "usagio must not POST /token for the active account"
        );
        // Tokens are unchanged (the slot already holds Claude Code's copy).
        let a = stored_claude("active@example.com");
        assert_eq!(a.access_token, "active-at");
        assert_eq!(a.refresh_token, "active-rt");
        // The slot itself is untouched — usagio wrote nothing back.
        assert_eq!(claude_slot_blob(), acct.secret_blob);
    });
}

#[test]
fn active_refresh_adopts_cc_rotation_from_slot() {
    // Claude Code has rotated its token behind us: the slot holds a DIFFERENT
    // (fresher) blob than our cached state. usagio must adopt it verbatim —
    // never refresh, never write back.
    let mut stale = claude_acct("active@example.com", "stale-at", "stale-rt", 0);
    stale.needs_relogin = true; // was flagged; adopting a live grant clears it
    let cc = claude_acct(
        "active@example.com",
        "cc-rotated-at",
        "cc-rotated-rt",
        999_999_999_999,
    );
    with_active_claude(&stale, &cc, || {
        refresh_provider_active_account(CLAUDE_SLUG);
        let a = stored_claude("active@example.com");
        assert_eq!(a.access_token, "cc-rotated-at");
        assert_eq!(a.refresh_token, "cc-rotated-rt");
        assert_eq!(a.secret_blob, cc.secret_blob);
        assert!(
            (a.expires_at - 999_999_999).abs() <= 2,
            "expiry adopted from the slot, got {}",
            a.expires_at
        );
        assert!(
            !a.needs_relogin,
            "adopting the active slot clears a stale needs_relogin flag"
        );
        assert_eq!(claude_slot_blob(), cc.secret_blob, "never written back");
    });
}

#[test]
fn active_refresh_in_sync_is_a_noop_adopt() {
    // Slot and state already agree — the common case. Adopt (no-op) and never
    // POST.
    let acct = claude_acct("active@example.com", "same-at", "same-rt", 7_000);
    with_active_claude(&acct, &acct, || {
        refresh_provider_active_account(CLAUDE_SLUG);
        let a = stored_claude("active@example.com");
        assert_eq!(a.access_token, "same-at");
        assert_eq!(a.refresh_token, "same-rt");
        assert_eq!(a.expires_at, 7);
    });
}

fn with_inactive_codex_account<R>(exp: i64, f: impl FnOnce(&std::path::Path, &str) -> R) -> R {
    let _cfg = crate::store::ScopedConfigDir::new();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_str().unwrap().to_string();
    crate::env_lock::scoped_env_var("CODEX_HOME", Some(&home), || {
        let blob = codex_auth_json("user@example.com", exp, "at", "rt");
        std::fs::write(dir.path().join("auth.json"), &blob).unwrap();
        capture_current_generic("codex").unwrap();
        // State lags the vendor login: the account reads as inactive.
        let mut st = State::load().unwrap();
        st.provider_accounts_mut("codex").active = None;
        st.save().unwrap();
        f(dir.path(), &blob)
    })
}

#[test]
fn vendor_slot_read_error_skips_our_refresh_but_returns_the_saved_credential() {
    for expired in [false, true] {
        let exp = if expired {
            Utc::now().timestamp() + 10
        } else {
            4_000_000_000
        };
        with_inactive_codex_account(exp, |dir, _| {
            // Garbled vendor file: a persistent read/parse error.
            std::fs::write(dir.join("auth.json"), "{not json").unwrap();
            let (base_url, hits) = spawn_mock_token_server();
            #[allow(clippy::disallowed_methods)]
            std::env::set_var(
                "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
                format!("{base_url}/v1/oauth/token"),
            );
            let res = crate::lifecycle::ensure_provider_fresh(
                crate::providers::get("codex").unwrap(),
                "user@example.com",
            );
            #[allow(clippy::disallowed_methods)]
            std::env::remove_var("CODEX_REFRESH_TOKEN_URL_OVERRIDE");
            let acct = res.expect("the saved credential is returned, not an error");
            assert_eq!(acct.access_token, "at");
            assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        });
    }
}

#[test]
fn api_key_only_vendor_slot_does_not_block_our_refresh_of_a_saved_account() {
    with_inactive_codex_account(Utc::now().timestamp() + 10, |dir, _| {
        std::fs::write(dir.join("auth.json"), r#"{"OPENAI_API_KEY":"sk-x"}"#).unwrap();
        let (base_url, hits) = spawn_mock_token_server();
        #[allow(clippy::disallowed_methods)]
        std::env::set_var(
            "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
            format!("{base_url}/v1/oauth/token"),
        );
        let res = crate::lifecycle::ensure_provider_fresh(
            crate::providers::get("codex").unwrap(),
            "user@example.com",
        );
        #[allow(clippy::disallowed_methods)]
        std::env::remove_var("CODEX_REFRESH_TOKEN_URL_OVERRIDE");
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the vendor holds no OAuth login, so the saved one is ours to refresh"
        );
    });
}

#[test]
fn adopting_a_vendor_blob_without_a_refresh_token_keeps_the_saved_one() {
    with_inactive_codex_account(4_000_000_000, |dir, _| {
        let blob = serde_json::json!({
            "tokens": {
                "id_token": codex_id_token("user@example.com", 4_000_000_000),
                "access_token": "vendor-at",
            }
        })
        .to_string();
        std::fs::write(dir.join("auth.json"), &blob).unwrap();
        let _ = crate::lifecycle::ensure_provider_fresh(
            crate::providers::get("codex").unwrap(),
            "user@example.com",
        );
        let st = State::load().unwrap();
        let acct = st
            .find_provider_account("codex", "user@example.com")
            .unwrap();
        assert_eq!(acct.access_token, "vendor-at", "adopted");
        assert_eq!(acct.refresh_token, "rt", "saved refresh token kept");
    });
}

// --- mutation-hardening: remaining switch / adopt paths ---

#[test]
fn active_refresh_reports_whether_the_vendor_cli_rotated_since_the_last_cycle() {
    let same = claude_acct("log@example.com", "same-at", "same-rt", 1_000);
    with_active_claude(&same, &same, || {
        refresh_provider_active_account(CLAUDE_SLUG);
        assert!(!read_log().contains("event=active_refresh_adopted"));
        prime_active_account(&claude_acct("log@example.com", "new-at", "new-rt", 2_000));
        refresh_provider_active_account(CLAUDE_SLUG);
        assert!(read_log().contains(&format!(
            "event=active_refresh_adopted provider={CLAUDE_SLUG} account=log@example.com"
        )));
        assert_eq!(stored_claude("log@example.com").access_token, "new-at");
    });
}

#[test]
fn claude_active_adoption_rejects_other_accounts_credentials() {
    // The slot holds ANOTHER account's login: never adopt it into ours.
    let mut mine = claude_acct("a@example.com", "a-at", "a-rt", 1_000);
    mine.needs_relogin = true;
    let other = claude_acct("b@example.com", "b-at", "b-rt", 2_000);
    with_active_claude(&mine, &other, || {
        refresh_provider_active_account(CLAUDE_SLUG);
        let a = stored_claude("a@example.com");
        assert_eq!(a.secret_blob, mine.secret_blob);
        assert_eq!(a.access_token, "a-at");
        assert_eq!(a.refresh_token, "a-rt");
        assert!(a.needs_relogin);
    });
}

#[test]
fn graceful_handoff_drains_once_and_preserves_credentials_until_exit() {
    let _cfg = crate::store::ScopedConfigDir::new();
    let provider = MockActiveSlotProvider::new("outgoing-secret");
    let mut state = State::default();
    state.provider_accounts_mut(provider.provider_id()).active = Some("a@example.com".into());
    state.save().unwrap();
    let mut status = providers::ClientStatus {
        running: true,
        busy: true,
        account_key: Some("a@example.com".into()),
        account_id: None,
        handoff_token: Some("instance-1".into()),
    };
    assert!(
        !locked_prepare_handoff(&provider, &status, &mut state, "b@example.com", true).unwrap()
    );
    // Reload simulates another usagio process or a restart while draining.
    let mut reloaded = State::load().unwrap();
    status.busy = false;
    assert!(
        !locked_prepare_handoff(&provider, &status, &mut reloaded, "b@example.com", true).unwrap()
    );
    assert_eq!(*provider.drains.lock().unwrap(), vec!["instance-1"]);
    assert_eq!(
        provider.slot.lock().unwrap().as_deref(),
        Some("outgoing-secret")
    );
    assert_eq!(
        reloaded
            .provider_accounts(provider.provider_id())
            .unwrap()
            .active
            .as_deref(),
        Some("a@example.com")
    );
    // Idle is insufficient; the daemon must actually stop before credential IO.
    status.running = false;
    provider
        .process_alive
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        locked_prepare_handoff(&provider, &status, &mut reloaded, "b@example.com", true).is_err()
    );
    assert_eq!(
        provider.slot.lock().unwrap().as_deref(),
        Some("outgoing-secret")
    );
    assert_eq!(
        State::load()
            .unwrap()
            .provider_accounts(provider.provider_id())
            .unwrap()
            .pending_switch
            .as_ref()
            .unwrap()
            .drain_token
            .as_deref(),
        Some("instance-1")
    );
    provider
        .process_alive
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(
        locked_prepare_handoff(&provider, &status, &mut reloaded, "b@example.com", true).unwrap()
    );
    assert_eq!(provider.drains.lock().unwrap().len(), 1);
}

#[test]
fn changing_a_pending_target_does_not_force_the_draining_daemon() {
    let _cfg = crate::store::ScopedConfigDir::new();
    let provider = MockActiveSlotProvider::new("outgoing-secret");
    let mut state = State::default();
    state.save().unwrap();
    let status = providers::ClientStatus {
        running: true,
        busy: true,
        account_key: None,
        account_id: None,
        handoff_token: Some("same-instance".into()),
    };
    locked_prepare_handoff(&provider, &status, &mut state, "b@example.com", false).unwrap();
    locked_prepare_handoff(&provider, &status, &mut state, "c@example.com", true).unwrap();
    assert_eq!(provider.drains.lock().unwrap().len(), 1);
    let stored = State::load().unwrap();
    let pending = stored
        .provider_accounts(provider.provider_id())
        .unwrap()
        .pending_switch
        .as_ref()
        .unwrap();
    assert_eq!(pending.key, "c@example.com");
    assert!(pending.manual);
}

#[test]
fn idempotent_drain_retries_failed_delivery_without_losing_intent() {
    let _cfg = crate::store::ScopedConfigDir::new();
    let mut provider = MockActiveSlotProvider::new("outgoing");
    provider.retry_drain = true;
    provider
        .fail_drain
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut state = State::default();
    let status = providers::ClientStatus {
        running: true,
        busy: true,
        account_key: None,
        account_id: None,
        handoff_token: Some("instance".into()),
    };
    assert!(locked_prepare_handoff(&provider, &status, &mut state, "target", false).is_err());
    let mut reloaded = State::load().unwrap();
    assert!(!locked_prepare_handoff(&provider, &status, &mut reloaded, "target", false).unwrap());
    assert_eq!(provider.drains.lock().unwrap().len(), 2);
    assert_eq!(provider.slot.lock().unwrap().as_deref(), Some("outgoing"));
}

#[test]
fn failed_refresh_lock_never_sends_a_single_use_refresh_grant() {
    let _cfg = crate::store::ScopedConfigDir::new();
    seed_claude_state(
        vec![claude_acct("x@example.com", "expired", "single-use", 1)],
        None,
    );
    std::fs::create_dir_all(store::config_dir().unwrap().join("refresh.lock")).unwrap();
    let (url, hits) = spawn_mock_usage_server(500, "{}".into());
    crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeToken, Some(&url));
    let result = ensure_provider_fresh(providers::get(CLAUDE_SLUG).unwrap(), "x@example.com");
    crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeToken, None);
    let err = result.unwrap_err();
    assert!(!is_auth_error(&err), "{err:#}");
    assert_eq!(hit_count(&hits), 0);
    assert_eq!(stored_claude("x@example.com").refresh_token, "single-use");
}

#[test]
fn unreadable_state_never_sends_a_single_use_refresh_grant() {
    let _cfg = crate::store::ScopedConfigDir::new();
    std::fs::create_dir_all(store::config_dir().unwrap()).unwrap();
    std::fs::write(store::config_dir().unwrap().join("state.json"), "{corrupt").unwrap();
    let (url, hits) = spawn_mock_usage_server(500, "{}".into());
    crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeToken, Some(&url));
    let result = ensure_provider_fresh(providers::get(CLAUDE_SLUG).unwrap(), "x@example.com");
    crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeToken, None);
    let err = result.unwrap_err();
    assert!(!is_auth_error(&err), "{err:#}");
    assert_eq!(hit_count(&hits), 0);
}

#[test]
fn a_uuid_only_record_does_not_match_a_uuidless_identity() {
    // Expected: uuid, no email. Actual: no uuid, some other email.
    assert!(!identity_fields_match(
        Some("u-1"),
        None,
        None,
        Some("other@example.com")
    ));
    // No uuid on either side and no expected email: nothing to contradict.
    assert!(identity_fields_match(
        None,
        None,
        None,
        Some("a@example.com")
    ));
    assert!(identity_fields_match(
        Some("u-1"),
        Some("a@example.com"),
        None,
        Some("A@example.com")
    ));
}

#[test]
fn active_cas_adopts_a_vendor_rotation_even_with_a_lower_expiry() {
    // Claude Code rotated; the slot's expiry is LOWER than ours (clock step or
    // shorter server lifetime). Without a pending marker it must be adopted.
    let old = claude_acct("active@example.com", "old-at", "old-rt", 9_999_999_999_999);
    let cc = claude_acct("active@example.com", "cc-at", "cc-rt", 1_000);
    with_active_claude(&old, &cc, || {
        refresh_provider_active_account(CLAUDE_SLUG);
        assert_eq!(
            stored_claude("active@example.com").refresh_token,
            "cc-rt",
            "vendor rotation was overwritten"
        );
        assert_eq!(claude_slot_blob(), cc.secret_blob, "slot was written");
    });
}

#[test]
fn active_cas_rewrites_the_slot_only_for_a_pending_live_write() {
    let old = claude_acct("active@example.com", "old-at", "old-rt", 1_000);
    let mut renewed = claude_acct("active@example.com", "new-at", "new-rt", 2_000);
    renewed.live_write_pending = Some(crate::logging::token_fingerprint("new-rt"));
    with_active_claude(&renewed, &old, || {
        refresh_provider_active_account(CLAUDE_SLUG);
        let a = stored_claude("active@example.com");
        assert_eq!(
            a.refresh_token, "new-rt",
            "renewal was reverted to the slot"
        );
        assert_eq!(a.live_write_pending, None, "marker not cleared");
        assert_eq!(
            claude_slot_blob(),
            renewed.secret_blob,
            "slot not rewritten"
        );
    });
    // A marker for some OTHER refresh token is stale: adopt the slot.
    let mut other = claude_acct("active@example.com", "new-at", "new-rt", 2_000);
    other.live_write_pending = Some(crate::logging::token_fingerprint("older-rt"));
    let vendor = claude_acct("active@example.com", "v-at", "v-rt", 1_000);
    with_active_claude(&other, &vendor, || {
        refresh_provider_active_account(CLAUDE_SLUG);
        assert_eq!(stored_claude("active@example.com").refresh_token, "v-rt");
    });
}

#[test]
fn unchanged_drain_retry_does_not_resave_state() {
    let _cfg = crate::store::ScopedConfigDir::new();
    let mut provider = MockActiveSlotProvider::new("live");
    provider.client_running = true;
    let slug = provider.provider_id();
    let mut state = State::default();
    state.upsert_provider_account(slug, codex_account("a@e.com", None));
    state.upsert_provider_account(slug, codex_account("b@e.com", None));
    state.provider_accounts_mut(slug).active = Some("a@e.com".into());
    state.save().unwrap();
    let status = provider.client_status().unwrap();
    assert!(!locked_prepare_handoff(&provider, &status, &mut state, "b@e.com", true).unwrap());
    let backups = || {
        std::fs::read_dir(crate::store::config_dir().unwrap().join("backups"))
            .map(|d| d.count())
            .unwrap_or(0)
    };
    let before = backups();
    let mut again = State::load().unwrap();
    assert!(!locked_prepare_handoff(&provider, &status, &mut again, "b@e.com", true).unwrap());
    assert_eq!(backups(), before, "an unchanged retry rotated a backup");
}
