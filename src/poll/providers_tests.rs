use super::*;
use crate::providers::trait_def::PlanStatus;
use crate::store::{CachedUsage, State};
use crate::test_support::codex_account;

#[test]
fn delayed_usage_cannot_replace_new_login_or_newer_observation() {
    let _cfg = crate::store::ScopedConfigDir::new();
    let mut original = codex_account("account@example.com", None);
    original.identity_email = Some(original.key.clone());
    original.secret_blob = "original-generation".into();
    let stale_usage = CachedUsage {
        session_pct: Some(90.0),
        fetched_at: 10,
        ..Default::default()
    };
    let stale_plan = PlanStatus {
        label: Some("old-plan".into()),
        active: false,
    };
    for change in ["login", "cache", "plan"] {
        let mut newer = original.clone();
        match change {
            "login" => {
                newer.secret_blob = "renewed-generation".into();
                newer.access_token = "renewed-access".into();
            }
            "cache" => {
                newer.cached_usage = Some(CachedUsage {
                    session_pct: Some(5.0),
                    fetched_at: 20,
                    ..Default::default()
                })
            }
            "plan" => newer.plan = Some("new-plan".into()),
            _ => unreachable!(),
        }
        let mut state = State::load().unwrap_or_default();
        state.upsert_provider_account("codex", newer.clone());
        state.save().unwrap();
        assert!(
            !persist_provider_observation(
                "codex",
                &original,
                Some(&stale_usage),
                Some(&stale_plan),
                None,
            )
            .unwrap(),
            "stale {change} result was accepted"
        );
        let saved = State::load().unwrap();
        let current = saved.find_provider_account("codex", &original.key).unwrap();
        assert_eq!(current.secret_blob, newer.secret_blob);
        assert_eq!(current.cached_usage, newer.cached_usage);
        assert_eq!(current.plan, newer.plan);
        assert!(!current.no_subscription);
    }
    // The result can still update its own unchanged account while another
    // account is selected; switching accounts must not throw away useful usage.
    let mut state = State::load().unwrap();
    state.upsert_provider_account("codex", original.clone());
    state.provider_accounts_mut("codex").active = Some("other@example.com".into());
    state.save().unwrap();
    assert!(
        persist_provider_observation("codex", &original, Some(&stale_usage), None, None).unwrap()
    );
    assert_eq!(
        State::load()
            .unwrap()
            .find_provider_account("codex", &original.key)
            .unwrap()
            .cached_usage
            .as_ref(),
        Some(&stale_usage)
    );
}

// Ported from the Claude poll's `merge_poll_update`: the generic merge keeps
// the login-expiry warning and takes the poll's notification state.
#[test]
fn poll_merge_keeps_the_expiry_warning_and_takes_new_notification_state() {
    let _cfg = crate::store::ScopedConfigDir::new();
    let mut stored = crate::test_support::claude_account("m@e.com", 3_600_000);
    stored.notif_state.login_expiry_warned = Some(42);
    let mut state = State::default();
    state.upsert_provider_account(crate::providers::CLAUDE_SLUG, stored.clone());
    state.save().unwrap();
    let ns = crate::notifications::NotifState {
        pace_fired_this_window: true,
        ..Default::default()
    };
    let fresh = crate::test_support::cu(50.0, 50.0, 0);
    assert!(persist_provider_observation(
        crate::providers::CLAUDE_SLUG,
        &stored,
        Some(&fresh),
        None,
        Some(&ns)
    )
    .unwrap());
    let st = State::load().unwrap();
    let a = st
        .find_provider_account(crate::providers::CLAUDE_SLUG, "m@e.com")
        .unwrap();
    assert_eq!(a.cached_usage.as_ref(), Some(&fresh));
    assert_eq!(a.notif_state.login_expiry_warned, Some(42));
    assert!(a.notif_state.pace_fired_this_window);
}

#[test]
fn poll_merge_replaces_a_reading_stamped_in_the_future() {
    // Stored under a clock that was 3 h ahead, then corrected: a genuine new
    // reading must replace it, not be refused for the whole offset.
    let _cfg = crate::store::ScopedConfigDir::new();
    let now = chrono::Utc::now().timestamp();
    let mut stored = crate::test_support::claude_account("m@e.com", 3_600_000);
    stored.cached_usage = Some(crate::test_support::cu_at(10.0, 10.0, now + 3 * 3600));
    let mut state = State::default();
    state.upsert_provider_account(crate::providers::CLAUDE_SLUG, stored.clone());
    state.save().unwrap();
    let fresh = crate::test_support::cu_at(50.0, 50.0, now);
    assert!(persist_provider_observation(
        crate::providers::CLAUDE_SLUG,
        &stored,
        Some(&fresh),
        None,
        None
    )
    .unwrap());
    assert_eq!(
        State::load()
            .unwrap()
            .find_provider_account(crate::providers::CLAUDE_SLUG, "m@e.com")
            .unwrap()
            .cached_usage
            .as_ref()
            .unwrap()
            .fetched_at,
        now
    );
}
