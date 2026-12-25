use super::api;
use super::*;
use serde_json::json;

/// A go-keyring JSON payload in agy's shape, with fake tokens.
fn agy_json(email: &str, access: &str, refresh: &str, expiry: &str) -> String {
    json!({
        "token": {
            "access_token": access,
            "token_type": "Bearer",
            "refresh_token": refresh,
            "expiry": expiry,
            "expires_in": 3599
        },
        "auth_method": "consumer",
        "id_token_email": email
    })
    .to_string()
}

/// The same payload wrapped the way go-keyring stores it on macOS.
fn agy_blob(email: &str, access: &str, refresh: &str, expiry: &str) -> String {
    format!(
        "{B64_PREFIX}{}",
        base64::engine::general_purpose::STANDARD.encode(agy_json(email, access, refresh, expiry))
    )
}

fn far_future() -> String {
    "2099-01-01T00:00:00.123456-08:00".to_string()
}

#[test]
fn identity_and_capabilities_are_locked() {
    let p = AntigravityProvider;
    assert_eq!(p.provider_id(), "antigravity");
    assert_eq!(p.display_name(), "Antigravity");
    let caps = p.capabilities();
    assert!(caps.supports_usage);
    assert!(caps.supports_switching);
    assert!(caps.supports_launch);
    assert!(caps.supports_email_capture);
    assert_eq!(caps.secret_backend, SecretBackend::Keychain);
    assert_eq!(caps.capture_mode, CaptureMode::CredsOnDisk);
    assert_eq!(p.window_order(), &["session", "weekly"]);
    assert!(p.login_capture().is_some());
    assert!(p.token_lifecycle().is_some());
    assert!(p.usage_source().is_some());
    assert!(p.plan_check().is_some());
    assert!(p.active_slot().is_some());
    assert!(p.launcher().is_some());
    assert!(p.login_flow().is_some());
    assert!(p.context_source().is_some());
    assert!(p.client_handoff().is_none());
}

#[test]
fn wrapped_blob_decodes_and_parses() {
    let blob = agy_blob("user@example.com", "ya29.fake", "1//fake-rt", &far_future());
    let d = decode_blob(&blob).unwrap();
    assert!(d.wrapped);
    assert_eq!(email_of(&d).as_deref(), Some("user@example.com"));
    let g = AntigravityProvider.parse_stored_blob(&blob).unwrap();
    assert_eq!(g.access, "ya29.fake");
    assert_eq!(g.refresh.as_deref(), Some("1//fake-rt"));
    assert!(g.expires_in_secs > 0);
}

#[test]
fn plain_json_blob_is_accepted_too() {
    // go-keyring's Secret Service backend stores the JSON unwrapped.
    let blob = agy_json("user@example.com", "ya29.fake", "1//fake-rt", &far_future());
    let d = decode_blob(&blob).unwrap();
    assert!(!d.wrapped);
    assert_eq!(
        AntigravityProvider.parse_stored_blob(&blob).unwrap().access,
        "ya29.fake"
    );
}

#[test]
fn unchanged_blob_round_trips_byte_for_byte() {
    let blob = agy_blob("user@example.com", "ya29.fake", "1//fake-rt", &far_future());
    let d = decode_blob(&blob).unwrap();
    assert_eq!(encode_blob(&d), blob);
}

#[test]
fn trailing_newline_from_the_keychain_is_ignored() {
    let blob = agy_blob("user@example.com", "ya29.fake", "1//fake-rt", &far_future());
    assert!(decode_blob(&format!("{blob}\n")).is_ok());
}

#[test]
fn bad_blobs_are_rejected() {
    assert!(decode_blob("go-keyring-base64:!!!not-base64").is_err());
    assert!(decode_blob("not json").is_err());
    assert!(decode_blob("[1,2]").is_err());
    let no_access = json!({"token": {"refresh_token": "x"}, "id_token_email": "a@b.c"});
    assert!(AntigravityProvider
        .parse_stored_blob(&no_access.to_string())
        .is_err());
}

#[test]
fn patch_keeps_encoding_and_metadata_and_refresh_token() {
    let blob = agy_blob("user@example.com", "ya29.old", "1//keep-me", &far_future());
    let grant = TokenGrant {
        access: "ya29.new".into(),
        refresh: None,
        expires_in_secs: 3599,
    };
    let patched = AntigravityProvider
        .patch_stored_blob(&blob, &grant)
        .unwrap();
    assert!(patched.starts_with(B64_PREFIX));
    let d = decode_blob(&patched).unwrap();
    assert_eq!(d.json["token"]["access_token"], "ya29.new");
    assert_eq!(d.json["token"]["refresh_token"], "1//keep-me");
    assert_eq!(d.json["token"]["token_type"], "Bearer");
    assert_eq!(d.json["token"]["expires_in"], 3599);
    assert_eq!(d.json["auth_method"], "consumer");
    // Unflagged: agy refreshes it with the consumer client usagio uses.
    assert!(d.json.get("unified").is_none());
    assert_eq!(d.json["id_token_email"], "user@example.com");
    // Expiry is a Go-parseable RFC 3339 timestamp about an hour out.
    let exp = expires_at(&d).unwrap();
    let ahead = exp - Utc::now().timestamp();
    assert!((3500..=3600).contains(&ahead), "{ahead}");

    // A rotated refresh token replaces the old one; plain JSON stays plain.
    let plain = agy_json("user@example.com", "ya29.old", "1//old", &far_future());
    let rotated = TokenGrant {
        refresh: Some("1//new".into()),
        ..grant
    };
    let patched = AntigravityProvider
        .patch_stored_blob(&plain, &rotated)
        .unwrap();
    assert!(patched.starts_with('{'));
    let d = decode_blob(&patched).unwrap();
    assert_eq!(d.json["token"]["refresh_token"], "1//new");
}

