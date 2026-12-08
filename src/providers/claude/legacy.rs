//! Adopting Claude accounts from a pre-v3 `state.json`, where they lived in
//! the top-level `accounts`/`unparsed_accounts`/`active` fields (keychain
//! blob + `~/.claude.json` identity, epoch-MILLIS expiry) instead of
//! `providers.claude`.

use serde_json::Value;

use crate::providers::trait_def::LegacyAccounts;
use crate::store::ProviderAccount;

/// The key a raw legacy entry loads under: its `email`, else
/// `oauth_account.emailAddress`, else the pre-email `name`.
fn raw_key(e: &Value) -> Option<String> {
    e.get("email")
        .and_then(|x| x.as_str())
        .or_else(|| {
            e.get("oauth_account")
                .and_then(|o| o.get("emailAddress"))
                .and_then(|x| x.as_str())
        })
        .or_else(|| e.get("name").and_then(|x| x.as_str()))
        .filter(|k| !k.is_empty())
        .map(String::from)
}

/// Legacy expiry was epoch millis; anything that already looks like seconds
/// (a hand-edited entry) is kept.
fn expiry_secs(v: i64) -> i64 {
    if v > 100_000_000_000 {
        v / 1000
    } else {
        v
    }
}

fn str_field(o: &Value, k: &str) -> Option<String> {
    o.get(k).and_then(|x| x.as_str()).map(String::from)
}

fn account_from_legacy(obj: &Value, key: String) -> Option<ProviderAccount> {
    let access_token = str_field(obj, "access_token")?;
    let refresh_token = str_field(obj, "refresh_token")?;
    let oauth_account = obj.get("oauth_account").cloned().filter(|x| !x.is_null());
    let get_oa = |k: &str| oauth_account.as_ref().and_then(|o| str_field(o, k));
    Some(ProviderAccount {
        identity_email: Some(key.clone()),
        identity_uuid: get_oa("accountUuid"),
        identity_display_name: get_oa("displayName"),
        identity_native_blob: serde_json::json!({
            "oauthAccount": oauth_account.clone().unwrap_or(Value::Null),
            "userID": str_field(obj, "user_id"),
        }),
        key,
        secret_blob: str_field(obj, "keychain_blob").unwrap_or_default(),
        access_token,
        refresh_token,
        expires_at: expiry_secs(obj.get("expires_at").and_then(|x| x.as_i64()).unwrap_or(0)),
        cached_usage: obj
            .get("cached_usage")
            .and_then(|x| serde_json::from_value(x.clone()).ok()),
        notif_state: obj
            .get("notif_state")
            .and_then(|x| serde_json::from_value(x.clone()).ok())
            .unwrap_or_default(),
        needs_relogin: obj
            .get("needs_relogin")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        no_subscription: obj
            .get("no_subscription")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        plan: str_field(obj, "plan"),
        live_write_pending: str_field(obj, "live_write_pending"),
        identity_refresh_after: obj.get("profile_refresh_after").and_then(|x| x.as_i64()),
    })
}

