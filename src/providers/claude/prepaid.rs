//! The real prepaid wallet balance for a Claude account with credits on.
//! `/usage` reports `spend.balance: null` even when the wallet holds money, so
//! the balance comes from the org's `prepaid/credits` endpoint, at most once
//! per [`PREPAID_REFRESH_SECS`] per account. Best-effort: on a failed fetch
//! the balance from the previous snapshot is kept rather than blanked.

use crate::providers::trait_def::{Money, ReportedUsage};
use crate::store::ProviderAccount;

/// How long a prepaid wallet reading is reused before `prepaid/credits` is
/// asked again. The balance only moves on top-ups and credit spend, so one
/// request per account every few minutes is plenty.
pub(super) const PREPAID_REFRESH_SECS: i64 = 10 * 60;

/// Per-account `(attempted_at, fetched balance)` of the last `prepaid/credits`
/// request. A failed attempt is recorded too (as `None`), so an erroring
/// endpoint is not retried every poll.
type PrepaidCache = std::collections::HashMap<String, (i64, Option<Money>)>;
static PREPAID_CACHE: std::sync::Mutex<Option<PrepaidCache>> = std::sync::Mutex::new(None);

pub(super) fn attach(reported: &mut ReportedUsage, acct: &ProviderAccount) {
    attach_with(
        reported,
        acct,
        chrono::Utc::now().timestamp(),
        super::usage::fetch_prepaid_balance,
    );
}

pub(super) fn attach_with(
    reported: &mut ReportedUsage,
    acct: &ProviderAccount,
    now: i64,
    fetch: impl FnOnce(&str, &str) -> Option<Money>,
) {
    let Some(credits) = reported.credits.as_mut() else {
        return;
    };
    // Credits off: no wallet to show. A balance `/usage` reported itself
    // needs no second request.
    if !credits.enabled || credits.balance.is_some() {
        return;
    }
    let key = acct.key.to_ascii_lowercase();
    let previous = || {
        acct.cached_usage
            .as_ref()?
            .reported
            .credits
            .as_ref()?
            .balance
            .clone()
    };
    let recent = {
        let guard = PREPAID_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .as_ref()
            .and_then(|m| m.get(&key))
            .filter(|(at, _)| (0..PREPAID_REFRESH_SECS).contains(&(now - at)))
            .map(|(_, m)| m.clone())
    };
    if let Some(cached) = recent {
        credits.balance = cached.or_else(previous);
        return;
    }
    let org = super::identity::oauth_account(acct)
        .and_then(|o| o.get("organizationUuid"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let Some(org) = org else {
        credits.balance = previous();
        return;
    };
    let fetched = fetch(&acct.access_token, org);
    PREPAID_CACHE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get_or_insert_with(Default::default)
        .insert(key, (now, fetched.clone()));
    credits.balance = fetched.or_else(previous);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::trait_def::Credits;
    use crate::store::CachedUsage;

    fn account(key: &str, org: &str) -> ProviderAccount {
        let mut a: ProviderAccount = serde_json::from_value(serde_json::json!({
            "key": key, "secret_blob": "", "access_token": "at"
        }))
        .unwrap();
        a.identity_native_blob = serde_json::json!({"oauthAccount": {"organizationUuid": org}});
        a
    }

    fn credits_on() -> ReportedUsage {
        ReportedUsage {
            credits: Some(Credits {
                enabled: true,
                ..Credits::default()
            }),
            ..ReportedUsage::default()
        }
    }

    #[test]
    fn prepaid_balance_is_fetched_at_most_once_per_refresh_window() {
        let acct = account("prepaid-throttle@e.com", "org-1");
        let fetches = std::cell::Cell::new(0);
        let fetch = |_: &str, _: &str| {
            fetches.set(fetches.get() + 1);
            Money::new(1250, 2, "USD")
        };
        let t0 = 1_000_000;
        let mut r = credits_on();
        attach_with(&mut r, &acct, t0, fetch);
        assert_eq!(r.credits.unwrap().balance, Money::new(1250, 2, "USD"));
        for dt in [30, 60, PREPAID_REFRESH_SECS - 1] {
            let mut r = credits_on();
            attach_with(&mut r, &acct, t0 + dt, fetch);
            assert_eq!(r.credits.unwrap().balance, Money::new(1250, 2, "USD"));
        }
        assert_eq!(fetches.get(), 1);
        let mut r = credits_on();
        attach_with(&mut r, &acct, t0 + PREPAID_REFRESH_SECS, fetch);
        assert_eq!(fetches.get(), 2);
        // Credits off: never fetched.
        let mut off = ReportedUsage {
            credits: Some(Credits::default()),
            ..ReportedUsage::default()
        };
        attach_with(&mut off, &acct, t0 + 10 * PREPAID_REFRESH_SECS, fetch);
        assert_eq!(fetches.get(), 2);
    }

    #[test]
    fn a_failed_prepaid_fetch_keeps_the_previous_balance_and_is_not_retried_every_poll() {
        let mut acct = account("prepaid-fail@e.com", "org-2");
        let mut prev = CachedUsage::default();
        prev.reported.credits = Some(Credits {
            enabled: true,
            balance: Money::new(500, 2, "USD"),
            ..Credits::default()
        });
        acct.cached_usage = Some(prev);
        let fetches = std::cell::Cell::new(0);
        let fetch = |_: &str, _: &str| {
            fetches.set(fetches.get() + 1);
            None
        };
        for dt in [0, 30] {
            let mut r = credits_on();
            attach_with(&mut r, &acct, 2_000_000 + dt, fetch);
            assert_eq!(r.credits.unwrap().balance, Money::new(500, 2, "USD"));
        }
        assert_eq!(fetches.get(), 1);
    }
}