#[test]
fn identify_and_freshness() {
    let p = AntigravityProvider;
    let fresh = agy_blob("User@Example.com", "ya29.a", "1//r", &far_future());
    assert_eq!(
        p.identify_credential(&fresh),
        Some(AccountKey::new("antigravity", "user@example.com"))
    );
    assert_eq!(p.credential_freshness(&fresh), CredentialFreshness::Fresh);

    let expired = agy_blob("u@example.com", "ya29.a", "1//r", "2001-01-01T00:00:00Z");
    assert_eq!(
        p.credential_freshness(&expired),
        CredentialFreshness::Expired
    );

    let soon = (Utc::now() + chrono::Duration::seconds(60)).to_rfc3339();
    let soon = agy_blob("u@example.com", "ya29.a", "1//r", &soon);
    assert!(matches!(
        p.credential_freshness(&soon),
        CredentialFreshness::ExpiresIn(_)
    ));

    assert_eq!(p.credential_freshness("junk"), CredentialFreshness::Invalid);
    let anon = json!({"token": {"access_token": "a"}}).to_string();
    assert_eq!(p.credential_freshness(&anon), CredentialFreshness::Invalid);
    assert!(p.identify_credential(&anon).is_none());
    assert!(p.credential_paths().is_empty());
}

#[test]
fn account_key_is_the_lowercased_email() {
    let d = decode_blob(&agy_blob("Mixed@Example.COM", "a", "r", &far_future())).unwrap();
    let id = identity_of(&d, email_of(&d));
    assert_eq!(
        AntigravityProvider.account_identifier(&id),
        "mixed@example.com"
    );
}

#[test]
fn write_refuses_unusable_blobs() {
    let p = AntigravityProvider;
    let id = IdentitySnapshot {
        email: None,
        uuid: None,
        display_name: None,
        native_blob: json!({}),
    };
    assert!(matches!(
        p.write_active_account("  ", &id),
        Err(ProviderError::NotLoggedIn)
    ));
    assert!(p.write_active_account("not json", &id).is_err());
    let no_access = json!({"token": {}}).to_string();
    assert!(p.write_active_account(&no_access, &id).is_err());
}

#[test]
fn user_agent_names_antigravity() {
    // The backend answers UNSUPPORTED_CLIENT / 403 to any other product token,
    // and leaves the Gemini group out of the quota summary without `cli/`.
    let ua = api::user_agent();
    assert!(ua.starts_with("antigravity/cli/"), "{ua}");
    assert!(ua.contains("(aidev_client; os_type="), "{ua}");
    assert!(ua.ends_with("; auth_method=consumer)"), "{ua}");
    assert!(!ua.contains("os_type=macos"), "Go spelling: {ua}");
    let body = api::load_code_assist_body();
    assert_eq!(body, json!({"metadata": {"ideType": "ANTIGRAVITY"}}));
    // Without it Google refuses every login made by agy 1.6's unified sign-in.
    assert_eq!(api::ACCOUNT_TRACK, ("X-Aicode-Account-Track", "consumer"));
}

#[test]
fn refresh_response_parses() {
    let r = api::parse_refresh_response(&json!({
        "access_token": "ya29.new", "expires_in": 3599, "token_type": "Bearer",
        "scope": "openid", "id_token": "x.y.z"
    }))
    .unwrap();
    assert_eq!(r.access_token, "ya29.new");
    assert_eq!(r.refresh_token, None);
    assert_eq!(r.expires_in, 3599);
    assert!(api::parse_refresh_response(&json!({"error": "invalid_grant"})).is_err());
}

// --- loadCodeAssist -----------------------------------------------------------

/// Redacted from a live free-tier `loadCodeAssist` response (2026-12-08).
fn load_free() -> serde_json::Value {
    json!({
        "currentTier": {"id": "free-tier", "name": "Antigravity"},
        "allowedTiers": [
            {"id": "free-tier", "name": "Antigravity", "isDefault": true},
            {"id": "standard-tier", "name": "Antigravity", "userDefinedCloudaicompanionProject": true}
        ],
        "cloudaicompanionProject": "fake-project-12345",
        "gcpManaged": false,
        "paidTier": {"id": "free-tier", "name": "Antigravity Starter Quota"},
        "isWorkspaceUser": false
    })
}

#[test]
fn load_code_assist_yields_project_and_plan() {
    let load = load_free();
    assert_eq!(
        api::project_of(&load).as_deref(),
        Some("fake-project-12345")
    );
    assert!(api::is_free_tier(&load));
    let plan = api::parse_plan(&load).unwrap();
    assert_eq!(plan.label.as_deref(), Some("Free"));
    assert!(plan.active, "free accounts still have a weekly allowance");

    let pro = json!({"paidTier": {"id": "g1-pro-tier", "name": "Google AI Pro"},
                     "currentTier": {"id": "standard-tier"},
                     "cloudaicompanionProject": {"id": "nested-project"}});
    assert!(!api::is_free_tier(&pro));
    assert_eq!(api::project_of(&pro).as_deref(), Some("nested-project"));
    assert_eq!(api::parse_plan(&pro).unwrap().label.as_deref(), Some("Pro"));
    let ultra = json!({"paidTier": {"id": "g1-ultra-tier"}});
    assert_eq!(
        api::parse_plan(&ultra).unwrap().label.as_deref(),
        Some("Ultra")
    );
    let other = json!({"paidTier": {"id": "mystery-tier", "name": "Mystery"}});
    assert_eq!(
        api::parse_plan(&other).unwrap().label.as_deref(),
        Some("Mystery")
    );

    // An account Google itself rules out has no plan.
    let ineligible = json!({"ineligibleTiers": [{"reasonCode": "INELIGIBLE_ACCOUNT"}]});
    assert_eq!(api::project_of(&ineligible), None);
    assert!(!api::parse_plan(&ineligible).unwrap().active);
    assert!(api::parse_plan(&json!({})).is_none());
}

