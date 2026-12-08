use super::*;
use crate::cli::capture::capture_current_generic;
use crate::poll::plan::SUBSCRIPTION_RECHECK_SECS;
use crate::poll::providers::refresh_provider_usage_caches;
use crate::poll::MAX_LOCKED_STALENESS_SECS;
use crate::providers::CLAUDE_SLUG;
use crate::rows::row_from_provider_account;
use crate::store::{CachedUsage, State};
use crate::switching::provider::switch_to_provider_account;
use crate::test_support::{
    account_with_cache, at_stable_second, claude_account_with_identity, codex_account,
    codex_auth_json, cu, cu_at, escalation_test_email, fetches, hit_count, prime_active_account,
    run_refresh, seed_claude_state, spawn_mock_usage_server, uniq, usage_at, with_claude_home, Fx,
    POLL_ACTIVE_LOCK,
};
use crate::watch::cadence::WATCH_INTERVAL_SECS;
use chrono::{Duration, Utc};

/// The fetch-tracker key of a Claude account.
fn claude_tracker(email: &str) -> String {
    fetch_tracker_key(CLAUDE_SLUG, email)
}

// --- v0.8.5: active account gets the request budget; inactive backs off alone ---

#[test]
fn inactive_fetch_backoff_doubles_from_floor_and_caps() {
    assert_eq!(inactive_fetch_backoff_secs(1), INACTIVE_FETCH_FLOOR_SECS);
    assert_eq!(
        inactive_fetch_backoff_secs(2),
        INACTIVE_FETCH_FLOOR_SECS * 2
    );
    assert_eq!(
        inactive_fetch_backoff_secs(3),
        INACTIVE_FETCH_FLOOR_SECS * 4
    );
    assert_eq!(
        inactive_fetch_backoff_secs(4),
        INACTIVE_FETCH_MAX_BACKOFF_SECS
    );
    assert_eq!(
        inactive_fetch_backoff_secs(u32::MAX),
        INACTIVE_FETCH_MAX_BACKOFF_SECS
    );
}

#[test]
fn inactive_fetch_failure_sets_backoff_and_success_clears_it() {
    let email = escalation_test_email("inactive-backoff");
    let now_ts = 1_000_000;
    record_inactive_fetch_failure(&email, now_ts);
    record_inactive_fetch_failure(&email, now_ts);
    let t = get_usage_fetch_tracker(&email);
    assert_eq!(t.consecutive_failures, 2);
    assert_eq!(
        t.backoff_until_ts,
        Some(now_ts + inactive_fetch_backoff_secs(2) as i64)
    );
    record_usage_fetch_success(&email);
    let t = get_usage_fetch_tracker(&email);
    assert_eq!(t.consecutive_failures, 0);
    assert_eq!(t.backoff_until_ts, None);
    reset_usage_fetch_tracker(&email);
}

/// The v0.8.5 incident: a 429 on an INACTIVE account set the global
/// `rate_limited` flag, pushing the loop to 1200s so the active account ran
/// out between polls. Now it must not slow the loop, and must back that
/// account off on its own so the next cycle doesn't fetch it again.
#[test]
fn inactive_429_does_not_rate_limit_loop_and_backs_off_that_account() {
    let email = escalation_test_email("inactive-429");
    let tracker = claude_tracker(&email);
    let pass = || {
        run_refresh(
            Fx::new(vec![account_with_cache(&email, None)], None).status(429, ""),
            |out, hits, _| (out.rate_limited.contains(CLAUDE_SLUG), hits),
        )
    };
    let (first_limited, first_hits) = pass();
    let (second_limited, second_hits) = pass();

    assert!(
        !first_limited,
        "an inactive 429 must not slow the global loop"
    );
    assert!(!second_limited);
    assert_eq!(first_hits, 1);
    assert_eq!(
        second_hits, 0,
        "the backed-off inactive account must not be re-fetched next cycle"
    );
    assert!(get_usage_fetch_tracker(&tracker).backoff_until_ts.is_some());
    reset_usage_fetch_tracker(&tracker);
}

#[test]
fn fetch_tracker_keys_are_namespaced_per_provider() {
    assert_eq!(fetch_tracker_key(CLAUDE_SLUG, "a@e.com"), "claude/a@e.com");
    assert_eq!(fetch_tracker_key("codex", "a@e.com"), "codex/a@e.com");
}

