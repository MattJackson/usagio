use super::*;
use crate::poll::trackers::{
    fetch_tracker_key, get_usage_fetch_tracker, record_fetch_attempt_failed,
    record_usage_fetch_429, reset_usage_fetch_tracker,
};
use crate::providers::CLAUDE_SLUG;
use crate::store::{CachedUsage, ProviderAccount, State};
use crate::test_support::{
    account_with_cache, claude_account_with_identity, claude_expired, cu, fetches, run_refresh,
    uniq, usage_at, usage_body, Fx,
};
use crate::usage_log;
use chrono::{Duration, Utc};

fn tracker(email: &str) -> String {
    fetch_tracker_key(CLAUDE_SLUG, email)
}

fn stored(email: &str) -> ProviderAccount {
    State::load()
        .unwrap()
        .find_provider_account(CLAUDE_SLUG, email)
        .cloned()
        .unwrap()
}

// ---------------------------------------------------------------------------
// Inactive-account refresh uses the plain network-outside-the-lock path.
// ---------------------------------------------------------------------------

#[test]
fn refresh_usage_cache_still_refreshes_inactive_accounts() {
    let email = uniq("inactive");
    // No account is marked active, so only the inactive refresh path runs.
    let mut fx = Fx::new(vec![claude_account_with_identity(&email, -1_000)], None);
    fx.token = Some((
        200,
        serde_json::json!({
            "access_token": "mock-refreshed-access-token",
            "refresh_token": "mock-refreshed-refresh-token",
            "expires_in": 3600,
        })
        .to_string(),
    ));
    run_refresh(fx, |_, usage_hits, token_hits| {
        assert_eq!(
            token_hits, 1,
            "expected exactly one /token POST for the (only, inactive) account"
        );
        assert_eq!(usage_hits, 1);
        let after = stored(&email);
        assert_eq!(after.access_token, "mock-refreshed-access-token");
        assert_eq!(after.refresh_token, "mock-refreshed-refresh-token");
    });
    reset_usage_fetch_tracker(&tracker(&email));
}

#[test]
fn reset_boundary_invalidates_recent_cache() {
    let now = Utc::now();
    let mut cu = CachedUsage {
        session_pct: Some(0.0),
        weekly_pct: Some(100.0),
        session_reset: None,
        weekly_reset: Some((now - Duration::seconds(5)).to_rfc3339()),
        fetched_at: (now - Duration::seconds(10)).timestamp(),
        ..Default::default()
    };
    assert!(cache_crossed_reset(&cu, now));
    cu.fetched_at = now.timestamp();
    assert!(!cache_crossed_reset(&cu, now));
    cu.weekly_reset = Some((now + Duration::seconds(5)).to_rfc3339());
    assert!(!cache_crossed_reset(&cu, now));
}