// --- retrieveUserQuotaSummary -------------------------------------------------

/// Shape of a live `retrieveUserQuotaSummary` response (2026-12-08), with
/// usage filled in so the mapping is exercised.
fn quota_summary() -> serde_json::Value {
    json!({
        "groups": [
            {
                "buckets": [
                    {"bucketId": "gemini-weekly", "displayName": "Weekly Limit Remaining",
                     "window": "weekly", "resetTime": "2026-12-15T18:32:02Z",
                     "remainingFraction": 0.25},
                    {"bucketId": "gemini-5h", "displayName": "Five Hour Limit Remaining",
                     "window": "5h", "resetTime": "2026-12-08T23:00:00Z",
                     "remainingFraction": 0.9}
                ],
                "displayName": "Gemini Models",
                "description": "Models within this group: Gemini Flash, Gemini Pro"
            },
            {
                "buckets": [
                    {"bucketId": "3p-weekly", "displayName": "Weekly Limit Remaining",
                     "window": "weekly", "remainingFraction": 1},
                    {"bucketId": "3p-5h", "displayName": "Five Hour Limit Remaining",
                     "window": "5h", "resetTime": "2026-12-08T20:00:00Z",
                     "remainingFraction": 0}
                ],
                "displayName": "Claude and GPT models",
                "description": "Models within this group: Claude Opus, Claude Sonnet, GPT-OSS"
            }
        ],
        "description": "Within each group, models share a weekly limit and a 5-hour limit."
    })
}

fn approx(a: Option<f64>, b: f64) -> bool {
    a.is_some_and(|a| (a - b).abs() < 1e-9)
}

#[test]
fn primary_group_maps_to_session_and_weekly() {
    let (windows, reported) = api::parse_quota_summary(&quota_summary(), false);
    let ids: Vec<&str> = windows.iter().map(|w| w.id.as_str()).collect();
    assert_eq!(ids, ["session", "weekly"]);
    assert_eq!(windows[0].label, "5h");
    assert!(approx(windows[0].utilization, 10.0));
    assert_eq!(
        windows[0].resets_at.unwrap().to_rfc3339(),
        "2026-12-08T23:00:00+00:00"
    );
    assert_eq!(windows[1].label, "7d");
    assert!(approx(windows[1].utilization, 75.0));

    // The other group rides along as scoped limits, labelled by group.
    let scoped: Vec<(&str, &str)> = reported
        .scoped_limits
        .iter()
        .map(|w| (w.id.as_str(), w.label.as_str()))
        .collect();
    assert_eq!(
        scoped,
        [
            ("3p-weekly", "Claude and GPT models 7d"),
            ("3p-5h", "Claude and GPT models 5h")
        ]
    );
    assert!(approx(reported.scoped_limits[0].utilization, 0.0));
    assert!(reported.scoped_limits[0].resets_at.is_none());
    assert!(approx(reported.scoped_limits[1].utilization, 100.0));
    assert!(reported.reset_grants.is_empty());
}

#[test]
fn free_tier_keeps_only_the_primary_group() {
    // Matches `agy -p /usage`, which hides the third-party group on free plans.
    let (windows, reported) = api::parse_quota_summary(&quota_summary(), true);
    assert_eq!(windows.len(), 2);
    assert!(reported.scoped_limits.is_empty());
}

#[test]
fn live_free_tier_shape_matches_the_agy_oracle() {
    // agy's `/usage` reported: Gemini Models / gemini-weekly / weekly /
    // remaining_fraction 1 / reset 2026-12-15T18:23:39Z — and nothing else.
    let body = json!({
        "groups": [
            {"buckets": [{"bucketId": "gemini-weekly", "displayName": "Weekly Limit Remaining",
                          "window": "weekly", "resetTime": "2026-12-15T18:23:39Z",
                          "remainingFraction": 1}],
             "displayName": "Gemini Models"},
            {"buckets": [{"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 1},
                         {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 1}],
             "displayName": "Claude and GPT models"}
        ]
    });
    let (windows, reported) = api::parse_quota_summary(&body, true);
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].id, "weekly");
    assert!(approx(windows[0].utilization, 0.0));
    assert_eq!(
        windows[0].resets_at.unwrap().to_rfc3339(),
        "2026-12-15T18:23:39+00:00"
    );
    assert!(reported.is_empty());
    // Into the core's cache shape: weekly only, no session.
    let snap = UsageSnapshot {
        windows,
        fetched_at: Utc::now(),
        plan: None,
        reported,
    };
    let cu = crate::rows::cached_from_usage_snapshot(&snap);
    assert_eq!(cu.weekly_pct, Some(0.0));
    assert_eq!(cu.session_pct, None);
}

