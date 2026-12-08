//! Spending a banked usage-limit reset (`ResetClaim`).

use crate::providers::{self, ClaimOutcome};
use crate::store::State;
use crate::{lifecycle, logging};

/// Claim a banked usage-limit reset for `slug`'s account `key`. Makes the
/// token usable (adopting the vendor slot for the active account, never
/// POSTing for it), checks the grant against the cache the menu row was built
/// from, then asks the provider to spend it. SPENDS a one-shot reset — only
/// ever called from an explicit "Use … reset" action. `grant_id` is the grant
/// that row named; `None` takes the first ready grant.
pub(crate) fn claim_reset(
    slug: &str,
    key: &str,
    grant_id: Option<&str>,
) -> Result<ClaimOutcome, String> {
    let provider = providers::get(slug).ok_or_else(|| format!("{slug} is not available"))?;
    let claim = provider
        .reset_claim()
        .ok_or_else(|| format!("{} has no claimable resets", provider.display_name()))?;
    let acct = State::load()
        .map_err(|e| format!("loading state: {e:#}"))?
        .find_provider_account(slug, key)
        .cloned()
        .ok_or_else(|| format!("account {key} not found"))?;
    // It must still be ready (see `ResetGrant::is_ready`) so a click never
    // spends a reset that would clear nothing.
    let grant_id = acct
        .cached_usage
        .as_ref()
        .map(|c| &c.reported.reset_grants)
        .into_iter()
        .flatten()
        .filter(|g| g.is_ready())
        .find(|g| grant_id.is_none_or(|id| g.id == id))
        .map(|g| g.id.clone())
        .ok_or("that reset is no longer claimable on this account")?;
    let fresh = match lifecycle::ensure_fresh_with_fallback(provider, key) {
        Ok(a) => a,
        Err(e) if lifecycle::is_auth_error(&e) => {
            return Err(format!(
                "{key} needs re-login before a reset can be claimed"
            ));
        }
        Err(e) => {
            // Degrade, don't fail: the stored token may still be good.
            logging::log(&format!(
                "claim: refreshing {slug}:{key} failed ({e:#}); using stored token"
            ));
            acct
        }
    };
    claim.claim_reset(&fresh.access_token, &fresh, &grant_id)
}
