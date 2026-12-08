//! Keeping a stored Claude account's `oauthAccount` identity (plan, org,
//! display name) current: from `~/.claude.json` for the active login, and from
//! the profile endpoint for every account on a slow cadence.

use serde_json::Value;

use super::usage;
use crate::providers::trait_def::{IdentityRefresh, IdentitySnapshot, IdentityUpdate};
use crate::store::ProviderAccount;

/// The stored `oauthAccount` object, if captured.
pub(super) fn oauth_account(a: &ProviderAccount) -> Option<&Value> {
    a.identity_native_blob
        .get("oauthAccount")
        .filter(|x| x.is_object())
}

fn str_of<'a>(o: Option<&'a Value>, k: &str) -> Option<&'a str> {
    o?.get(k)?.as_str()
}

/// The plan label Claude's identity implies ("Max 20x", "Pro", …).
pub(super) fn plan_label_for(a: &ProviderAccount) -> Option<String> {
    if a.no_subscription {
        return Some(a.plan.clone().unwrap_or_else(|| "Free".to_string()));
    }
    let oa = oauth_account(a);
    let inferred = usage::plan_label(
        None,
        str_of(oa, "organizationType"),
        str_of(oa, "organizationRateLimitTier"),
    );
    // A profile response without a display name only repeats the old tier
    // mapping. It must not mask the vendor's explicit name saved earlier.
    if a.plan.is_some() && a.plan != inferred {
        return a.plan.clone();
    }
    usage::plan_label(
        str_of(oa, "planDisplayName"),
        str_of(oa, "organizationType"),
        str_of(oa, "organizationRateLimitTier"),
    )
}

/// `account` with `incoming`'s non-null `oauthAccount` fields merged in, and
/// the plan label that implies. A tier change without a display name drops
/// the stale display name so the tier mapping shows.
fn merged(account: &ProviderAccount, incoming: &Value) -> Option<IdentityUpdate> {
    let fields = incoming.as_object()?;
    let mut saved = oauth_account(account)
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let tier_changed = ["organizationType", "organizationRateLimitTier"]
        .iter()
        .any(|key| {
            incoming
                .get(*key)
                .is_some_and(|value| !value.is_null() && saved.get(*key) != Some(value))
        });
    let named = incoming
        .get("planDisplayName")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(String::from);
    if tier_changed && named.is_none() {
        if let Some(o) = saved.as_object_mut() {
            o.remove("planDisplayName");
        }
    }
    for (key, value) in fields {
        if !value.is_null() {
            saved[key] = value.clone();
        }
    }
    let plan = if account.no_subscription {
        None
    } else if named.is_some() {
        named
    } else if tier_changed {
        usage::plan_label(
            None,
            str_of(Some(&saved), "organizationType"),
            str_of(Some(&saved), "organizationRateLimitTier"),
        )
    } else {
        None
    };
    let identity = IdentitySnapshot {
        email: str_of(Some(&saved), "emailAddress").map(String::from),
        uuid: str_of(Some(&saved), "accountUuid").map(String::from),
        display_name: str_of(Some(&saved), "displayName").map(String::from),
        native_blob: serde_json::json!({
            "oauthAccount": saved,
            "userID": account.identity_native_blob.get("userID").cloned().unwrap_or(Value::Null),
        }),
    };
    Some(IdentityUpdate {
        identity,
        plan,
        subscription_active: None,
    })
}

/// Whether `update` would change anything stored on `account`.
fn changes(account: &ProviderAccount, update: &IdentityUpdate) -> bool {
    update.identity.native_blob != account.identity_native_blob
        || update
            .plan
            .as_ref()
            .is_some_and(|p| account.plan.as_ref() != Some(p))
        || update
            .subscription_active
            .is_some_and(|active| account.no_subscription == active)
}

impl IdentityRefresh for super::ClaudeProvider {
    fn needs_backfill(&self, account: &ProviderAccount) -> bool {
        oauth_account(account).is_none()
    }

    fn merge_live_identity(
        &self,
        account: &ProviderAccount,
        live: &IdentitySnapshot,
    ) -> Option<IdentityUpdate> {
        let incoming = live.native_blob.get("oauthAccount")?;
        // Claude Code stamps each profile fetch; never let an older snapshot
        // in ~/.claude.json overwrite a newer one we fetched ourselves.
        let saved_at = oauth_account(account)
            .and_then(|o| o.get("profileFetchedAt"))
            .and_then(|v| v.as_i64());
        let incoming_at = incoming.get("profileFetchedAt").and_then(|v| v.as_i64());
        if saved_at.is_some_and(|saved| incoming_at.is_none_or(|incoming| incoming < saved)) {
            return None;
        }
        if !crate::lifecycle::identity_fields_match(
            account.identity_uuid.as_deref(),
            account
                .identity_email
                .as_deref()
                .or(Some(account.key.as_str())),
            str_of(Some(incoming), "accountUuid"),
            str_of(Some(incoming), "emailAddress"),
        ) {
            return None;
        }
        merged(account, incoming).filter(|u| changes(account, u))
    }