#[test]
fn gemini_group_is_primary_wherever_it_sits() {
    let body = json!({"groups": [
        {"displayName": "Claude and GPT models",
         "buckets": [{"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.5}]},
        {"displayName": "Gemini Models",
         "buckets": [{"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.8}]}
    ]});
    let (windows, reported) = api::parse_quota_summary(&body, false);
    assert_eq!(windows.len(), 1);
    assert!(approx(windows[0].utilization, 20.0));
    assert_eq!(reported.scoped_limits[0].id, "3p-weekly");
}

#[test]
fn summary_without_gemini_group_leaves_usage_unknown() {
    // What the backend sent to a non-`cli/` User-Agent on an Ultra account
    // (2026-12-09) while agy's Gemini group was 1-3% used: only the untouched
    // third-party group. It must not stand in as session/weekly and read 0%.
    let body = json!({"groups": [
        {"displayName": "Claude and GPT models", "buckets": [
            {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 1},
            {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 1}
        ]}
    ]});
    let (windows, reported) = api::parse_quota_summary(&body, false);
    assert!(windows.is_empty(), "{windows:?}");
    let scoped: Vec<&str> = reported
        .scoped_limits
        .iter()
        .map(|w| w.id.as_str())
        .collect();
    assert_eq!(scoped, ["3p-weekly", "3p-5h"]);
    let snap = UsageSnapshot {
        windows,
        fetched_at: Utc::now(),
        plan: None,
        reported,
    };
    let cu = crate::rows::cached_from_usage_snapshot(&snap);
    assert_eq!(cu.session_pct, None);
    assert_eq!(cu.weekly_pct, None);

    // Free tier keeps only the primary group, so nothing at all.
    let (windows, reported) = api::parse_quota_summary(&body, true);
    assert!(windows.is_empty() && reported.scoped_limits.is_empty());
}

#[test]
fn odd_buckets_degrade_gracefully() {
    let body = json!({"groups": [{"displayName": "Gemini Models", "buckets": [
        {"bucketId": "gemini-weekly", "window": "weekly", "remainingAmount": "40"},
        {"bucketId": "gemini-daily", "window": "daily", "remainingFraction": 0.5},
        {"bucketId": "gemini-5h", "window": "5h", "disabled": true, "remainingFraction": 0},
        {"bucketId": "gemini-weekly-2", "window": "weekly", "remainingFraction": 1.7}
    ]}]});
    let (windows, reported) = api::parse_quota_summary(&body, false);
    // An amount without a denominator gives no percentage; a disabled bucket
    // is skipped; only the first weekly bucket fills the fixed window.
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].id, "weekly");
    assert_eq!(windows[0].utilization, None);
    let scoped: Vec<&str> = reported
        .scoped_limits
        .iter()
        .map(|w| w.id.as_str())
        .collect();
    assert_eq!(scoped, ["gemini-daily", "gemini-weekly-2"]);
    assert_eq!(reported.scoped_limits[0].label, "Gemini Models daily");
    // Out-of-range fractions clamp.
    assert!(approx(reported.scoped_limits[1].utilization, 0.0));

    let (w, r) = api::parse_quota_summary(&json!({}), false);
    assert!(w.is_empty() && r.is_empty());
}

#[test]
fn banked_resets_become_reset_grants() {
    let mut body = quota_summary();
    body["bankedResets"] = json!([
        {"resetId": "r1", "displayLabel": "Launch reset", "expireTime": "2027-01-01T00:00:00Z",
         "claimable": true, "remainingCount": 2, "bucketIds": ["gemini-weekly", "3p-5h", "gone"]},
        {"resetId": "r2", "ineligibleReason": "QUOTA_SUMMARY_BANKED_RESET_INELIGIBLE_REASON_USAGE_BELOW_THRESHOLD",
         "bucketIds": ["gemini-5h"]},
        {"displayLabel": "no id, skipped"}
    ]);
    let (_, reported) = api::parse_quota_summary(&body, false);
    let g = &reported.reset_grants;
    assert_eq!(g.len(), 2);
    assert_eq!(g[0].label, "Launch reset");
    assert_eq!(g[0].resets_left, 2);
    assert!(g[0].usable_now);
    assert_eq!(
        g[0].expires_at.unwrap().to_rfc3339(),
        "2027-01-01T00:00:00+00:00"
    );
    assert!(g[0].clears_weekly());
    assert!(!g[0].clears_session());
    assert_eq!(g[0].clears[0].pct, Some(75.0));
    assert_eq!(g[0].clears[1].key, "3p-5h");
    assert_eq!(g[0].clears[2].key, "gone");
    assert!(g[0].is_ready());
    // Count omitted (proto3 zero-drop) still means one reset; not claimable.
    assert_eq!(g[1].resets_left, 1);
    assert!(!g[1].usable_now);
    assert!(g[1].clears_session());
    assert!(!g[1].is_ready());
    assert_ne!(g[0].id, g[1].id);
}

#[test]
fn client_secrets_are_found_in_binary_bytes() {
    // Built at runtime so the source holds nothing secret-shaped.
    let prefix = format!("{}-", "GOCSPX");
    let a = format!("{prefix}{}", "a".repeat(28));
    let b = format!("{prefix}{}", "B_9-".repeat(7));
    let too_long = format!("{prefix}{}", "c".repeat(29));
    let too_short = format!("{prefix}{}", "d".repeat(27));
    let bytes =
        format!("\x00junk{a}\x00more\x01{too_long}\x02{b}\x03{prefix}\x00{a}\x07{too_short}\x00");
    // A longer run (Go packs literals together) yields its first 28 chars.
    let packed = format!("{prefix}{}", "c".repeat(28));
    assert_eq!(api::scan_client_secrets(bytes.as_bytes()), [a, packed, b]);
    assert!(api::scan_client_secrets(b"").is_empty());
    assert!(api::scan_client_secrets(prefix.as_bytes()).is_empty());
}

// ---------------------------------------------------------------------------
// Credits, browser login, launch, context
// ---------------------------------------------------------------------------

#[test]
fn g1_credits_match_agy_credits() {
    // Live Ultra shape (2026-12-09): agy `/credits` said 0; proto3 JSON drops
    // a zero `creditAmount`. Zero is not worth a row.
    let zero = json!({"paidTier": {"id": "g1-ultra-tier", "availableCredits": [
        {"creditType": "GOOGLE_ONE_AI", "minimumCreditAmountForUsage": "50"}
    ]}});
    assert_eq!(api::parse_credits(&zero), None);
    let some = json!({"paidTier": {"availableCredits": [
        {"creditType": "OTHER", "creditAmount": "9"},
        {"creditType": "GOOGLE_ONE_AI", "creditAmount": "1250"}
    ]}});
    let c = api::parse_credits(&some).unwrap();
    let bal = c.balance.clone().unwrap();
    assert_eq!((bal.amount_minor, bal.exponent), (1250, 0));
    assert_eq!(bal.unit, crate::providers::trait_def::Money::CREDITS);
    // A balance only: spending credits past the quota is an agy setting.
    assert!(!c.enabled && c.spendable().is_none());
    assert_eq!(
        api::parse_credits(&json!({"currentTier": {"id": "free-tier"}})),
        None
    );
}

#[test]
fn a_new_login_blob_is_what_agy_would_store() {
    let grant = TokenGrant {
        access: "ya29.new".into(),
        refresh: Some("1//new-rt".into()),
        expires_in_secs: 3599,
    };
    let blob = new_blob(&grant, "user@example.com").unwrap();
    let d = decode_blob(&blob).unwrap();
    assert_eq!(d.wrapped, keyring_wraps());
    assert_eq!(email_of(&d).as_deref(), Some("user@example.com"));
    assert_eq!(d.json["auth_method"], "consumer");
    assert_eq!(d.json["token"]["token_type"], "Bearer");
    let g = AntigravityProvider.parse_stored_blob(&blob).unwrap();
    assert_eq!(g.access, "ya29.new");
    assert_eq!(g.refresh.as_deref(), Some("1//new-rt"));
    assert!(g.expires_in_secs > 3500);
    // ...and it is accepted as the active login.
    let captured = capture_blob(blob).unwrap();
    assert_eq!(captured.identity.email.as_deref(), Some("user@example.com"));
}

#[test]
fn login_spec_is_googles_installed_app_flow() {
    let s = AntigravityProvider.login_spec();
    assert_eq!(s.client_id, api::CLIENT_ID);
    assert_eq!(s.token_url, "https://oauth2.googleapis.com/token");
    assert!(s.authorize_url.starts_with("https://accounts.google.com/"));
    assert_eq!(s.redirect_host, "127.0.0.1");
    assert_eq!(s.redirect_port, None);
    assert!(s
        .extra_authorize_params
        .contains(&("access_type", "offline")));
    assert!(s.extra_authorize_params.contains(&("prompt", "consent")));
    assert!(s
        .scopes
        .contains(&"https://www.googleapis.com/auth/cloud-platform"));
    assert_eq!(s.token_request, TokenRequestStyle::Form);
}

/// Google rejects sign-in in embedded web views ("browser not supported"),
/// so Antigravity's login must go to the default browser.
#[test]
fn login_refuses_the_embedded_window() {
    assert!(!AntigravityProvider.embedded_window_allowed());
}

#[test]
fn complete_login_needs_both_tokens() {
    let err = AntigravityProvider
        .complete_login(&json!({"access_token": "ya29.x", "expires_in": 3599}))
        .unwrap_err();
    assert!(format!("{err}").contains("refresh_token"), "{err}");
}

#[test]
fn launch_runs_agy_and_continue_resumes() {
    let fresh = launch_command(LaunchMode::Fresh);
    assert!(fresh.get_program().to_string_lossy().ends_with("agy"));
    assert_eq!(fresh.get_args().count(), 0);
    let cont = launch_command(LaunchMode::Continue);
    let args: Vec<_> = cont.get_args().collect();
    assert_eq!(args, ["--continue"]);
}

mod context_tests {
    use super::super::context::{self, rule_load, RuleLoad, RULE_MAX_BYTES};
    use crate::context_ledger::ItemKind;
    use serde_json::json;
    use std::fs;
    use std::path::Path;

    fn write(p: &Path, text: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    #[test]
    fn rule_triggers_load_as_documented() {
        // always_on injects the body only (captured agy 1.5.27 prompt).
        assert_eq!(
            rule_load("---\ntrigger: always_on\n---\nbody\n"),
            RuleLoad::Full("body\n".into())
        );
        assert_eq!(
            rule_load("---\ntrigger: model_decision\ndescription: \"Use for SQL\"\n---\nbody"),
            RuleLoad::Description("Use for SQL".into())
        );
        assert_eq!(
            rule_load("---\ntrigger: glob\nglobs: *.rs\n---\nx"),
            RuleLoad::Nothing
        );
        assert_eq!(rule_load("---\ntrigger: manual\n---\nx"), RuleLoad::Nothing);
        assert_eq!(rule_load("no frontmatter"), RuleLoad::Nothing);
        assert_eq!(
            rule_load("---\ntrigger: always_on\nunterminated"),
            RuleLoad::Nothing
        );
    }

    #[test]
    fn mcp_skips_disabled_servers() {
        let cfg = json!({"mcpServers": {
            "on": {"command": "x"},
            "off": {"command": "y", "disabled": true}
        }});
        let names: Vec<String> = context::mcp_servers(&cfg)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(names, ["on"]);
    }

    #[test]
    fn discovery_follows_agy_docs() {
        let home = tempfile::tempdir().unwrap();
        let g = home.path().join(".gemini");
        write(&g.join("GEMINI.md"), "global gemini");
        write(&g.join("config/AGENTS.md"), "config agents");
        write(
            &g.join("config/rules/on.md"),
            "---\ntrigger: always_on\n---\nalways",
        );
        write(
            &g.join("config/rules/dec.md"),
            "---\ntrigger: model_decision\ndescription: db work\n---\nlong body",
        );
        write(
            &g.join("config/rules/man.md"),
            "---\ntrigger: manual\n---\nnever",
        );
        write(
            &g.join("config/skills/dup/SKILL.md"),
            "---\nname: dup\ndescription: global\n---\n",
        );
        write(
            &g.join("skills/dup/SKILL.md"),
            "---\nname: dup\ndescription: cli wins\n---\n",
        );
        write(
            &g.join("antigravity-cli/builtin/skills/auto/SKILL.md"),
            "---\nname: auto\ndescription: builtin\n---\nbody",
        );
        write(
            &home.path().join(".agents/skills/shared/SKILL.md"),
            "---\nname: shared\ndescription: npx skills\n---\n",
        );
        write(
            &home.path().join(".agents/skills/hidden/SKILL.md"),
            "---\nname: hidden\ndescription: x\ndisable-model-invocation: true\n---\n",
        );
        write(
            &home.path().join(".claude/skills/claude-only/SKILL.md"),
            "---\nname: claude-only\ndescription: not read by agy\n---\n",
        );
        write(&g.join("config/mcp_config.json"), ""); // agy's empty default

        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".git")).unwrap();
        let proj = repo.path().join("app");
        write(&repo.path().join("AGENTS.md"), "root agents");
        write(&proj.join("GEMINI.md"), "project gemini");
        write(
            &proj.join(".agents/rules/p.md"),
            "---\ntrigger: always_on\n---\nproject rule",
        );
        write(
            &proj.join("sub/AGENTS.md"),
            "below the workspace: never loaded",
        );
        write(
            &proj.join(".agents/agents/rev.md"),
            "---\nname: rev\ndescription: reviewer\n---\n",
        );

        let items = context::collect_from(Some(home.path().to_path_buf()), Some(&proj)).unwrap();
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        for want in [
            "Global GEMINI.md (~/.gemini)",
            "Global AGENTS.md (~/.gemini/config)",
            "Global rule: on",
            "Global rule: dec (on demand)",
            "Project GEMINI.md",
            "Project rule: p",
            "Personal skill: dup",
            "Personal skill: shared",
            "Project agent: rev",
        ] {
            assert!(names.contains(&want), "missing {want}: {names:?}");
        }
        assert!(
            names.iter().any(|n| n.starts_with("AGENTS.md (")),
            "repo root: {names:?}"
        );
        assert!(
            !names.contains(&"Global rule: man"),
            "manual rule loaded: {names:?}"
        );
        assert!(
            !names.contains(&"Global skill: dup"),
            "dup counted twice: {names:?}"
        );
        assert!(
            !items.iter().any(|i| i.path.ends_with("sub/AGENTS.md")),
            "subfolder loaded: {names:?}"
        );
        let dec = items
            .iter()
            .find(|i| i.name == "Global rule: dec (on demand)")
            .unwrap();
        assert!(dec.content_bytes < "long body".len() + 200);
        let kinds = |k: ItemKind| items.iter().filter(|i| i.kind == k).count();
        for gone in [
            "Built-in skill: auto",
            "Personal skill: hidden",
            "Personal skill: claude-only",
        ] {
            assert!(!names.contains(&gone), "{gone} listed: {names:?}");
        }
        let on = items.iter().find(|i| i.name == "Global rule: on").unwrap();
        assert_eq!(
            on.content_bytes,
            "always".len(),
            "frontmatter is not injected"
        );
        assert_eq!(
            dec.content_bytes,
            format!("- file://{}: db work\n", dec.path.display()).len()
        );
        assert_eq!(kinds(ItemKind::Skill), 2);
        assert_eq!(kinds(ItemKind::SubagentDef), 1);
        assert_eq!(kinds(ItemKind::McpTools), 0);
    }

    #[test]
    fn a_rule_is_cut_at_agys_cap() {
        let home = tempfile::tempdir().unwrap();
        let big = "x".repeat(RULE_MAX_BYTES * 2);
        write(&home.path().join(".gemini/GEMINI.md"), &big);
        let items = context::collect_from(Some(home.path().to_path_buf()), None).unwrap();
        assert_eq!(items[0].content_bytes, RULE_MAX_BYTES);
    }
}

#[test]
fn skill_lines_match_agys_prompt() {
    use super::context::{frontmatter, skill_line};
    let p = std::path::Path::new("/h/.agents/skills/x/SKILL.md");
    // Captured: `- zz-test-skill (/…/SKILL.md): ZZ_SKILL_DESC`.
    let (name, line) =
        skill_line("---\nname: zz\ndescription: \"Does Z\"\n---\nbody", p, "x").unwrap();
    assert_eq!(name, "zz");
    assert_eq!(line, "- zz (/h/.agents/skills/x/SKILL.md): Does Z\n");
    // The name comes from the frontmatter, else the folder (antigravity_guide
    // is offered as `antigravity-guide`).
    assert_eq!(skill_line("no frontmatter", p, "x").unwrap().0, "x");
    assert!(skill_line(
        "---\nname: n\ndisable-model-invocation: true\n---\n",
        p,
        "x"
    )
    .is_none());
    // Folded descriptions join their lines.
    let (pairs, body) =
        frontmatter("---\nname: a\ndescription: >\n  one\n  two\nmeta:\n  k: v\n---\nB").unwrap();
    assert_eq!(pairs[1], ("description".to_string(), "one two".to_string()));
    assert_eq!(body, "B");
    assert!(frontmatter("---\nunterminated").is_none());
}

/// Current agy reads only `gemini`/`antigravity-unified`; a switch that wrote
/// only the legacy item left agy signed in to the old account.
#[test]
fn switch_targets_the_item_current_agy_reads() {
    assert_eq!(KEYRING_SERVICE, "gemini");
    assert_eq!(KEYRING_ACCOUNT_UNIFIED, "antigravity-unified");
    assert_eq!(KEYRING_ACCOUNT_LEGACY, "antigravity");
}

#[test]
fn unified_item_wins_and_legacy_is_the_fallback() {
    let u = agy_blob("new@example.com", "ya29.u", "1//u", &far_future());
    let l = agy_blob("old@example.com", "ya29.l", "1//l", &far_future());
    let got = pick_slot(Some(u.clone()), || {
        panic!("legacy read when unified exists")
    })
    .unwrap();
    assert_eq!(got.as_deref(), Some(u.as_str()));
    assert_eq!(
        pick_slot(None, || Ok(Some(l.clone()))).unwrap(),
        Some(l.clone())
    );
    assert_eq!(
        pick_slot(Some("  ".into()), || Ok(Some(l.clone()))).unwrap(),
        Some(l)
    );
    assert_eq!(pick_slot(None, || Ok(None)).unwrap(), None);
}

/// agy's unified sign-in mints tokens for a second OAuth client; the consumer
/// client answers them with `unauthorized_client`. That must move refresh on
/// to the next client, not flag the account for re-login.
#[test]
fn refresh_rejections_pick_the_next_secret_client_or_give_up() {
    use api::{classify_rejection, Attempt};
    assert!(matches!(
        classify_rejection(r#"{"error":"invalid_client"}"#),
        Attempt::WrongSecret
    ));
    assert!(matches!(
        classify_rejection(r#"{"error":"unauthorized_client","error_description":"Unauthorized"}"#),
        Attempt::WrongClient
    ));
    assert!(matches!(
        classify_rejection(r#"{"error":"invalid_grant"}"#),
        Attempt::Done(Err(ProviderError::Auth))
    ));
    assert!(matches!(
        classify_rejection("{}"),
        Attempt::Done(Err(ProviderError::Other(_)))
    ));
    assert_ne!(api::CLIENT_ID, api::UNIFIED_CLIENT_ID);
}

/// Google's quota is an exact remaining fraction, so only a window within a
/// hundredth of a point of the limit counts as blocked (whole-percent providers
/// use 100), and its readings are exact, not whole percents.
#[test]
fn usage_model_is_exact() {
    let m = AntigravityProvider.usage_model();
    assert_eq!(m, crate::autoswap::availability::UsageModel::EXACT);
    assert!((m.used_up - 99.99).abs() < 1e-9);
    assert!(!m.whole_percent);
}

/// A running agy never re-reads the keychain, so a swap tells the user to
/// restart it with `agy -c` (which resumes the conversation).
#[test]
fn restart_notice_names_the_account_and_agy_c() {
    let msg = restart_notice_text("next@example.com");
    assert!(msg.contains("next@example.com"));
    assert!(msg.contains("`agy -c`"));
}

/// Live 2026-12-23: an Ultra account signed in through agy 1.6 was answered
/// "client not supported" and usagio called it unsubscribed, then swapped off
/// it. A refused client says nothing about the plan.
#[test]
fn a_refused_client_is_not_a_lapsed_plan() {
    for reason in ["GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT", "UNSUPPORTED_CLIENT"] {
        let load = json!({"ineligibleTiers": [{"tierId": "free-tier", "reasonCode": reason}]});
        assert!(api::parse_plan(&load).is_none(), "{reason}");
        let msg = api::no_project_error(&load).to_string();
        assert!(msg.contains(reason) && msg.contains("update"), "{msg}");
    }
    let msg = api::no_project_error(&json!({})).to_string();
    assert!(msg.contains("run `agy` once"), "{msg}");
}

#[test]
fn only_transient_rpc_failures_are_retried() {
    let run = |answers: Vec<PResult<u8>>| {
        let mut left = answers.into_iter();
        let mut calls = 0;
        let got = api::with_retries(Duration::ZERO, || {
            calls += 1;
            left.next().unwrap()
        });
        (got, calls)
    };
    let hung = || Err(ProviderError::Transient("timed out".into()));

    let (got, calls) = run(vec![hung(), hung(), Ok(7)]);
    assert!(matches!(got, Ok(7)));
    assert_eq!(calls, 3);

    let (got, calls) = run((0..api::RPC_ATTEMPTS).map(|_| hung()).collect());
    assert!(matches!(got, Err(ProviderError::Transient(_))));
    assert_eq!(calls, api::RPC_ATTEMPTS);

    let (got, calls) = run(vec![Err(ProviderError::Auth)]);
    assert!(matches!(got, Err(ProviderError::Auth)));
    assert_eq!(calls, 1);
    let limited = ProviderError::RateLimited {
        retry_after_secs: None,
    };
    assert_eq!(run(vec![Err(limited)]).1, 1);
}

#[test]
fn client_ids_are_found_in_binary_bytes() {
    let suffix = ".apps.googleusercontent.com";
    let a = format!("30060185654-{}{suffix}", "a1".repeat(16));
    let b = format!("1071006060591-{}{suffix}", "z".repeat(32));
    let short_body = format!("1071006060591-{}{suffix}", "z".repeat(31));
    let short_number = format!("123-{}{suffix}", "z".repeat(32));
    let bytes = format!("\x00x{a}https://x{b}\x01{a}\x00{short_body}\x00{short_number}{suffix}");
    assert_eq!(
        api::scan_client_ids(bytes.as_bytes()),
        [a.clone(), b.clone()]
    );
    assert!(api::scan_client_ids(b"").is_empty());
    assert!(api::scan_client_ids(suffix.as_bytes()).is_empty());
    // An ID whose number may be cut off by a chunk boundary is not trusted.
    assert!(api::scan_client_ids(a.as_bytes()).is_empty());

    // Known clients first, then whatever else the installed agy carries.
    let ids = api::refresh_clients(&[a.clone(), api::UNIFIED_CLIENT_ID.to_string()]);
    assert_eq!(ids, [api::CLIENT_ID, api::UNIFIED_CLIENT_ID, a.as_str()]);
}

/// A later agy's sign-in client, unknown to this source, still refreshes; and
/// a login is only called dead once every client has turned it down.
#[test]
fn refresh_finds_the_client_a_token_belongs_to() {
    use api::{refresh_via, Attempt, Refreshed};
    let ids: Vec<String> = ["old", "new"].map(String::from).to_vec();
    let secrets = |_: &str| ["s-old", "s-new"].map(String::from).to_vec();
    let fresh = || Refreshed {
        access_token: "ya29.n".into(),
        refresh_token: None,
        expires_in: 3599,
    };

    let got = refresh_via(&ids, secrets, |id, secret| match (id, secret) {
        ("old", "s-old") => Attempt::WrongClient,
        ("new", "s-new") => Attempt::Done(Ok(fresh())),
        _ => Attempt::WrongSecret,
    });
    assert_eq!(got.unwrap(), fresh());

    let refused = refresh_via(&ids, secrets, |_, _| Attempt::WrongClient);
    assert!(matches!(refused, Err(ProviderError::Auth)));

    // "new" could not be asked, so the login may be fine.
    let unsure = refresh_via(&ids, secrets, |id, _| match id {
        "old" => Attempt::WrongClient,
        _ => Attempt::WrongSecret,
    });
    assert!(matches!(unsure, Err(ProviderError::Other(_))));

    let no_agy = refresh_via(&ids, |_| Vec::new(), |_, _| Attempt::WrongSecret);
    assert!(no_agy.unwrap_err().to_string().contains("not installed"));
}

/// A poll and a swap-target check both store what Google answers now: used is
/// `1 - remainingFraction`, also when that is lower than the last reading and
/// the reset time hasn't moved. Google can lower an account's usage mid-week.
#[test]
fn usage_is_one_minus_the_remaining_fraction_even_when_it_fell() {
    use crate::endpoints::{set_test_override, Endpoint};
    use crate::store::{CachedUsage, ProviderAccount, State};
    use crate::test_support::{spawn_mock_usage_server, uniq, with_claude_home, POLL_ACTIVE_LOCK};

    const REMAINING: f64 = 0.6740741729736328;
    let weekly_reset = (chrono::Utc::now() + chrono::Duration::days(4)).to_rfc3339();
    let session_reset = (chrono::Utc::now() + chrono::Duration::hours(3)).to_rfc3339();
    // One body answers both RPCs: each reads only its own fields.
    let body = json!({
        "cloudaicompanionProject": "p",
        "paidTier": { "id": "g1-ultra-tier" },
        "groups": [{
            "displayName": "Gemini Models",
            "buckets": [
                { "bucketId": "gemini-weekly", "window": "weekly",
                  "remainingFraction": REMAINING, "resetTime": weekly_reset },
                { "bucketId": "gemini-5h", "window": "5h",
                  "remainingFraction": 0.75, "resetTime": session_reset },
            ],
        }],
    })
    .to_string();

    let _poll = POLL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for path in ["poll", "swap check"] {
        with_claude_home("scratch-json@e.com", |_| {
            let key = uniq("agy-fell");
            let mut st = State::default();
            st.upsert_provider_account(
                "antigravity",
                ProviderAccount {
                    key: key.clone(),
                    secret_blob: agy_blob(&key, "ya29.fake", "1//fake-rt", &far_future()),
                    access_token: "ya29.fake".into(),
                    refresh_token: "1//fake-rt".into(),
                    expires_at: chrono::Utc::now().timestamp() + 86_400,
                    identity_email: Some(key.clone()),
                    cached_usage: Some(CachedUsage {
                        session_pct: Some(40.0),
                        weekly_pct: Some(43.34027),
                        session_reset: Some(session_reset.clone()),
                        weekly_reset: Some(weekly_reset.clone()),
                        fetched_at: chrono::Utc::now().timestamp() - 3_600,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
            st.save().unwrap();

            let (url, _hits) = spawn_mock_usage_server(200, body.clone());
            set_test_override(Endpoint::AntigravityApi, Some(&format!("{url}/v1internal")));
            if path == "poll" {
                crate::poll::providers::refresh_provider_usage_caches(true, 95.0);
            } else {
                assert!(
                    crate::watch::cycle::verify_swap_target_detailed("antigravity", &key).is_ok()
                );
            }
            set_test_override(Endpoint::AntigravityApi, None);

            let st = State::load().unwrap();
            let got = st
                .find_provider_account("antigravity", &key)
                .and_then(|a| a.cached_usage.clone())
                .unwrap();
            let near = |got: Option<f64>, want: f64| got.is_some_and(|g| (g - want).abs() < 1e-6);
            assert!(
                near(got.weekly_pct, (1.0 - REMAINING) * 100.0),
                "{path}: weekly {:?}",
                got.weekly_pct
            );
            assert!(
                near(got.session_pct, 25.0),
                "{path}: session {:?}",
                got.session_pct
            );
        });
    }
}