#[test]
fn subscription_check_is_claimed_once_per_recheck_window() {
    let email = escalation_test_email("claim");
    let t0 = 1_000_000;
    assert!(claim_subscription_check(&email, t0, false), "first is due");
    assert!(!claim_subscription_check(&email, t0 + 1, false));
    let edge = SUBSCRIPTION_RECHECK_SECS as i64;
    assert!(!claim_subscription_check(&email, t0 + edge - 1, false));
    // A forced check is always due, even right after one.
    assert!(claim_subscription_check(&email, t0 + 2, true));
    // ...and restarts the window from the forced check.
    assert!(!claim_subscription_check(&email, t0 + 2 + edge - 1, false));
    assert!(claim_subscription_check(&email, t0 + 2 + edge, false));
    reset_usage_fetch_tracker(&email);
}

#[test]
fn clearing_inactive_backoff_keeps_the_429_count() {
    let email = escalation_test_email("clear-backoff");
    record_usage_fetch_429(&email);
    record_inactive_fetch_failure(&email, 1_000);
    record_inactive_fetch_failure(&email, 1_000);
    let t = get_usage_fetch_tracker(&email);
    assert_eq!(t.consecutive_failures, 2);
    assert!(t.backoff_until_ts.is_some());
    clear_inactive_fetch_backoff(&email);
    let t = get_usage_fetch_tracker(&email);
    assert_eq!(t.consecutive_failures, 0);
    assert_eq!(t.backoff_until_ts, None);
    assert_eq!(t.consecutive_429s, 1);
    // An account never seen is a no-op, not an entry.
    clear_inactive_fetch_backoff(&escalation_test_email("never-seen"));
    reset_usage_fetch_tracker(&email);
}

#[test]
fn non_429_error_only_resets_an_existing_counter() {
    let email = escalation_test_email("non429");
    record_usage_fetch_429(&email);
    record_usage_fetch_429(&email);
    assert_eq!(get_usage_fetch_tracker(&email).consecutive_429s, 2);
    record_usage_fetch_non_429(&email);
    assert_eq!(get_usage_fetch_tracker(&email).consecutive_429s, 0);
    reset_usage_fetch_tracker(&email);
}

#[test]
fn switching_codex_resets_the_tracker_of_the_account_left_behind_only() {
    let _cfg = crate::store::ScopedConfigDir::new();
    let dir = tempfile::tempdir().unwrap();
    crate::env_lock::scoped_env_var("CODEX_HOME", Some(dir.path().to_str().unwrap()), || {
        for (who, at, rt) in [("a", "at-a", "rt-a"), ("b", "at-b", "rt-b")] {
            let blob = codex_auth_json(&format!("{who}@example.com"), 4_000_000_000, at, rt);
            std::fs::write(dir.path().join("auth.json"), blob).unwrap();
            capture_current_generic("codex").unwrap();
        }
        let ka = fetch_tracker_key("codex", "a@example.com");
        let kb = fetch_tracker_key("codex", "b@example.com");
        record_usage_fetch_429(&ka);
        record_usage_fetch_429(&kb);
        // b is active; moving to a forgets b's 429s, not a's.
        switch_to_provider_account("codex", "a@example.com", false).unwrap();
        assert_eq!(get_usage_fetch_tracker(&kb).consecutive_429s, 0);
        assert_eq!(get_usage_fetch_tracker(&ka).consecutive_429s, 1);
        // Re-selecting the active account is not a departure.
        switch_to_provider_account("codex", "a@example.com", false).unwrap();
        assert_eq!(get_usage_fetch_tracker(&ka).consecutive_429s, 1);
        reset_usage_fetch_tracker(&ka);
        reset_usage_fetch_tracker(&kb);
    });
}

/// A session-locked reading (100% until a reset three hours out), `age` old.
fn cu_locked(age: i64) -> CachedUsage {
    let mut c = cu(100.0, 10.0, age);
    c.session_reset = Some((Utc::now() + Duration::hours(3)).to_rfc3339());
    c
}

