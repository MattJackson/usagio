use super::*;

fn sample_profile() -> serde_json::Value {
    serde_json::json!({
        "account": {
            "uuid": "acc-uuid",
            "email": "dev@example.com",
            "display_name": "Dev",
            "full_name": "Dev Full",
            "created_at": "2026-01-01T00:00:00Z"
        },
        "organization": {
            "uuid": "org-uuid",
            "name": "Dev's Org",
            "organization_type": "claude_max",
            "rate_limit_tier": "default_claude_max_20x",
            "billing_type": "stripe_subscription",
            "has_extra_usage_enabled": false,
            "subscription_created_at": "2026-01-02T00:00:00Z"
        }
    })
}

#[test]
fn oauth_account_from_profile_maps_fields() {
    let o = oauth_account_from_profile(&sample_profile()).unwrap();
    assert_eq!(o["accountUuid"], "acc-uuid");
    assert_eq!(o["emailAddress"], "dev@example.com");
    assert_eq!(o["displayName"], "Dev");
    assert_eq!(o["fullName"], "Dev Full");
    assert_eq!(o["accountCreatedAt"], "2026-01-01T00:00:00Z");
    assert_eq!(o["organizationUuid"], "org-uuid");
    assert_eq!(o["organizationName"], "Dev's Org");
    assert_eq!(o["organizationType"], "claude_max");
    assert_eq!(o["organizationRateLimitTier"], "default_claude_max_20x");
    assert_eq!(o["billingType"], "stripe_subscription");
    assert_eq!(o["hasExtraUsageEnabled"], false);
    assert_eq!(o["subscriptionCreatedAt"], "2026-01-02T00:00:00Z");
}

#[test]
fn oauth_account_from_profile_none_without_account() {
    let p = serde_json::json!({ "organization": { "uuid": "x" } });
    assert!(oauth_account_from_profile(&p).is_none());
}

#[test]
fn oauth_account_from_profile_missing_org_fields_are_null() {
    let p = serde_json::json!({ "account": { "uuid": "a", "email": "e@x.com" } });
    let o = oauth_account_from_profile(&p).unwrap();
    assert_eq!(o["accountUuid"], "a");
    assert!(o["organizationUuid"].is_null());
}

#[test]
fn usage_deserializes_windows() {
    let json = serde_json::json!({
        "five_hour": { "utilization": 9.0, "resets_at": "2026-09-05T08:00:00Z" },
        "seven_day": { "utilization": 61.5, "resets_at": "2026-09-09T04:00:00Z" },
        "seven_day_opus": null
    })
    .to_string();
    let u: Usage = serde_json::from_str(&json).unwrap();
    assert_eq!(u.five_hour.as_ref().unwrap().utilization, Some(9.0));
    assert_eq!(
        u.five_hour.as_ref().unwrap().resets_at.as_deref(),
        Some("2026-09-05T08:00:00Z")
    );
    assert_eq!(u.seven_day.as_ref().unwrap().utilization, Some(61.5));
    assert!(u.seven_day_opus.is_none());
}

#[test]
fn usage_window_defaults_when_fields_absent() {
    let json = serde_json::json!({
        "five_hour": {},
        "seven_day": {},
        "seven_day_opus": null
    })
    .to_string();
    let u: Usage = serde_json::from_str(&json).unwrap();
    assert!(u.five_hour.as_ref().unwrap().utilization.is_none());
    assert!(u.five_hour.as_ref().unwrap().resets_at.is_none());
}

#[test]
fn subscription_active_for_paid_org() {
    assert_eq!(
        subscription_active_from_profile(&sample_profile()),
        Some(true)
    );
}

#[test]
fn subscription_lapsed_when_org_dropped_to_free() {
    // The shape a Max account's profile took after its plan expired.
    let p = serde_json::json!({
        "account": { "email": "dev@example.com", "has_claude_max": false, "has_claude_pro": false },
        "organization": {
            "organization_type": "claude_free",
            "billing_type": "none",
            "subscription_status": "canceled"
        }
    });
    assert_eq!(subscription_active_from_profile(&p), Some(false));
}