#[test]
fn cache_crossed_reset_needs_a_reading_strictly_before_a_reset_that_has_passed() {
    let now = Utc::now();
    let reset = now - Duration::seconds(30);
    let mut cu = usage_at(50.0);
    cu.weekly_reset = Some(reset.to_rfc3339());
    cu.fetched_at = reset.timestamp() - 1;
    assert!(cache_crossed_reset(&cu, now));
    cu.fetched_at = reset.timestamp();
    assert!(!cache_crossed_reset(&cu, now));
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "reads or writes the OS secret store, which is only hermetic (in-memory) on macOS"
)]
fn active_account_is_fetched_first_and_its_429_spares_the_inactive_ones() {
    let inactive = uniq("inactive");
    let active = uniq("active");
    let accounts = || {
        vec![
            account_with_cache(&inactive, Some(cu(10.0, 10.0, 2000))),
            account_with_cache(&active, Some(cu(93.0, 10.0, 1000))),
        ]
    };
    let (rate_limited, hits) = run_refresh(
        Fx::new(accounts(), Some(&active)).status(429, ""),
        |out, hits, _| (out.rate_limited.contains(CLAUDE_SLUG), hits),
    );
    assert!(rate_limited);
    assert_eq!(hits, 1, "only the active account is asked");
    // A forced refresh asks everyone regardless.
    let hits = fetches(Fx::new(accounts(), Some(&active)).status(429, "").force());
    assert_eq!(hits, 2);
    reset_usage_fetch_tracker(&tracker(&inactive));
    reset_usage_fetch_tracker(&tracker(&active));
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "reads or writes the OS secret store, which is only hermetic (in-memory) on macOS"
)]
fn flagged_accounts_are_skipped_unless_they_are_the_active_one() {
    let flagged = uniq("flagged");
    let active = uniq("act");
    let mut f = account_with_cache(&flagged, Some(cu(10.0, 10.0, 2000)));
    f.needs_relogin = true;
    let hits = fetches(Fx::new(
        vec![f, account_with_cache(&active, Some(cu(10.0, 10.0, 2000)))],
        Some(&active),
    ));
    assert_eq!(hits, 1, "a dead inactive login is never polled");
    // The active account is the only way a flag clears: it is adopted and polled.
    let mut a = account_with_cache(&active, Some(cu(10.0, 10.0, 2000)));
    a.needs_relogin = true;
    run_refresh(Fx::new(vec![a], Some(&active)), |_, hits, _| {
        assert_eq!(hits, 1);
        let st = State::load().unwrap();
        assert!(
            !st.find_provider_account(CLAUDE_SLUG, &active)
                .unwrap()
                .needs_relogin
        );
    });
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "reads or writes the OS secret store, which is only hermetic (in-memory) on macOS"
)]
fn fetch_failures_back_off_inactive_accounts_but_never_the_active_one() {
    let inactive = uniq("fail-inactive");
    let active = uniq("fail-active");
    for (status, body) in [(403, ""), (500, ""), (401, "")] {
        let accounts = vec![
            account_with_cache(&inactive, Some(cu(10.0, 10.0, 2000))),
            account_with_cache(&active, Some(cu(10.0, 10.0, 2000))),
        ];
        // A 429 count on each, to see which the failure path touches.
        record_usage_fetch_429(&tracker(&inactive));
        record_usage_fetch_429(&tracker(&active));
        run_refresh(
            Fx::new(accounts, Some(&active)).status(status, body),
            |out, hits, _| {
                assert!(
                    !out.rate_limited.contains(CLAUDE_SLUG),
                    "HTTP {status} is not a rate limit"
                );
                assert_eq!(hits, 2);
            },
        );
        let ti = get_usage_fetch_tracker(&tracker(&inactive));
        assert!(
            ti.backoff_until_ts.is_some(),
            "HTTP {status}: inactive backs off"
        );
        assert_eq!(ti.consecutive_failures, 1);
        assert_eq!(
            ti.consecutive_429s, 0,
            "HTTP {status}: inactive counter reset"
        );
        let ta = get_usage_fetch_tracker(&tracker(&active));
        assert!(
            ta.backoff_until_ts.is_none(),
            "HTTP {status}: active never backs off"
        );
        assert_eq!(ta.consecutive_failures, 0);
        if status == 401 {
            // The active account's token changed under us: wait for the vendor
            // CLI instead of treating it as an error that resets the count.
            assert_eq!(ta.consecutive_429s, 1);
        } else {
            assert_eq!(
                ta.consecutive_429s, 0,
                "HTTP {status}: active counter reset"
            );
        }
        reset_usage_fetch_tracker(&tracker(&inactive));
        reset_usage_fetch_tracker(&tracker(&active));
    }
}