#[test]
fn skipping_is_decided_per_poll_not_remembered_by_the_subscription_throttle() {
    let email = uniq("repoll");
    let tracker = claude_tracker(&email);
    let pass = || {
        fetches(
            Fx::new(
                vec![account_with_cache(&email, Some(cu(10.0, 10.0, 2000)))],
                None,
            )
            .status(500, ""),
        )
    };
    assert_eq!(pass(), 1);
    // The failure put the account in backoff; forget that and poll again.
    // Nothing else stands in the way of fetching it again.
    clear_inactive_fetch_backoff(&tracker);
    assert_eq!(pass(), 1);
    reset_usage_fetch_tracker(&tracker);
}

#[test]
fn locked_inactive_accounts_are_skipped_until_stale_or_forced() {
    let e = uniq("locked");
    let one = |cache: CachedUsage, force: bool| {
        let fx = Fx::new(vec![account_with_cache(&e, Some(cache))], None);
        fetches(if force { fx.force() } else { fx })
    };
    let hour = 3600;
    // Locked until a reset hours away, read 5h ago: nothing to learn.
    assert_eq!(one(cu_locked(5 * hour), false), 0);
    // The same account read 13h ago may have been reset early: look again.
    assert_eq!(one(cu_locked(13 * hour), false), 1);
    // A manual refresh always looks.
    assert_eq!(one(cu_locked(5 * hour), true), 1);
    // Not locked, merely old: polled.
    assert_eq!(one(cu(10.0, 10.0, 5 * hour), false), 1);
    reset_usage_fetch_tracker(&claude_tracker(&e));
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "reads or writes the OS secret store, which is only hermetic (in-memory) on macOS"
)]
fn the_active_account_is_polled_even_when_it_looks_locked() {
    // Flipped for auto-swap v2 (design §5.7, R3-B2): an lb-blocked active
    // account is NOT polled — its full reading is a lower bound valid until
    // the window resets. It is read again once the window is reset-pending,
    // at the 12 h staleness cap, or on a forced refresh.
    let e = uniq("locked-active");
    let one = |cache: CachedUsage, force: bool| {
        let fx = Fx::new(vec![account_with_cache(&e, Some(cache))], Some(&e));
        fetches(if force { fx.force() } else { fx })
    };
    assert_eq!(one(cu_locked(5 * 3600), false), 0, "lb-blocked: not polled");
    assert_eq!(one(cu_locked(13 * 3600), false), 1, "past the 12 h cap");
    assert_eq!(
        one(cu_locked(5 * 3600), true),
        1,
        "a forced refresh reads it"
    );
    let mut pending = cu_locked(5 * 3600);
    pending.session_reset = Some((Utc::now() - Duration::seconds(30)).to_rfc3339());
    assert_eq!(one(pending, false), 1, "reset-pending: read at once");
    reset_usage_fetch_tracker(&claude_tracker(&e));
}