#[test]
fn subscription_lapsed_on_terminal_status_alone() {
    let mut p = sample_profile();
    p["organization"]["subscription_status"] = "unpaid".into();
    assert_eq!(subscription_active_from_profile(&p), Some(false));
}

#[test]
fn subscription_active_while_status_active() {
    let mut p = sample_profile();
    p["organization"]["subscription_status"] = "active".into();
    assert_eq!(subscription_active_from_profile(&p), Some(true));
}

#[test]
fn subscription_unknown_without_organization() {
    let p = serde_json::json!({ "account": { "email": "e@x.com" } });
    assert_eq!(subscription_active_from_profile(&p), None);
}

#[test]
fn plan_label_maps_org_type_and_tier() {
    assert_eq!(
        plan_label(None, Some("claude_max"), Some("default_claude_max_20x")).as_deref(),
        Some("Max 20x")
    );
    assert_eq!(
        plan_label(None, Some("claude_max"), Some("default_claude_max_5x")).as_deref(),
        Some("Max 5x")
    );
    assert_eq!(
        plan_label(None, Some("claude_pro"), None).as_deref(),
        Some("Pro")
    );
    assert_eq!(
        plan_label(None, Some("claude_free"), None).as_deref(),
        Some("Free")
    );
    assert_eq!(plan_label(None, Some("something_new"), None), None);
    assert_eq!(plan_label(None, None, None), None);
}

#[test]
fn plan_label_maps_every_org_type_and_tier() {
    assert_eq!(
        plan_label(None, Some("claude_team"), None).as_deref(),
        Some("Team")
    );
    assert_eq!(
        plan_label(None, Some("claude_enterprise"), None).as_deref(),
        Some("Enterprise")
    );
    // A Max org with no / unrecognised tier is plain "Max", not a multiplier.
    assert_eq!(
        plan_label(None, Some("claude_max"), None).as_deref(),
        Some("Max")
    );
    assert_eq!(
        plan_label(None, Some("claude_max"), Some("default_claude_max")).as_deref(),
        Some("Max")
    );
}

#[test]
fn plan_label_prefers_anthropics_display_name() {
    // Ultra keeps the Max 20x org type / tier; only the display name changed.
    assert_eq!(
        plan_label(
            Some("Ultra"),
            Some("claude_max"),
            Some("default_claude_max_20x")
        )
        .as_deref(),
        Some("Ultra")
    );
    // Blank display name falls back to the mapping.
    assert_eq!(
        plan_label(Some(" "), Some("claude_pro"), None).as_deref(),
        Some("Pro")
    );
    let mut p = sample_profile();
    p["organization"]["plan_display_name"] = "Ultra".into();
    assert_eq!(
        plan_status_from_profile(&p).unwrap().label.as_deref(),
        Some("Ultra")
    );
}

#[test]
fn plan_status_from_profile_reports_label_and_activity() {
    let s = plan_status_from_profile(&sample_profile()).unwrap();
    assert!(s.active);
    assert_eq!(s.label.as_deref(), Some("Max 20x"));

    let lapsed = serde_json::json!({
        "organization": { "organization_type": "claude_free", "subscription_status": "canceled" }
    });
    let s = plan_status_from_profile(&lapsed).unwrap();
    assert!(!s.active);
    assert_eq!(s.label.as_deref(), Some("Free"));

    // No organization at all: unknown, not "lapsed".
    assert!(plan_status_from_profile(&serde_json::json!({})).is_none());
}