/// Recover the Claude accounts a pre-v3 file kept at the top level.
pub(super) fn adopt(root: &Value) -> Option<LegacyAccounts> {
    let mut out = LegacyAccounts::default();
    // Map an old `name` -> email so a legacy `active` (a name) still resolves.
    let mut name_to_key: Vec<(String, String)> = Vec::new();
    // Usable entries first, then preserved raw ones (which may have been
    // repaired since); a raw entry whose key a usable one holds is dropped.
    let entries = ["accounts", "unparsed_accounts"]
        .into_iter()
        .filter_map(|f| root.get(f).and_then(|a| a.as_array()))
        .flatten();
    let mut raw: Vec<(Option<String>, Value)> = Vec::new();
    for obj in entries {
        let key = raw_key(obj);
        if let (Some(name), Some(k)) = (obj.get("name").and_then(|x| x.as_str()), key.as_deref()) {
            name_to_key.push((name.to_string(), k.to_string()));
        }
        let Some(acct) = key.clone().and_then(|k| account_from_legacy(obj, k)) else {
            raw.push((key, obj.clone()));
            continue;
        };
        // Duplicate keys (a hand-merged file): keep the newer grant.
        match out
            .accounts
            .iter_mut()
            .find(|a| a.key.eq_ignore_ascii_case(&acct.key))
        {
            Some(existing) if acct.expires_at > existing.expires_at => *existing = acct,
            Some(_) => {}
            None => out.accounts.push(acct),
        }
    }
    for (key, mut entry) in raw {
        let superseded = key
            .as_deref()
            .is_some_and(|k| out.accounts.iter().any(|a| a.key.eq_ignore_ascii_case(k)));
        if superseded {
            continue;
        }
        // The save guard counts raw entries by `key`.
        if let (Some(k), Some(o)) = (key, entry.as_object_mut()) {
            o.entry("key").or_insert(Value::String(k));
        }
        out.unparsed.push(entry);
    }
    for a in root
        .get("accounts")
        .and_then(|x| x.as_array())
        .into_iter()
        .flatten()
    {
        if let (Some(k), Some(store)) = (raw_key(a), str_field(a, "login_store")) {
            out.login_stores.insert(k.to_lowercase(), store);
        }
    }
    out.active = root.get("active").and_then(|x| x.as_str()).map(|a| {
        if out
            .accounts
            .iter()
            .any(|acc| acc.key.eq_ignore_ascii_case(a))
        {
            a.to_string()
        } else if let Some((_, k)) = name_to_key.iter().find(|(n, _)| n.eq_ignore_ascii_case(a)) {
            k.clone()
        } else {
            a.to_string()
        }
    });
    if out.accounts.is_empty() && out.unparsed.is_empty() {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn v2_claude_accounts_move_into_the_provider_slot() {
        let root = json!({
            "schema_version": 2,
            "active": "a@x.io",
            "accounts": [{
                "email": "a@x.io",
                "access_token": "at",
                "refresh_token": "rt",
                "expires_at": 1_900_000_000_000i64,
                "keychain_blob": "{\"claudeAiOauth\":{}}",
                "oauth_account": {"emailAddress": "a@x.io", "accountUuid": "u-1"},
                "user_id": "uid",
                "plan": "Max 20x",
                "profile_refresh_after": 5,
                "login_store": "store-1",
                "live_write_pending": "fp"
            }, {
                "email": "broken@x.io"
            }]
        });
        let got = adopt(&root).expect("adopted");
        assert_eq!(got.accounts.len(), 1);
        let a = &got.accounts[0];
        assert_eq!(a.key, "a@x.io");
        assert_eq!(a.expires_at, 1_900_000_000);
        assert_eq!(a.identity_uuid.as_deref(), Some("u-1"));
        assert_eq!(a.identity_native_blob["userID"], "uid");
        assert_eq!(a.identity_native_blob["oauthAccount"]["accountUuid"], "u-1");
        assert_eq!(a.plan.as_deref(), Some("Max 20x"));
        assert_eq!(a.identity_refresh_after, Some(5));
        assert_eq!(a.live_write_pending.as_deref(), Some("fp"));
        assert_eq!(got.active.as_deref(), Some("a@x.io"));
        assert_eq!(
            got.login_stores.get("a@x.io").map(String::as_str),
            Some("store-1")
        );
        assert_eq!(got.unparsed.len(), 1);
        assert_eq!(got.unparsed[0]["key"], "broken@x.io");
    }

    #[test]
    fn legacy_name_keyed_active_resolves_to_the_email() {
        let root = json!({
            "active": "work",
            "accounts": [{
                "name": "work",
                "oauth_account": {"emailAddress": "w@x.io"},
                "access_token": "a", "refresh_token": "r", "expires_at": 1
            }]
        });
        let got = adopt(&root).unwrap();
        assert_eq!(got.accounts[0].key, "w@x.io");
        assert_eq!(got.active.as_deref(), Some("w@x.io"));
    }

    #[test]
    fn duplicate_entries_keep_the_newer_grant() {
        let entry = |exp: i64, at: &str| json!({"email": "d@x.io", "access_token": at, "refresh_token": "r", "expires_at": exp});
        let root =
            json!({"accounts": [entry(1_000_000_000_000, "old"), entry(2_000_000_000_000, "new")]});
        let got = adopt(&root).unwrap();
        assert_eq!(got.accounts.len(), 1);
        assert_eq!(got.accounts[0].access_token, "new");
    }

    #[test]
    fn a_file_without_legacy_accounts_adopts_nothing() {
        assert!(adopt(&json!({"providers": {}})).is_none());
    }
}