#[test]
fn inactive_accounts_wait_out_their_floor_and_their_failure_backoff() {
    let e = uniq("floor");
    let one =
        |cache: CachedUsage| fetches(Fx::new(vec![account_with_cache(&e, Some(cache))], None));
    let floor = INACTIVE_FETCH_FLOOR_SECS as i64;
    assert_eq!(one(cu(10.0, 10.0, floor - 300)), 0, "read 5 minutes ago");
    assert_eq!(one(cu(10.0, 10.0, floor + 100)), 1, "past the floor");
    // A clock that ran backwards (reading from the future) is not "fresh".
    assert_eq!(one(cu(10.0, 10.0, -100)), 1);
    // A reset crossed since the reading: recheck at once.
    let mut crossed = cu(10.0, 10.0, 300);
    crossed.weekly_reset = Some((Utc::now() - Duration::seconds(100)).to_rfc3339());
    assert_eq!(one(crossed), 1);
    // Failure backoff holds a stale account off...
    record_inactive_fetch_failure(&claude_tracker(&e), Utc::now().timestamp());
    assert_eq!(one(cu(10.0, 10.0, floor + 100)), 0);
    // ...unless a reset crossing makes its reading untrustworthy.
    let mut crossed = cu(10.0, 10.0, floor + 100);
    crossed.weekly_reset = Some((Utc::now() - Duration::seconds(100)).to_rfc3339());
    assert_eq!(one(crossed), 1);
    reset_usage_fetch_tracker(&claude_tracker(&e));
    // Once the backoff has lapsed it is polled again.
    record_inactive_fetch_failure(&claude_tracker(&e), Utc::now().timestamp() - 10_000);
    assert_eq!(one(cu(10.0, 10.0, floor + 100)), 1);
    reset_usage_fetch_tracker(&claude_tracker(&e));
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "reads or writes the OS secret store, which is only hermetic (in-memory) on macOS"
)]
fn the_active_account_follows_its_own_tier_not_the_inactive_floor() {
    let e = uniq("active-floor");
    let one = |cache: CachedUsage, fx: fn(Fx) -> Fx| {
        fetches(fx(Fx::new(
            vec![account_with_cache(&e, Some(cache))],
            Some(&e),
        )))
    };
    let same = |fx: Fx| fx;
    // 93% of a 95% trigger polls every 30s: a 5-minute-old reading is stale
    // even though an inactive account would still be inside its floor.
    assert_eq!(one(cu(93.0, 10.0, 300), same), 1);
    // A comfortable account polls every 3 minutes.
    assert_eq!(one(cu(10.0, 10.0, 10), same), 0);
    assert_eq!(one(cu(10.0, 10.0, 1000), same), 1);
    // Reading from the future is not fresh.
    assert_eq!(one(cu(10.0, 10.0, -100), same), 1);
    // Manual refresh and the first poll after a switch bypass the floor.
    assert_eq!(one(cu(10.0, 10.0, 10), Fx::force), 1);
    assert_eq!(one(cu(10.0, 10.0, 10), Fx::just_switched), 1);
    // So does a crossed reset.
    let mut crossed = cu(10.0, 10.0, 10);
    crossed.weekly_reset = Some((Utc::now() - Duration::seconds(5)).to_rfc3339());
    crossed.fetched_at = Utc::now().timestamp() - 60;
    assert_eq!(one(crossed, same), 1);
    reset_usage_fetch_tracker(&claude_tracker(&e));
}

/// `(token-endpoint, usage-endpoint)` requests made by one
/// `refresh_provider_usage_caches` pass over Codex `accounts`. Separate mock
/// servers, so a refresh POST and a usage GET can never be mistaken for each other.
fn codex_gate_split(
    accounts: Vec<crate::store::ProviderAccount>,
    active: Option<&str>,
    force: bool,
) -> (usize, usize) {
    let (token, usage, _) = codex_gate_with(accounts, active, force, |_| {});
    (token, usage)
}

/// [`codex_gate_split`] with `seed` applied to the saved state first, also
/// returning the state the pass left behind.
fn codex_gate_with(
    accounts: Vec<crate::store::ProviderAccount>,
    active: Option<&str>,
    force: bool,
    seed: impl FnOnce(&mut State),
) -> (usize, usize, State) {
    let _cfg = crate::store::ScopedConfigDir::new();
    let (token_url, token_hits) = spawn_mock_usage_server(500, String::new());
    let (usage_url, usage_hits) = spawn_mock_usage_server(500, String::new());
    let mut st = State::default();
    for a in accounts {
        st.upsert_provider_account("codex", a);
    }
    st.provider_accounts_mut("codex").active = active.map(str::to_string);
    seed(&mut st);
    st.save().unwrap();
    crate::env_lock::scoped_env_var(
        "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
        Some(&format!("{token_url}/oauth/token")),
        || {
            crate::endpoints::set_test_override(
                crate::endpoints::Endpoint::CodexUsage,
                Some(&format!("{usage_url}/usage")),
            );
            refresh_provider_usage_caches(force, 95.0);
            crate::endpoints::set_test_override(crate::endpoints::Endpoint::CodexUsage, None);
        },
    );
    (
        hit_count(&token_hits),
        hit_count(&usage_hits),
        State::load().unwrap(),
    )
}

/// Total requests (token + usage) made by one pass: either proves the account
/// passed its scheduling gates.
fn codex_gate(
    accounts: Vec<crate::store::ProviderAccount>,
    active: Option<&str>,
    force: bool,
) -> usize {
    let (token, usage) = codex_gate_split(accounts, active, force);
    token + usage
}