#[test]
fn metadata_profile_request_handles_http_and_parse_failures() {
    for (status, body) in [
        (401, "{}"),
        (403, "{}"),
        (429, "{}"),
        (500, "{}"),
        (200, "not-json"),
    ] {
        let (url, _) = crate::test_support::spawn_mock_usage_server(status, body.into());
        crate::endpoints::set_test_override(
            crate::endpoints::Endpoint::ClaudeProfile,
            Some(&format!("{url}/api/oauth/profile")),
        );
        assert!(
            fetch_profile_metadata("test-access").is_none(),
            "HTTP {status}: {body}"
        );
    }
    let mut expected = sample_profile();
    expected["organization"]["plan_display_name"] = "Ultra".into();
    let (url, _) = crate::test_support::spawn_mock_usage_server(200, expected.to_string());
    crate::endpoints::set_test_override(
        crate::endpoints::Endpoint::ClaudeProfile,
        Some(&format!("{url}/api/oauth/profile")),
    );
    let actual = fetch_profile_metadata("test-access").unwrap();
    crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeProfile, None);
    assert_eq!(actual, expected);
}

#[test]
fn fetch_profile_uses_only_the_test_mock() {
    let _cfg = crate::store::ScopedConfigDir::new();
    // No mock: no request at all (tests must never contact Anthropic).
    crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeProfile, None);
    assert!(fetch_profile("test-access").is_none());
    let expected = sample_profile();
    let (url, _) = crate::test_support::spawn_mock_usage_server(200, expected.to_string());
    crate::endpoints::set_test_override(
        crate::endpoints::Endpoint::ClaudeProfile,
        Some(&format!("{url}/api/oauth/profile")),
    );
    let actual = fetch_profile("test-access");
    crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeProfile, None);
    assert_eq!(actual, Some(expected));
}

/// A profile server whose first `drops` connections are closed before any
/// reply (a dropped connection), then answers 200 with `body`.
fn spawn_flaky_profile_server(
    drops: usize,
    body: String,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let counted = std::sync::Arc::clone(&hits);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let n = counted.fetch_add(1, Ordering::SeqCst);
            if n < drops {
                drop(stream);
                continue;
            }
            let mut reader = BufReader::new(&stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (format!("http://{addr}"), hits)
}

#[test]
fn a_sign_in_profile_read_survives_dropped_connections() {
    let _cfg = crate::store::ScopedConfigDir::new();
    let expected = sample_profile();
    let (url, hits) = spawn_flaky_profile_server(2, expected.to_string());
    crate::endpoints::set_test_override(
        crate::endpoints::Endpoint::ClaudeProfile,
        Some(&format!("{url}/api/oauth/profile")),
    );
    let none = [std::time::Duration::ZERO; 2];
    let actual = fetch_profile_retrying("test-access", &none);
    crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeProfile, None);
    assert_eq!(actual, Some(expected));
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[test]
fn a_sign_in_profile_read_gives_up_after_its_retries_and_never_retries_a_refusal() {
    let _cfg = crate::store::ScopedConfigDir::new();
    let none = [std::time::Duration::ZERO; 2];
    let (url, hits) = spawn_flaky_profile_server(usize::MAX, String::new());
    crate::endpoints::set_test_override(
        crate::endpoints::Endpoint::ClaudeProfile,
        Some(&format!("{url}/api/oauth/profile")),
    );
    assert!(fetch_profile_retrying("test-access", &none).is_none());
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);
    // A refusal is an answer, not a dropped connection: asked once.
    let (url, hits) = crate::test_support::spawn_mock_usage_server(401, "{}".into());
    crate::endpoints::set_test_override(
        crate::endpoints::Endpoint::ClaudeProfile,
        Some(&format!("{url}/api/oauth/profile")),
    );
    assert!(fetch_profile_retrying("test-access", &none).is_none());
    crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeProfile, None);
    assert_eq!(crate::test_support::hit_count(&hits), 1);
}

