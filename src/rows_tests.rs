use super::*;
use crate::providers::claude::usage;
use crate::providers::trait_def::{UsageSnapshot, UsageWindow};
use crate::providers::CLAUDE_SLUG;
use crate::store::ProviderAccount;
use crate::test_support::{claude_account, row};
use chrono::{Duration, Utc};

#[test]
fn row_max_pct_takes_tightest() {
    assert_eq!(row(Some(30.0), Some(70.0)).max_pct(), 70.0);
    assert_eq!(row(Some(90.0), Some(20.0)).max_pct(), 90.0);
}

#[test]
fn row_headroom_is_complement_of_max() {
    assert_eq!(row(Some(30.0), Some(70.0)).headroom(), 30.0);
}

#[test]
fn row_has_data_tracks_fetched_at() {
    assert!(row(Some(10.0), Some(20.0)).has_data());
    let mut r = row(Some(10.0), Some(20.0));
    r.fetched_at = None;
    assert!(!r.has_data());
}

// --- cached_from_usage_snapshot / row_from_provider_account ---

fn window(id: &str, pct: f64, reset: &str) -> UsageWindow {
    UsageWindow {
        id: id.to_string(),
        label: id.to_string(),
        utilization: Some(pct),
        resets_at: Some(
            chrono::DateTime::parse_from_rfc3339(reset)
                .unwrap()
                .with_timezone(&Utc),
        ),
    }
}

#[test]
fn cached_from_usage_snapshot_extracts_windows() {
    // Claude reports its 5h/7d windows as `session`/`weekly`.
    let snap = UsageSnapshot {
        windows: vec![
            window("session", 9.0, "2026-09-05T08:00:00Z"),
            window("weekly", 61.0, "2026-09-09T00:00:00Z"),
        ],
        fetched_at: Utc::now(),
        plan: None,
        reported: Default::default(),
    };
    let c = cached_from_usage_snapshot(&snap);
    assert_eq!(c.session_pct, Some(9.0));
    assert_eq!(c.weekly_pct, Some(61.0));
    let reset = c.session_reset.as_deref().unwrap();
    assert_eq!(
        chrono::DateTime::parse_from_rfc3339(reset).unwrap(),
        chrono::DateTime::parse_from_rfc3339("2026-09-05T08:00:00Z").unwrap()
    );
    assert!(c.fetched_at > 0);
    assert!(c.reported.is_empty());
}

#[test]
fn claude_and_generic_caches_carry_reported_usage_into_rows() {
    let u: usage::Usage = serde_json::from_value(serde_json::json!({
        "five_hour": { "utilization": 9.0 }, "seven_day": null, "seven_day_opus": null,
        "spend": { "used": { "amount_minor": 310, "currency": "USD", "exponent": 2 }, "enabled": true },
        "seven_day_breakdown": { "rows": [
            { "key": "claude_code", "display_name": "Claude Code", "percent": 82 },
            { "key": "chat", "display_name": "Chats", "percent": 18 }
        ]}
    }))
    .unwrap();
    let reported = usage::reported_usage(&u);
    assert_eq!(reported.breakdown.len(), 2);
    let snap = UsageSnapshot {
        windows: vec![],
        fetched_at: Utc::now(),
        plan: None,
        reported: reported.clone(),
    };
    let c = cached_from_usage_snapshot(&snap);
    assert_eq!(c.reported, reported);

    // Claude.
    let mut a = claude_account("c@example.com", 3_600_000);
    a.cached_usage = Some(c.clone());
    assert_eq!(
        row_from_provider_account(CLAUDE_SLUG, &a).reported,
        reported
    );

    // Generic providers: the same shape.
    let pa = ProviderAccount {
        key: "k@example.com".into(),
        cached_usage: Some(c),
        ..Default::default()
    };
    assert_eq!(row_from_provider_account("codex", &pa).reported, reported);
}

#[test]
fn row_from_account_without_cache_has_no_data() {
    let a = claude_account("x@e.com", 3_600_000);
    assert!(!row_from_provider_account(CLAUDE_SLUG, &a).has_data());
}

#[test]
fn row_from_account_tags_provider_id() {
    // Every row carries its provider's slug so the swap gate recognizes it.
    let a = claude_account("x@e.com", 3_600_000);
    assert_eq!(
        row_from_provider_account(CLAUDE_SLUG, &a).provider_id,
        CLAUDE_SLUG
    );
}

// --- needs_relogin filtering in the swap picker ---