fn codex_one(key: &str, cache: CachedUsage, active: bool, force: bool) -> usize {
    codex_gate(
        vec![codex_account(key, Some(cache))],
        active.then_some(key),
        force,
    )
}

#[test]
fn codex_account_past_every_skip_rule_gets_its_token_refreshed() {
    let k = uniq("codex-basic");
    assert_eq!(codex_one(&k, cu(10.0, 10.0, 2000), false, false), 1);
    // The one request is the token refresh, not a usage call with a stale token;
    // the active account reaches usage directly and never spends its grant.
    let acct = || codex_account(&k, Some(cu(10.0, 10.0, 2000)));
    assert_eq!(codex_gate_split(vec![acct()], None, false), (1, 0));
    assert_eq!(codex_gate_split(vec![acct()], Some(&k), false), (0, 1));
    // A token inside the refresh skew counts as due, an unexpired one beyond it
    // would not (that case needs the real endpoint, so only the edge is pinned).
    let mut soon = codex_account(&k, Some(cu(10.0, 10.0, 2000)));
    soon.expires_at = Utc::now().timestamp() + 100;
    assert_eq!(codex_gate(vec![soon], None, false), 1);
    reset_usage_fetch_tracker(&fetch_tracker_key("codex", &k));
}

#[test]
fn codex_dead_logins_are_never_polled() {
    let k = uniq("codex-dead");
    let mut flagged = codex_account(&k, Some(cu(10.0, 10.0, 2000)));
    flagged.needs_relogin = true;
    assert_eq!(codex_gate(vec![flagged], Some(&k), true), 0);
}

#[test]
fn codex_lapsed_accounts_are_rechecked_once_per_window_or_when_forced() {
    let k = uniq("codex-lapsed");
    let lapsed = |key: &str| {
        let mut a = codex_account(key, Some(cu(10.0, 10.0, 2000)));
        a.no_subscription = true;
        a
    };
    let tracker = fetch_tracker_key("codex", &k);
    // First look is due...
    assert_eq!(codex_gate(vec![lapsed(&k)], None, false), 1);
    // ...and then it is throttled for the recheck window.
    assert_eq!(codex_gate(vec![lapsed(&k)], None, false), 0);
    // A manual refresh is always due.
    assert_eq!(codex_gate(vec![lapsed(&k)], None, true), 1);
    reset_usage_fetch_tracker(&tracker);
}

#[test]
fn codex_locked_accounts_wait_for_their_reset_unless_stale_or_forced() {
    let k = uniq("codex-locked");
    let hour = 3600;
    assert_eq!(codex_one(&k, cu_locked(5 * hour), false, false), 0);
    assert_eq!(codex_one(&k, cu_locked(13 * hour), false, false), 1);
    assert_eq!(codex_one(&k, cu_locked(5 * hour), false, true), 1);
    assert_eq!(codex_one(&k, cu(10.0, 10.0, 5 * hour), false, false), 1);
}

#[test]
fn a_renewed_locked_account_is_fetched_on_the_next_poll() {
    let e = uniq("renewed-locked");
    let one = || {
        fetches(Fx::new(
            vec![account_with_cache(&e, Some(cu_locked(5 * 3600)))],
            None,
        ))
    };
    assert_eq!(one(), 0, "locked: skipped");
    note_refresh_error(
        &claude_tracker(&e),
        Some("usage fetch failed: auth error".into()),
    );
    record_inactive_fetch_failure(&claude_tracker(&e), Utc::now().timestamp());
    note_login_renewed(&claude_tracker(&e));
    // The renewal clears the old error and backoff at once...
    assert_eq!(last_refresh_error(&claude_tracker(&e)), None);
    assert_eq!(
        get_usage_fetch_tracker(&claude_tracker(&e)).backoff_until_ts,
        None
    );
    // ...and the next poll fetches it despite the lock, once.
    assert_eq!(one(), 1, "renewed: fetched");
    clear_inactive_fetch_backoff(&claude_tracker(&e));
    assert_eq!(one(), 0, "then the lock is trusted again");
    reset_usage_fetch_tracker(&claude_tracker(&e));
}