#[test]
fn a_rejected_refresh_grant_flags_the_account_for_relogin() {
    let e = uniq("grant");
    let mut fx = Fx::new(vec![claude_expired(&e)], None);
    fx.token = Some((400, r#"{"error":"invalid_grant"}"#.to_string()));
    run_refresh(fx, |_, usage_hits, token_hits| {
        assert_eq!(token_hits, 1);
        assert_eq!(usage_hits, 0, "no usable token, no usage request");
        assert!(stored(&e).needs_relogin);
    });
}

#[test]
fn a_fetched_reading_is_saved_and_its_notification_state_persisted() {
    let e = uniq("notif");
    let seed_email = e.clone();
    let mut fx = Fx::new(
        vec![account_with_cache(&e, Some(cu(10.0, 10.0, 2000)))],
        None,
    )
    .status(200, &usage_body(96.0, 96.0));
    // The previous history point was well under every threshold.
    fx.before = Some(Box::new(move || {
        usage_log::append(&usage_log::Snapshot {
            ts: Utc::now() - Duration::minutes(10),
            provider: CLAUDE_SLUG.to_string(),
            account: seed_email,
            session_pct: Some(40.0),
            weekly_pct: Some(40.0),
            active_model: None,
            ..Default::default()
        })
        .unwrap();
    }));
    run_refresh(fx, |_, hits, _| {
        assert_eq!(hits, 1);
        let st = State::load().unwrap();
        let a = st.find_provider_account(CLAUDE_SLUG, &e).unwrap();
        assert_eq!(a.cached_usage.as_ref().unwrap().session_pct, Some(96.0));
        // Crossing the thresholds was recorded so it is not announced twice.
        assert_ne!(a.notif_state, crate::notifications::NotifState::default());
    });
}

#[test]
fn replay_rows_carry_the_new_fields_and_old_rows_still_parse() {
    let mut cache = cu(40.0, 80.0, 30);
    cache.weekly_reset = Some((Utc::now() + Duration::days(2)).to_rfc3339());
    let row = replay_row("codex", "x@e.com", &cache, true, "429");
    assert_eq!(row.active, Some(true));
    assert_eq!(row.outcome.as_deref(), Some("429"));
    assert_eq!(row.fetched_at, Some(cache.fetched_at));
    assert!(row.weekly_reset.is_some());
    assert!(!row.is_reading(), "a 429 row repeats the cache");
    let old: usage_log::Snapshot = serde_json::from_str(
        r#"{"ts":"2026-10-01T00:00:00Z","provider":"claude","account":"a","session_pct":1.0}"#,
    )
    .unwrap();
    assert!(old.is_reading());
    assert!(old.outcome.is_none() && old.active.is_none());
}

#[test]
fn v2_active_fetch_skips_an_lb_blocked_active_until_reset_or_stale() {
    let now = Utc::now().timestamp();
    let key = uniq("v2-skip");
    let mut blocked = cu(100.0, 40.0, 30);
    blocked.session_reset = Some((Utc::now() + Duration::hours(2)).to_rfc3339());
    assert_eq!(
        v2_active_fetch_skip(CLAUDE_SLUG, &key, &blocked, 95.0, now),
        Some("lb_blocked")
    );
    blocked.fetched_at = now - MAX_LOCKED_STALENESS_SECS - 1;
    assert_eq!(
        v2_active_fetch_skip(CLAUDE_SLUG, &key, &blocked, 95.0, now),
        None
    );
    // In band: the floor is 60 s, not 30.
    let fresh = cu(10.0, 92.0, 45);
    assert_eq!(
        v2_active_fetch_skip(CLAUDE_SLUG, &key, &fresh, 95.0, now),
        Some("fresh")
    );
    let due = cu(10.0, 92.0, 61);
    assert_eq!(
        v2_active_fetch_skip(CLAUDE_SLUG, &key, &due, 95.0, now),
        None
    );
    // A failed attempt within the provider's interval: honour its backoff.
    record_fetch_attempt_failed(&tracker(&key), now - 10);
    assert_eq!(
        v2_active_fetch_skip(CLAUDE_SLUG, &key, &due, 95.0, now),
        Some("backoff")
    );
    reset_usage_fetch_tracker(&tracker(&key));
}
