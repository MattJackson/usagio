//! Keeping stored identity metadata (plan, org, display name) current for
//! providers with an `IdentityRefresh`: the active account from what the
//! vendor CLI reports locally, every account from the provider on a slow
//! cadence. Never refreshes tokens or touches the vendor's active login.

use chrono::Utc;

use crate::logging;
use crate::poll::plan::notify_subscription_change;
use crate::providers::{self, IdentityUpdate, Provider};
use crate::state_ops::with_state_lock;
use crate::store::{ProviderAccount, State};

/// Accounts per provider per watch cycle whose identity is re-read from the
/// provider (each is one request).
pub(crate) const BATCH_SIZE: usize = 2;

/// Merge the identity the vendor CLI reports for its current login into
/// `slug`'s active account (a plan upgrade made in the vendor CLI shows at
/// once). Saves only when something changed.
pub(crate) fn sync_live_identity(provider: &dyn Provider) {
    let (Some(refresh), Some(slot)) = (provider.identity_refresh(), provider.active_slot()) else {
        return;
    };
    let slug = provider.provider_id();
    let Ok(Some(live)) = slot.read_active_identity() else {
        return;
    };
    let result = with_state_lock(|_| {
        let mut state = State::load()?;
        let Some(key) = state.active_key(slug).map(String::from) else {
            return Ok(());
        };
        let Some(acct) = state.find_provider_account_mut(slug, &key) else {
            return Ok(());
        };
        if let Some(update) = refresh.merge_live_identity(acct, &live) {
            acct.apply_identity_update(&update);
            state.save()?;
        }
        Ok(())
    });
    if let Err(e) = result {
        logging::log(&format!("identity sync ({slug}): {e:#}"));
    }
}

fn eligible(a: &ProviderAccount, now: i64, force: bool) -> bool {
    !a.needs_relogin
        // Lapsed accounts already use the subscription-recovery path.
        && !a.no_subscription
        && !a.access_token.is_empty()
        && a.expires_at > now + 15
        && (force || a.identity_refresh_after.is_none_or(|at| at <= now))
}

/// Re-read up to `limit` due accounts' identity per provider, oldest due first.
pub(crate) fn refresh_identities(limit: usize, force: bool) {
    for provider in providers::all() {
        if let Some(refresh) = provider.identity_refresh() {
            refresh_provider(&**provider, limit, force, |token, acct| {
                refresh.fetch_identity(token, acct)
            });
        }
    }
}

pub(crate) fn refresh_provider(
    provider: &dyn Provider,
    limit: usize,
    force: bool,
    mut fetch: impl FnMut(&str, &ProviderAccount) -> Option<IdentityUpdate>,
) {
    let Some(refresh) = provider.identity_refresh() else {
        return;
    };
    let slug = provider.provider_id();
    let Ok(state) = State::load() else { return };
    let now = Utc::now().timestamp();
    let mut candidates: Vec<ProviderAccount> = state
        .provider_accounts(slug)
        .map(|pa| {
            pa.accounts
                .iter()
                .filter(|a| eligible(a, now, force))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    // Oldest due account first; a failed request cannot starve later accounts.
    candidates.sort_by_key(|a| a.identity_refresh_after.unwrap_or(0));
    for candidate in candidates.into_iter().take(limit) {
        let claimed = with_state_lock(|_| {
            let mut state = State::load()?;
            let Some(account) = state.find_provider_account_mut(slug, &candidate.key) else {
                return Ok(None);
            };
            if !eligible(account, Utc::now().timestamp(), force)
                || account.identity_refresh_after != candidate.identity_refresh_after
            {
                return Ok(None);
            }
            // Persist before network I/O: restarts and concurrent pollers also
            // respect the retry window, even when the request fails.
            account.identity_refresh_after =
                Some(Utc::now().timestamp() + refresh.retry_interval_secs());
            let snapshot = account.clone();
            state.save()?;
            Ok(Some(snapshot))
        });
        let snapshot = match claimed {
            Ok(Some(s)) => s,
            Ok(None) => continue,
            Err(e) => {
                logging::log(&format!("identity refresh ({slug}): claim failed: {e:#}"));
                continue;
            }
        };
        let Some(update) = fetch(&snapshot.access_token, &snapshot) else {
            continue;
        };
        match commit(slug, &snapshot, &update, refresh.refresh_interval_secs()) {
            Ok(Some(true)) => notify_subscription_change(
                slug,
                &snapshot.key,
                update.subscription_active == Some(false),
            ),
            Ok(_) => {}
            Err(e) => logging::log(&format!("identity refresh ({slug}): save failed: {e:#}")),
        }
    }
}

/// Save `update` if the account is still the exact credential/identity
/// generation that was queried. `Some(flipped)` when saved.
fn commit(
    slug: &str,
    snapshot: &ProviderAccount,
    update: &IdentityUpdate,
    interval: i64,
) -> anyhow::Result<Option<bool>> {
    with_state_lock(|_| {
        let mut state = State::load()?;
        let Some(account) = state.find_provider_account_mut(slug, &snapshot.key) else {
            return Ok(None);
        };
        // Usage may advance while the request is in flight; credentials and
        // identity must not have.
        if account.access_token != snapshot.access_token
            || account.refresh_token != snapshot.refresh_token
            || account.secret_blob != snapshot.secret_blob
            || account.identity_native_blob != snapshot.identity_native_blob
            || account.plan != snapshot.plan
            || account.no_subscription != snapshot.no_subscription
            || account.needs_relogin != snapshot.needs_relogin
            || account.identity_refresh_after != snapshot.identity_refresh_after
        {
            return Ok(None);
        }
        let flipped = account.apply_identity_update(update);
        account.identity_refresh_after = Some(Utc::now().timestamp() + interval);
        state.save()?;
        Ok(Some(flipped))
    })
}

#[cfg(test)]
#[path = "identity_tests.rs"]
mod tests;