#[test]
fn a_renewed_locked_codex_account_is_fetched_and_its_old_error_cleared() {
    let k = uniq("codex-renewed");
    let tracker = fetch_tracker_key("codex", &k);
    assert_eq!(codex_one(&k, cu_locked(5 * 3600), false, false), 0);
    note_refresh_error(&tracker, Some("usage fetch failed: auth error".into()));
    record_inactive_fetch_failure(&tracker, Utc::now().timestamp());
    note_login_renewed(&tracker);
    assert_eq!(last_refresh_error(&tracker), None);
    assert_eq!(codex_one(&k, cu_locked(5 * 3600), false, false), 1);
    clear_inactive_fetch_backoff(&tracker);
    assert_eq!(codex_one(&k, cu_locked(5 * 3600), false, false), 0);
    reset_usage_fetch_tracker(&tracker);
}

#[test]
fn a_renewal_saved_by_another_process_is_fetched_once_and_forgotten() {
    // `usagio renew` runs beside the menu-bar app: its renewal reaches the
    // poller through state.json, not this process's memory.
    let k = uniq("codex-renewed-elsewhere");
    let tracker = fetch_tracker_key("codex", &k);
    note_refresh_error(&tracker, Some("usage fetch failed: auth error".into()));
    let acct = || vec![codex_account(&k, Some(cu_locked(5 * 3600)))];
    let marked = |st: &mut State| {
        st.renewed_logins.insert(tracker.clone());
    };
    let (token, usage, after) = codex_gate_with(acct(), None, false, marked);
    assert_eq!(
        token + usage,
        1,
        "renewed elsewhere: fetched despite the lock"
    );
    assert!(after.renewed_logins.is_empty(), "the mark is taken");
    // The old error is gone (the mock's failed token refresh may leave its own).
    assert_ne!(
        last_refresh_error(&tracker).as_deref(),
        Some("usage fetch failed: auth error")
    );
    reset_usage_fetch_tracker(&tracker);
}

#[test]
fn a_renewal_mark_is_taken_even_by_a_forced_poll() {
    let k = uniq("codex-renewed-forced");
    let tracker = fetch_tracker_key("codex", &k);
    let marked = |st: &mut State| {
        st.renewed_logins.insert(tracker.clone());
    };
    let acct = vec![codex_account(&k, Some(cu_locked(5 * 3600)))];
    let (_, _, after) = codex_gate_with(acct, None, true, marked);
    assert!(after.renewed_logins.is_empty());
    reset_usage_fetch_tracker(&tracker);
}

#[test]
fn a_failed_renew_is_remembered_until_a_sign_in_succeeds() {
    let k = fetch_tracker_key("codex", &uniq("codex-renew-failed"));
    assert_eq!(login_failure(&k), None);
    note_login_failed(&k, Some("connection dropped".into()));
    assert_eq!(login_failure(&k).as_deref(), Some("connection dropped"));
    note_login_renewed(&k);
    assert_eq!(login_failure(&k), None);
    assert!(take_login_renewed(&k));
}

#[test]
fn codex_inactive_accounts_wait_out_their_floor_and_failure_backoff() {
    let k = uniq("codex-floor");
    let tracker = fetch_tracker_key("codex", &k);
    let floor = INACTIVE_FETCH_FLOOR_SECS as i64;
    let one = |c: CachedUsage| codex_one(&k, c, false, false);
    assert_eq!(one(cu(10.0, 10.0, floor - 300)), 0);
    assert_eq!(one(cu(10.0, 10.0, floor + 100)), 1);
    assert_eq!(one(cu(10.0, 10.0, -100)), 1);
    let crossed = |age: i64| {
        let mut c = cu(10.0, 10.0, age);
        c.weekly_reset = Some((Utc::now() - Duration::seconds(100)).to_rfc3339());
        c
    };
    assert_eq!(one(crossed(300)), 1);
    record_inactive_fetch_failure(&tracker, Utc::now().timestamp());
    assert_eq!(one(cu(10.0, 10.0, floor + 100)), 0);
    assert_eq!(one(crossed(floor + 100)), 1);
    reset_usage_fetch_tracker(&tracker);
    record_inactive_fetch_failure(&tracker, Utc::now().timestamp() - 10_000);
    assert_eq!(one(cu(10.0, 10.0, floor + 100)), 1);
    reset_usage_fetch_tracker(&tracker);
}