#[test]
fn fetch_error_display_texts() {
    assert_eq!(
        FetchError::RateLimited.to_string(),
        "rate limited (HTTP 429)"
    );
    assert_eq!(
        FetchError::Auth.to_string(),
        "unauthorized (token expired or revoked)"
    );
    assert_eq!(FetchError::Forbidden.to_string(), "forbidden (HTTP 403)");
    assert_eq!(
        FetchError::Transient("x".into()).to_string(),
        "transient error: x"
    );
    assert_eq!(FetchError::Other("y".into()).to_string(), "y");
}

// --- provider-reported extras (spend / extra_usage / breakdown / limits) ---

/// The live response shape (captured 2026-09-27) for an account with extra
/// usage off, nothing spent, all usage in Claude Code, and an unused Fable
/// weekly bucket.
fn live_usage_json() -> serde_json::Value {
    serde_json::json!({
        "five_hour": { "utilization": 74.0, "resets_at": "2026-09-27T20:00:00+00:00" },
        "seven_day": { "utilization": 73.0, "resets_at": "2026-09-29T23:00:00+00:00" },
        "seven_day_opus": null,
        "extra_usage": {
            "is_enabled": false, "monthly_limit": null, "used_credits": null,
            "utilization": null, "currency": null, "decimal_places": null,
            "disabled_reason": null, "user_disabled": false,
            "spend_limit_reached": false, "credits_ever_enabled": false,
            "daily": null, "weekly": null
        },
        "spend": {
            "used": { "amount_minor": 0, "currency": "USD", "exponent": 2 },
            "limit": null, "percent": 0, "severity": "normal", "enabled": false,
            "disabled_reason": null, "cap": null, "balance": null, "auto_reload": null,
            "disclaimer": "…", "can_purchase_credits": false, "can_toggle": false
        },
        "seven_day_breakdown": {
            "as_of": "2026-09-27T18:00:00+00:00",
            "window_started_at": "2026-09-22T23:00:00+00:00",
            "rows": [
                { "key": "claude_code", "display_name": "Claude Code", "percent": 100 },
                { "key": "chat", "display_name": "Chats", "percent": 0 },
                { "key": "cowork", "display_name": "Cowork", "percent": 0 },
                { "key": "other", "display_name": "Other", "percent": 0 }
            ]
        },
        "limits": [
            { "kind": "session", "group": "session", "percent": 74, "severity": "normal",
              "resets_at": "2026-09-27T20:00:00+00:00", "scope": null, "is_active": true },
            { "kind": "weekly_all", "group": "weekly", "percent": 73, "severity": "normal",
              "resets_at": "2026-09-29T23:00:00+00:00", "scope": null, "is_active": true },
            { "kind": "weekly_scoped", "group": "weekly", "percent": 0, "severity": "normal",
              "resets_at": "2026-09-29T23:00:00+00:00",
              "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null },
              "is_active": false }
        ]
    })
}

fn parse(v: serde_json::Value) -> Usage {
    serde_json::from_value(v).unwrap()
}

#[test]
fn live_shape_preserves_disabled_credits_and_raw_extras() {
    let u = parse(live_usage_json());
    assert_eq!(u.seven_day.as_ref().unwrap().utilization, Some(73.0));
    let r = reported_usage(&u);
    // Preserve the explicit off state so the menu can show Credits · 0.
    assert!(!r.credits.as_ref().unwrap().enabled);
    // The breakdown is carried as reported (the menu decides it's noise).
    assert_eq!(r.breakdown.len(), 4);
    assert_eq!(r.breakdown[0].label, "Claude Code");
    assert_eq!(r.breakdown[0].key, "claude_code");
    assert_eq!(r.breakdown[0].percent, 100.0);
    // The Fable bucket is reported (at 0%); session/weekly_all are not scoped.
    assert_eq!(r.scoped_limits.len(), 1);
    assert_eq!(r.scoped_limits[0].label, "Fable 7d");
    assert_eq!(r.scoped_limits[0].id, "scoped:fable");
    assert_eq!(r.scoped_limits[0].utilization, Some(0.0));
    assert_eq!(
        r.scoped_limits[0].resets_at.unwrap().to_rfc3339(),
        "2026-09-29T23:00:00+00:00"
    );
}