    fn fetch_identity(
        &self,
        access_token: &str,
        account: &ProviderAccount,
    ) -> Option<IdentityUpdate> {
        let profile = usage::fetch_profile_metadata(access_token)?;
        let mut identity = usage::oauth_account_from_profile(&profile)?;
        let mut plan = usage::plan_status_from_profile(&profile)?;
        let email = str_of(Some(&identity), "emailAddress").map(String::from);
        let uuid = str_of(Some(&identity), "accountUuid").map(String::from);
        if plan.label.is_none() || (email.is_none() && uuid.is_none()) {
            return None;
        }
        if email
            .as_deref()
            .is_some_and(|e| !e.eq_ignore_ascii_case(crate::providers::key_email(&account.key)))
            || !crate::lifecycle::identity_fields_match(
                account.identity_uuid.as_deref(),
                account
                    .identity_email
                    .as_deref()
                    .or(Some(account.key.as_str())),
                uuid.as_deref(),
                email.as_deref(),
            )
        {
            crate::logging::log(&format!(
                "profile refresh: identity mismatch for account={} (profile email={} uuid={}); not saved",
                account.key,
                email.as_deref().unwrap_or("-"),
                uuid.as_deref().unwrap_or("-"),
            ));
            return None;
        }
        identity["profileFetchedAt"] = chrono::Utc::now().timestamp_millis().into();
        let mut update = merged(account, &identity)?;
        if plan.active {
            let oa = update.identity.native_blob.get("oauthAccount");
            plan.label = usage::plan_label(
                str_of(oa, "planDisplayName"),
                str_of(oa, "organizationType"),
                str_of(oa, "organizationRateLimitTier"),
            );
        }
        update.plan = plan.label.or(update.plan);
        update.subscription_active = Some(plan.active);
        Some(update)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn account(oa: Value) -> ProviderAccount {
        let mut a = ProviderAccount::from_captured(
            "a@x.io".into(),
            crate::providers::trait_def::CapturedAccount {
                identity: IdentitySnapshot {
                    email: Some("a@x.io".into()),
                    uuid: Some("u-1".into()),
                    display_name: None,
                    native_blob: json!({"oauthAccount": oa, "userID": "uid"}),
                },
                secret_blob: "{}".into(),
                tokens: crate::providers::trait_def::TokenGrant {
                    access: "a".into(),
                    refresh: Some("r".into()),
                    expires_in_secs: 3600,
                },
            },
        );
        a.plan = Some("Pro".into());
        a
    }

    fn live(oa: Value) -> IdentitySnapshot {
        IdentitySnapshot {
            email: oa["emailAddress"].as_str().map(String::from),
            uuid: oa["accountUuid"].as_str().map(String::from),
            display_name: None,
            native_blob: json!({"oauthAccount": oa, "userID": "other"}),
        }
    }

    #[test]
    fn live_tier_upgrade_updates_plan_and_keeps_user_id() {
        let a = account(json!({
            "emailAddress": "a@x.io", "accountUuid": "u-1",
            "organizationType": "claude_pro", "planDisplayName": "Pro"
        }));
        let u = super::super::ClaudeProvider
            .merge_live_identity(
                &a,
                &live(json!({
                    "emailAddress": "a@x.io", "accountUuid": "u-1",
                    "organizationType": "claude_max",
                    "organizationRateLimitTier": "default_claude_max_20x"
                })),
            )
            .expect("changed");
        assert_eq!(u.plan.as_deref(), Some("Max 20x"));
        assert_eq!(u.identity.native_blob["userID"], "uid");
        assert!(u.identity.native_blob["oauthAccount"]
            .get("planDisplayName")
            .is_none());
    }

    #[test]
    fn live_identity_of_another_login_is_ignored() {
        let a = account(json!({"emailAddress": "a@x.io", "accountUuid": "u-1"}));
        let other = live(json!({"emailAddress": "b@x.io", "accountUuid": "u-2"}));
        assert!(super::super::ClaudeProvider
            .merge_live_identity(&a, &other)
            .is_none());
    }

    #[test]
    fn older_live_snapshot_never_overwrites_a_newer_fetch() {
        let a = account(json!({
            "emailAddress": "a@x.io", "accountUuid": "u-1", "profileFetchedAt": 200
        }));
        let stale = live(json!({
            "emailAddress": "a@x.io", "accountUuid": "u-1",
            "profileFetchedAt": 100, "organizationType": "claude_max"
        }));
        assert!(super::super::ClaudeProvider
            .merge_live_identity(&a, &stale)
            .is_none());
    }

    #[test]
    fn unchanged_live_identity_is_not_an_update() {
        let oa = json!({"emailAddress": "a@x.io", "accountUuid": "u-1"});
        let mut a = account(oa.clone());
        a.identity_native_blob = json!({"oauthAccount": oa.clone(), "userID": "uid"});
        assert!(super::super::ClaudeProvider
            .merge_live_identity(&a, &live(oa))
            .is_none());
    }

    #[test]
    fn plan_label_prefers_an_explicit_saved_name() {
        let mut a = account(json!({"organizationType": "claude_max"}));
        a.plan = Some("Max (custom)".into());
        assert_eq!(plan_label_for(&a).as_deref(), Some("Max (custom)"));
        a.no_subscription = true;
        a.plan = None;
        assert_eq!(plan_label_for(&a).as_deref(), Some("Free"));
    }
}