#[test]
fn codex_active_account_follows_its_tier() {
    let k = uniq("codex-active");
    let one = |c: CachedUsage, force: bool| {
        reset_usage_fetch_tracker(&fetch_tracker_key("codex", &k));
        // Not a freshly switched account: the v2 skip applies.
        note_polled_provider_active("codex", Some(&k));
        codex_one(&k, c, true, force)
    };
    assert_eq!(one(cu(93.0, 10.0, 300), false), 1, "93% polls every 30s");
    assert_eq!(one(cu(10.0, 10.0, 10), false), 0);
    assert_eq!(one(cu(10.0, 10.0, 1000), false), 1);
    assert_eq!(one(cu(10.0, 10.0, -100), false), 1);
    assert_eq!(one(cu(10.0, 10.0, 10), true), 1);
    let mut crossed = cu(10.0, 10.0, 60);
    crossed.weekly_reset = Some((Utc::now() - Duration::seconds(5)).to_rfc3339());
    assert_eq!(one(crossed, false), 1);
}

#[test]
fn claude_inactive_boundaries_are_exact() {
    let e = uniq("boundary");
    let floor = INACTIVE_FETCH_FLOOR_SECS as i64;
    let run = |cache: &dyn Fn(i64) -> CachedUsage, prep: &dyn Fn(i64)| {
        at_stable_second(|t0| {
            reset_usage_fetch_tracker(&claude_tracker(&e));
            prep(t0);
            fetches(Fx::new(vec![account_with_cache(&e, Some(cache(t0)))], None))
        })
    };
    let nothing = |_: i64| {};
    // A reading exactly one floor old is due again.
    assert_eq!(run(&|t| cu_at(10.0, 10.0, t - floor), &nothing), 1);
    assert_eq!(run(&|t| cu_at(10.0, 10.0, t - floor + 1), &nothing), 0);
    // A backoff that ends exactly now is over.
    let until_now = |t0: i64| {
        record_inactive_fetch_failure(
            &claude_tracker(&e),
            t0 - inactive_fetch_backoff_secs(1) as i64,
        );
    };
    assert_eq!(run(&|t| cu_at(10.0, 10.0, t - 2000), &until_now), 1);
    // A locked reading exactly 12h old is still trusted; one second older is not.
    let locked = |age: i64| {
        move |t: i64| {
            let mut c = cu_at(100.0, 10.0, t - age);
            c.session_reset = Some((Utc::now() + Duration::hours(3)).to_rfc3339());
            c
        }
    };
    assert_eq!(run(&locked(MAX_LOCKED_STALENESS_SECS), &nothing), 0);
    assert_eq!(run(&locked(MAX_LOCKED_STALENESS_SECS + 1), &nothing), 1);
    reset_usage_fetch_tracker(&claude_tracker(&e));
}

#[test]
fn codex_boundaries_are_exact() {
    let k = uniq("codex-boundary");
    let tracker = fetch_tracker_key("codex", &k);
    let floor = INACTIVE_FETCH_FLOOR_SECS as i64;
    let inactive = |cache: &dyn Fn(i64) -> CachedUsage, prep: &dyn Fn(i64)| {
        at_stable_second(|t0| {
            reset_usage_fetch_tracker(&tracker);
            prep(t0);
            codex_one(&k, cache(t0), false, false)
        })
    };
    let nothing = |_: i64| {};
    assert_eq!(inactive(&|t| cu_at(10.0, 10.0, t - floor), &nothing), 1);
    assert_eq!(inactive(&|t| cu_at(10.0, 10.0, t - floor + 1), &nothing), 0);
    let until_now = |t0: i64| {
        record_inactive_fetch_failure(&tracker, t0 - inactive_fetch_backoff_secs(1) as i64);
    };
    assert_eq!(inactive(&|t| cu_at(10.0, 10.0, t - 2000), &until_now), 1);
    let locked = |age: i64| {
        move |t: i64| {
            let mut c = cu_at(100.0, 10.0, t - age);
            c.session_reset = Some((Utc::now() + Duration::hours(3)).to_rfc3339());
            c
        }
    };
    assert_eq!(inactive(&locked(MAX_LOCKED_STALENESS_SECS), &nothing), 0);
    assert_eq!(
        inactive(&locked(MAX_LOCKED_STALENESS_SECS + 1), &nothing),
        1
    );
    // The active account is due exactly one interval after its reading.
    let base = WATCH_INTERVAL_SECS as i64;
    let active = |age: i64| {
        at_stable_second(|t0| {
            reset_usage_fetch_tracker(&tracker);
            codex_one(&k, cu_at(10.0, 10.0, t0 - age), true, false)
        })
    };
    assert_eq!(active(base), 1);
    assert_eq!(active(base - 1), 0);
    reset_usage_fetch_tracker(&tracker);
}