/// The live `cedar_ember` reset-grant block shape (captured 2026-10-14 from a
/// Max 20x account), parameterised on the two fields the UI/notifications key
/// off: how many resets remain and whether it's usable right now.
fn cedar_ember_json(resets_left: u32, usable_now: bool) -> serde_json::Value {
    serde_json::json!({
        "cedar_ember": {
            "eligible": true,
            "ineligible_reason": null,
            "at_limit": usable_now,
            "exhausted": [],
            "grants": [{
                "id": "opus55-launch-promax-20260921",
                "label": "Claude Opus 5.5 launch: one usage-limit reset for Pro and Max",
                "resets_total": 1,
                "resets_left": resets_left,
                "starts_at": "2026-09-22T16:00:00+00:00",
                "ends_at": "2026-10-22T16:00:00+00:00",
                "clears": ["five_hour", "seven_day", "seven_day_overage_included"],
                "paused": false,
                "usable_now": usable_now,
                "use_requires_limit": true,
                "percent_used": { "five_hour": 52, "seven_day": 14 },
                "blocking": [],
                "arm": null
            }],
            "next_grant_id": null,
            "weekly_resets_at": "2026-10-21T05:00:00+00:00",
            "cooldown_until": null
        }
    })
}

#[test]
fn cedar_ember_available_grant_is_reported() {
    let u = parse(cedar_ember_json(1, true));
    let g = reported_usage(&u).reset_grants;
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].id, "opus55-launch-promax-20260921");
    assert!(g[0].label.contains("Opus 5.5 launch"));
    assert_eq!(g[0].resets_left, 1);
    assert!(g[0].usable_now);
    assert!(g[0].is_available());
    assert_eq!(
        g[0].expires_at.unwrap().to_rfc3339(),
        "2026-10-22T16:00:00+00:00"
    );
}

#[test]
fn cedar_ember_banked_grant_is_reported_not_usable() {
    // resets_left >= 1 but not usable yet (banked until the account is limited).
    let u = parse(cedar_ember_json(1, false));
    let g = reported_usage(&u).reset_grants;
    assert_eq!(g.len(), 1);
    assert!(g[0].is_available());
    assert!(!g[0].usable_now);
}

#[test]
fn cedar_ember_grant_records_what_it_clears() {
    // The Opus 5.5 grant cleared both windows → a session + weekly reset.
    let g = &reported_usage(&parse(cedar_ember_json(1, true))).reset_grants[0];
    assert!(g.clears_session() && g.clears_weekly());
    assert_eq!(g.clears[0].pct, Some(52.0));
    assert_eq!(g.clears[2].pct, None, "no percent_used entry");
    assert!(g.is_ready());
}

#[test]
fn weekly_capped_fable_grant_is_not_ready() {
    // Live shape (2026-11-10) on a weekly-capped account: the server says
    // usable_now, but the grant only clears the empty extra-usage bucket, so a
    // claim is spent for nothing.
    let u = parse(serde_json::json!({
        "cedar_ember": {
            "eligible": true,
            "grants": [{
                "id": "launch-2610-fable",
                "resets_left": 1,
                "clears": ["seven_day_overage_included"],
                "usable_now": true,
                "percent_used": { "seven_day_overage_included": 0 },
                "unavailable_reason": null
            }]
        }
    }));
    let g = &reported_usage(&u).reset_grants[0];
    assert!(g.usable_now && g.is_available());
    assert!(!g.clears_session() && !g.clears_weekly());
    assert!(!g.is_ready());
}

#[test]
fn cedar_ember_spent_grant_is_dropped() {
    // resets_left == 0 (already claimed) → not surfaced at all.
    let u = parse(cedar_ember_json(0, false));
    assert!(reported_usage(&u).reset_grants.is_empty());
}