#[test]
fn row_from_account_propagates_needs_relogin_flag() {
    let mut a = claude_account("x@e.com", 3_600_000);
    assert!(!row_from_provider_account(CLAUDE_SLUG, &a).needs_relogin);
    a.needs_relogin = true;
    assert!(row_from_provider_account(CLAUDE_SLUG, &a).needs_relogin);
}

#[test]
fn cell_resets_in_is_blank_without_a_reset_time() {
    let none = Cell {
        pct: Some(10.0),
        resets_at: None,
    };
    assert_eq!(none.resets_in(), "");
    let soon = Cell {
        pct: Some(10.0),
        resets_at: Some(Utc::now() + Duration::minutes(150) + Duration::seconds(5)),
    };
    assert_eq!(soon.resets_in(), "2h 30m");
}

#[test]
fn claude_plan_label_prefers_lapse_and_explicit_name_over_tier_fallback() {
    let plan = |a: &ProviderAccount| row_from_provider_account(CLAUDE_SLUG, a).plan;
    let mut a = claude_account("p@e.com", 3_600_000);
    assert_eq!(plan(&a), None);
    a.identity_native_blob = serde_json::json!({ "oauthAccount": {
        "organizationType": "claude_max",
        "organizationRateLimitTier": "default_claude_max_20x",
    }});
    assert_eq!(plan(&a).as_deref(), Some("Max 20x"));
    a.identity_native_blob["oauthAccount"]["planDisplayName"] = "Ultra".into();
    assert_eq!(plan(&a).as_deref(), Some("Ultra"));
    a.plan = Some("Max 20x".to_string());
    assert_eq!(plan(&a).as_deref(), Some("Ultra"));
    a.plan = Some("Pro".to_string());
    assert_eq!(plan(&a).as_deref(), Some("Pro"));
    a.no_subscription = true;
    assert_eq!(plan(&a).as_deref(), Some("Pro"));
    a.plan = None;
    assert_eq!(plan(&a).as_deref(), Some("Free"));
}

/// Google's quota API answers from lagging replicas: seconds apart one
/// account reads weekly used up, then 99.45%. For Antigravity a lower reading
/// with the same reset time is stale and the higher one is kept; a new reset
/// time (a real reset) and other providers take the reading as it comes.
#[cfg(feature = "antigravity")]
#[test]
fn stale_lower_reading_is_held_for_a_provider_whose_usage_only_rises() {
    let reset = Some("2026-12-21T18:47:05+00:00".to_string());
    let prev = crate::store::CachedUsage {
        session_pct: None,
        weekly_pct: Some(100.0),
        weekly_reset: reset.clone(),
        session_reset: None,
        fetched_at: 1_000,
        ..Default::default()
    };
    let stale = crate::store::CachedUsage {
        session_pct: Some(23.7),
        weekly_pct: Some(99.45),
        weekly_reset: reset.clone(),
        session_reset: Some("2026-12-16T05:47:05+00:00".to_string()),
        fetched_at: 1_030,
        ..Default::default()
    };
    let held = keep_higher_same_window("antigravity", Some(&prev), stale.clone());
    assert_eq!(held.weekly_pct, Some(100.0));
    assert_eq!(
        held.session_pct,
        Some(23.7),
        "a window with no earlier value is taken"
    );
    assert_eq!(held.fetched_at, 1_030);

    // A real reset moves the reset time: the low reading comes through.
    let mut after_reset = stale.clone();
    after_reset.weekly_pct = Some(0.0);
    after_reset.weekly_reset = Some("2026-12-28T18:47:05+00:00".to_string());
    let fresh = keep_higher_same_window("antigravity", Some(&prev), after_reset);
    assert_eq!(fresh.weekly_pct, Some(0.0));

    // Same instant, different spelling, still the same reset.
    let mut z = stale.clone();
    z.weekly_reset = Some("2026-12-21T18:47:05Z".to_string());
    assert_eq!(
        keep_higher_same_window("antigravity", Some(&prev), z).weekly_pct,
        Some(100.0)
    );

    // Rising readings and other providers are untouched.
    let mut up = stale.clone();
    up.weekly_pct = Some(100.0);
    let p2 = crate::store::CachedUsage {
        weekly_pct: Some(99.0),
        ..prev.clone()
    };
    assert_eq!(
        keep_higher_same_window("antigravity", Some(&p2), up).weekly_pct,
        Some(100.0)
    );
    assert_eq!(
        keep_higher_same_window(CLAUDE_SLUG, Some(&prev), stale.clone()).weekly_pct,
        Some(99.45)
    );
    assert_eq!(
        keep_higher_same_window("antigravity", None, stale).weekly_pct,
        Some(99.45)
    );
}
