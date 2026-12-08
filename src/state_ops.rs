//! State-file helpers: the cross-process lock and account removal.

use anyhow::{bail, Result};

use crate::credentials::{self, StateGuard};
use crate::store::State;

/// Remove a captured account from `slug` (CLI `rm` and the menu bar). Clears
/// the provider's active selection when it pointed at the account.
pub(crate) fn remove_provider_account_generic(slug: &str, key: &str) -> Result<()> {
    with_state_lock(|_| {
        let mut state = State::load()?;
        if !state.remove_provider_account(slug, key) {
            bail!("no {slug} account matches '{key}'");
        }
        state.save()
    })
}

/// The key of `slug`'s active account, if any.
pub(crate) fn provider_active(state: &State, slug: &str) -> Option<String> {
    state.active_key(slug).map(String::from)
}

// ---------------------------------------------------------------------------
// Cross-process state lock
// ---------------------------------------------------------------------------

/// Run `f` holding an exclusive advisory lock on ~/.config/usagio/lock,
/// serializing state read-modify-write across processes (the daemon poll and
/// concurrent CLI/menu commands). The lock is fd-scoped, so the kernel releases
/// it if the holder dies. Reentrant on the current thread, so provider-
/// implemented callbacks (e.g. `absorb_credential`) can safely take the lock
/// again from inside another `with_state_lock` frame without self-deadlocking
/// (see credentials::with_state_lock for the depth-tracking rationale). Do NOT
/// do network I/O inside `f`. `f` receives the [`StateGuard`] that functions
/// requiring the lock take as proof.
pub(crate) fn with_state_lock<T>(f: impl FnOnce(&StateGuard) -> Result<T>) -> Result<T> {
    credentials::with_state_lock(f)
}

#[cfg(test)]
#[path = "state_ops_tests.rs"]
mod tests;