#[test]
fn no_cedar_ember_block_means_no_grants() {
    let u = parse(live_usage_json());
    assert!(reported_usage(&u).reset_grants.is_empty());
}

#[test]
fn missing_extras_report_nothing() {
    let u =
        parse(serde_json::json!({ "five_hour": null, "seven_day": null, "seven_day_opus": null }));
    assert!(reported_usage(&u).is_empty());
}

#[test]
fn all_null_extras_report_nothing() {
    let u = parse(serde_json::json!({
        "five_hour": null, "seven_day": null, "seven_day_opus": null,
        "extra_usage": null, "spend": null, "seven_day_breakdown": null, "limits": null
    }));
    assert!(reported_usage(&u).is_empty());
    let mut v = live_usage_json();
    v["spend"]["used"] = serde_json::Value::Null;
    v["seven_day_breakdown"]["rows"] = serde_json::json!([]);
    v["limits"] = serde_json::json!([]);
    let r = reported_usage(&parse(v));
    assert!(!r.credits.as_ref().unwrap().enabled);
    assert!(r.breakdown.is_empty());
    assert!(r.scoped_limits.is_empty());
}

#[test]
fn unexpected_extra_shapes_never_fail_the_usage_parse() {
    // A renamed/retyped field must not blank the windows.
    let u = parse(serde_json::json!({
        "five_hour": { "utilization": 9.0 },
        "seven_day": null, "seven_day_opus": null,
        "extra_usage": "on", "spend": [1, 2],
        "seven_day_breakdown": { "rows": { "not": "a list" } },
        "limits": [ 3, { "kind": "weekly_scoped", "percent": "high", "scope": {} } ]
    }));
    assert_eq!(u.five_hour.as_ref().unwrap().utilization, Some(9.0));
    assert!(reported_usage(&u).is_empty());
}

#[test]
fn populated_spend_maps_exact_money() {
    let mut v = live_usage_json();
    v["spend"] = serde_json::json!({
        "used": { "amount_minor": 1234, "currency": "USD", "exponent": 2 },
        "limit": { "amount_minor": 5000, "currency": "USD", "exponent": 2 },
        "balance": null, "cap": null, "enabled": true
    });
    let c = reported_usage(&parse(v)).credits.unwrap();
    assert!(c.enabled);
    assert!(!c.limit_reached);
    assert_eq!(c.used.as_ref().unwrap().display(), "$12.34");
    assert_eq!(c.limit.as_ref().unwrap().display(), "$50.00");
    assert!(c.balance.is_none());
}

#[test]
fn spend_limit_reached_is_reported_even_without_money() {
    let mut v = live_usage_json();
    v["extra_usage"]["is_enabled"] = true.into();
    v["extra_usage"]["spend_limit_reached"] = true.into();
    v["spend"] = serde_json::Value::Null;
    let c = reported_usage(&parse(v)).credits.unwrap();
    assert!(c.enabled);
    assert!(c.limit_reached);
    assert!(c.used.is_none());
}

#[test]
fn extra_usage_used_credits_fall_back_when_spend_is_absent() {
    let mut v = live_usage_json();
    v["spend"] = serde_json::Value::Null;
    v["extra_usage"]["is_enabled"] = true.into();
    v["extra_usage"]["used_credits"] = 310.into();
    v["extra_usage"]["decimal_places"] = 2.into();
    v["extra_usage"]["currency"] = "USD".into();
    let c = reported_usage(&parse(v)).credits.unwrap();
    assert_eq!(c.used.unwrap().display(), "$3.10");
}

#[test]
fn extra_usage_used_credits_accepts_the_live_float() {
    // Live responses send `used_credits: 5463.0`, not an integer.
    let mut v = live_usage_json();
    v["spend"] = serde_json::Value::Null;
    v["extra_usage"]["is_enabled"] = true.into();
    v["extra_usage"]["used_credits"] = 5463.0.into();
    v["extra_usage"]["decimal_places"] = 2.into();
    v["extra_usage"]["currency"] = "USD".into();
    let c = reported_usage(&parse(v)).credits.unwrap();
    assert_eq!(c.used.unwrap().display(), "$54.63");
}