#[test]
fn claude_self_switch_keeps_the_usage_fetch_tracker() {
    let _poll = POLL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let email = "selfswitch-tracker@e.com";
    with_claude_home(email, |_| {
        let acct = claude_account_with_identity(email, 3_600_000);
        prime_active_account(&acct);
        seed_claude_state(vec![acct], Some(email));
        let tracker = claude_tracker(email);
        record_usage_fetch_429(&tracker);
        switch_to_provider_account(CLAUDE_SLUG, email, false).unwrap();
        assert_eq!(get_usage_fetch_tracker(&tracker).consecutive_429s, 1);
        reset_usage_fetch_tracker(&tracker);
    });
}

#[test]
fn note_polled_provider_active_reports_only_a_change_per_slug() {
    let slug = "polled-active-test";
    assert!(note_polled_provider_active(slug, Some("a")));
    assert!(!note_polled_provider_active(slug, Some("a")));
    assert!(note_polled_provider_active(slug, Some("b")));
    assert!(!note_polled_provider_active("other-slug-test", None));
    assert!(note_polled_provider_active(slug, None));
}

#[test]
fn freshly_switched_provider_active_bypasses_the_fresh_cache_skip() {
    let k = uniq("codex-just-switched");
    reset_usage_fetch_tracker(&fetch_tracker_key("codex", &k));
    // First poll with this active key: the cache (taken while inactive) is
    // fresh, yet must be re-fetched.
    note_polled_provider_active("codex", Some("someone-else"));
    assert_eq!(codex_one(&k, cu(10.0, 10.0, 10), true, false), 1);
    // Next poll, same active: the normal skip applies again.
    assert_eq!(codex_one(&k, cu(10.0, 10.0, 10), true, false), 0);
}

#[test]
fn a_just_switched_to_locked_codex_account_is_refetched() {
    // Locked in its (pre-switch) cache, but it reset early and the user just
    // switched to it: the active account is never skipped by the lock guard.
    let k = uniq("codex-active-locked");
    reset_usage_fetch_tracker(&fetch_tracker_key("codex", &k));
    note_polled_provider_active("codex", Some("someone-else"));
    assert_eq!(codex_one(&k, cu_locked(2 * 3600), true, false), 1);
    reset_usage_fetch_tracker(&fetch_tracker_key("codex", &k));
}

#[test]
fn a_refresh_failure_reaches_the_row_until_a_fetch_succeeds() {
    let email = uniq("row-refresh-error");
    let tracker = claude_tracker(&email);
    let a = account_with_cache(&email, Some(usage_at(40.0)));
    assert_eq!(row_from_provider_account(CLAUDE_SLUG, &a).error, None);
    note_refresh_error(&tracker, Some("token refresh failed: HTTP 500".into()));
    let row = row_from_provider_account(CLAUDE_SLUG, &a);
    assert_eq!(row.error.as_deref(), Some("token refresh failed: HTTP 500"));
    assert!(row.has_data(), "the cached sample still counts");
    // Each provider's rows read their own namespaced key.
    let mut p = codex_account(&email, None);
    p.cached_usage = Some(usage_at(40.0));
    assert_eq!(row_from_provider_account("codex", &p).error, None);
    note_refresh_error(
        &fetch_tracker_key("codex", &email),
        Some("usage fetch failed: boom".into()),
    );
    assert_eq!(
        row_from_provider_account("codex", &p).error.as_deref(),
        Some("usage fetch failed: boom")
    );
    record_usage_fetch_success(&tracker);
    record_usage_fetch_success(&fetch_tracker_key("codex", &email));
    assert_eq!(row_from_provider_account(CLAUDE_SLUG, &a).error, None);
    assert_eq!(row_from_provider_account("codex", &p).error, None);
}