#[test]
fn prepaid_balance_reads_the_live_wallet_shape() {
    // Live `prepaid/credits` response (trimmed), 2026-10-23.
    let body = serde_json::json!({
        "amount": 90335, "currency": "USD",
        "balance": { "money": null, "credits": { "amount_minor": 90335, "exponent": 2 } },
        "balance_credits": 903, "auto_reload_settings": null,
        "tranches": [{ "remaining_amount_minor_units": 90334, "currency": "USD",
                       "granted_amount_minor_units": 100000 }]
    });
    assert_eq!(prepaid_balance(&body).unwrap().display(), "$903.35");
}

#[test]
fn prepaid_balance_prefers_money_then_falls_back_to_amount() {
    let money = serde_json::json!({
        "amount": 1, "currency": "USD",
        "balance": { "money": { "amount_minor": 1250, "currency": "USD", "exponent": 2 } }
    });
    assert_eq!(prepaid_balance(&money).unwrap().display(), "$12.50");
    let bare = serde_json::json!({ "amount": 97802, "currency": "USD", "balance": null });
    assert_eq!(prepaid_balance(&bare).unwrap().display(), "$978.02");
    assert!(prepaid_balance(&serde_json::json!({})).is_none());
    assert!(prepaid_balance(&serde_json::json!({ "amount": "lots" })).is_none());
}

#[test]
fn scoped_opus_limit_defers_to_the_fixed_opus_window() {
    let mut v = live_usage_json();
    v["seven_day_opus"] = serde_json::json!({ "utilization": 12.0 });
    v["limits"] = serde_json::json!([
        { "kind": "weekly_scoped", "group": "weekly", "percent": 12,
          "scope": { "model": { "display_name": "Opus" } } },
        { "kind": "weekly_scoped", "group": "weekly", "percent": 42,
          "scope": { "model": { "display_name": "Fable" } } },
        { "kind": "weekly_scoped", "group": "weekly", "percent": null,
          "scope": { "model": { "display_name": "Other" } } }
    ]);
    let r = reported_usage(&parse(v));
    // The fixed window is reported as the Opus scoped limit; the `limits[]`
    // Opus entry is its duplicate and the percent-less one is dropped.
    assert_eq!(r.scoped_limits.len(), 2, "{:?}", r.scoped_limits);
    assert_eq!(r.scoped_limits[0].id, "scoped:opus");
    assert_eq!(r.scoped_limits[0].label, "Opus 7d");
    assert_eq!(r.scoped_limits[0].utilization, Some(12.0));
    assert_eq!(r.scoped_limits[1].label, "Fable 7d");
    assert_eq!(r.scoped_limits[1].utilization, Some(42.0));
    assert!(r.scoped_limits[1].resets_at.is_none());
}

#[test]
fn claim_outcome_reads_the_live_result_field() {
    // Live response from a session-only claim (2026-11-17). It names the
    // outcome `result`; reading only `status`/`outcome` reported "unknown".
    let live = serde_json::json!({
        "result": "reset",
        "reason": null,
        "reset": true,
        "grant_id": "launch-2610-fable",
        "resets_left": 0,
        "cleared": ["five_hour", "seven_day_overage_included"],
        "weekly_resets_at": "2026-11-25T05:00:00+00:00",
        "cooldown_until": "2026-11-18T07:56:45.138745+00:00"
    });
    assert_eq!(
        ClaimOutcome::from_response(&live),
        ClaimOutcome::Reset {
            cleared: vec!["five_hour".into(), "seven_day_overage_included".into()]
        }
    );
    // Older field names still work; a bare `reset: true` counts as applied.
    assert_eq!(
        ClaimOutcome::from_response(&serde_json::json!({"status": "reset"})),
        ClaimOutcome::Reset { cleared: vec![] }
    );
    assert_eq!(
        ClaimOutcome::from_response(&serde_json::json!({"reset": true})),
        ClaimOutcome::Reset { cleared: vec![] }
    );
}

#[test]
fn claim_outcome_only_reset_is_applied() {
    for other in ["already_used", "not_limited", "cooldown", "unknown", ""] {
        assert_eq!(
            ClaimOutcome::from_response(&serde_json::json!({"result": other, "reset": false})),
            ClaimOutcome::NoChange(other.to_string()),
            "{other:?} must not be reported as an applied reset"
        );
    }
    assert_eq!(
        ClaimOutcome::from_response(&serde_json::json!({})),
        ClaimOutcome::NoChange("unknown".to_string())
    );
}

#[test]
fn prepaid_balance_uses_the_currency_minor_unit_count() {
    // JPY has no minor unit: 1500 minor units is 1500 yen, not 15.00.
    let jpy = serde_json::json!({ "amount": 1500, "currency": "JPY", "balance": null });
    let m = prepaid_balance(&jpy).unwrap();
    assert_eq!(
        (m.amount_minor, m.exponent, m.unit.as_str()),
        (1500, 0, "JPY")
    );
    // KWD has three decimals (fils).
    let kwd = serde_json::json!({
        "currency": "KWD", "balance": { "credits": { "amount_minor": 12345 } }
    });
    assert_eq!(prepaid_balance(&kwd).unwrap().exponent, 3);
    // An explicit exponent still wins; USD and unknowns default to 2.
    let explicit = serde_json::json!({
        "currency": "JPY", "balance": { "credits": { "amount_minor": 5, "exponent": 2 } }
    });
    assert_eq!(prepaid_balance(&explicit).unwrap().exponent, 2);
    assert_eq!(super::iso4217_minor_units("usd"), 2);
    assert_eq!(super::iso4217_minor_units("credits"), 2);
    assert_eq!(super::iso4217_minor_units("krw"), 0);
}

fn probe_headers(pairs: &'static [(&'static str, &'static str)]) -> Probe {
    parse_probe_headers(&|name| {
        pairs
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.to_string())
    })
}

#[test]
fn probe_headers_give_percent_and_reset_per_window() {
    let p = probe_headers(&[
        ("anthropic-ratelimit-unified-5h-utilization", "0.99"),
        ("anthropic-ratelimit-unified-5h-status", "allowed_warning"),
        ("anthropic-ratelimit-unified-5h-reset", "1796770800"),
        ("anthropic-ratelimit-unified-7d-utilization", "0.26"),
        ("anthropic-ratelimit-unified-7d-reset", "1797328800"),
    ]);
    let five = p.five_hour.expect("5h window");
    assert!((five.pct - 99.0).abs() < 1e-9);
    assert_eq!(five.resets_at.map(|t| t.timestamp()), Some(1796770800));
    let seven = p.seven_day.expect("7d window");
    assert!((seven.pct - 26.0).abs() < 1e-9);
    assert_eq!(seven.resets_at.map(|t| t.timestamp()), Some(1797328800));
}

#[test]
fn probe_rejected_window_counts_as_used_up() {
    let p = probe_headers(&[
        ("anthropic-ratelimit-unified-5h-utilization", "0.97"),
        ("anthropic-ratelimit-unified-5h-status", "rejected"),
    ]);
    assert_eq!(p.five_hour.map(|w| w.pct), Some(100.0));
    assert!(p.seven_day.is_none());
}

#[test]
fn probe_without_usage_headers_has_no_windows() {
    let p = probe_headers(&[("anthropic-ratelimit-unified-status", "allowed")]);
    assert_eq!(p, Probe::default());
}

#[test]
fn probe_sends_no_request_without_a_test_override() {
    assert!(matches!(probe("token"), Err(FetchError::Other(_))));
}
