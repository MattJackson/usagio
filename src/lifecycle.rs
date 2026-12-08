//! Shared account identity and credential persistence rules.
use crate::credentials::{with_state_lock, StateGuard};
use crate::providers::{require, IdentitySnapshot, Provider, TokenGrant};
use crate::store::{ProviderAccount, State};
use crate::{logging, providers};
use anyhow::{bail, Result};
use chrono::Utc;

/// Proof that this process holds the refresh lock (see [`refresh_lock`]);
/// released when dropped. Functions that must run under it take
/// `&RefreshGuard`.
pub(crate) struct RefreshGuard {
    _file: std::fs::File,
}

/// Serialize refresh and switch preparation across usagio processes. Always
/// acquire this before the state lock, including on the legacy Claude path.
pub(crate) fn refresh_lock() -> Result<RefreshGuard> {
    use fs2::FileExt;
    let dir = crate::store::config_dir()?;
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("refresh.lock"))?;
    file.lock_exclusive()?;
    Ok(RefreshGuard { _file: file })
}

/// One transaction policy for both account stores: serialize, reload ownership,
/// decide freshness, perform vendor IO outside the state lock, then commit the
/// whole credential before releasing refresh ownership.
struct PreparedRefresh<T> {
    value: T,
    owned: bool,
    expires_at_ms: i64,
}

fn refresh_transaction<T, E: From<anyhow::Error>>(
    skew_secs: i64,
    prepare: impl FnOnce() -> std::result::Result<PreparedRefresh<T>, E>,
    request: impl FnOnce(&T) -> std::result::Result<T, E>,
    commit: impl FnOnce(&T, std::result::Result<T, E>) -> std::result::Result<T, E>,
) -> std::result::Result<T, E> {
    let _ownership = refresh_lock().map_err(E::from)?;
    let prepared = prepare()?;
    if prepared.owned
        || !needs_refresh(
            prepared.expires_at_ms,
            Utc::now().timestamp_millis(),
            skew_secs,
        )
    {
        return Ok(prepared.value);
    }
    let result = request(&prepared.value);
    commit(&prepared.value, result)
}

pub(crate) fn needs_refresh(expires_at_ms: i64, now_ms: i64, skew_secs: i64) -> bool {
    expires_at_ms.saturating_sub(now_ms) <= skew_secs.saturating_mul(1000)
}

pub(crate) fn ensure_provider_fresh(provider: &dyn Provider, key: &str) -> Result<ProviderAccount> {
    let slug = provider.provider_id();
    refresh_transaction(
        crate::credentials::REFRESH_SKEW_SECS,
        || prepare_provider_refresh(provider, key),
        |snapshot| {
            if snapshot.needs_relogin {
                bail!("renew login for {key}");
            }
            if snapshot.refresh_token.is_empty() {
                return Err(crate::providers::ProviderError::Auth.into());
            }
            let (grant, blob) = require(provider.token_lifecycle())?
                .refresh_credential(&snapshot.secret_blob, &snapshot.refresh_token)?;
            let mut candidate = snapshot.clone();
            candidate.secret_blob = blob;
            candidate.access_token = grant.access;
            candidate.refresh_token = grant
                .refresh
                .unwrap_or_else(|| snapshot.refresh_token.clone());
            candidate.expires_at = Utc::now().timestamp().saturating_add(grant.expires_in_secs);
            candidate.needs_relogin = false;
            validate_stored_identity(provider, &candidate)?;
            Ok(candidate)
        },
        |snapshot, refreshed| commit_provider_refresh(provider, slug, key, snapshot, refreshed),
    )
}

/// [`ensure_provider_fresh`] with a disk-fallback safety net for the reactive
/// paths (switch, `usagio token`, reset claims): on a rejected grant the stored
/// refresh token may just be behind a rotation the vendor CLI (or another
/// usagio process) already wrote to disk, or fsnotify missed the event. Rescan
/// every credential path (`credentials::last_chance_fallback`); if a usable
/// blob for this account is there, adopt it and retry once.
pub(crate) fn ensure_fresh_with_fallback(
    provider: &dyn Provider,
    key: &str,
) -> Result<ProviderAccount> {
    match ensure_provider_fresh(provider, key) {
        Err(e) if is_auth_error(&e) => {
            let target = providers::AccountKey::new(provider.provider_id(), key);
            if crate::credentials::last_chance_fallback(provider, &target) {
                return ensure_provider_fresh(provider, key);
            }
            Err(e)
        }
        other => other,
    }
}

/// Whether `e` is the provider rejecting the grant (re-login needed).
pub(crate) fn is_auth_error(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<providers::ProviderError>(),
        Some(providers::ProviderError::Auth)
    ) || format!("{e}").starts_with("renew login for ")
}

/// Fill in identity metadata an account was captured without (one network
/// request), when the provider needs it to write the account into its active
/// slot. Errors when it still can't be resolved, so a switch never
/// half-applies a login.
pub(crate) fn backfill_identity(provider: &dyn Provider, key: &str) -> Result<()> {
    let Some(refresh) = provider.identity_refresh() else {
        return Ok(());
    };
    let slug = provider.provider_id();
    let acct = State::load()?
        .find_provider_account(slug, key)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no {slug} account matches '{key}'"))?;
    if !refresh.needs_backfill(&acct) {
        return Ok(());
    }
    let update = refresh
        .fetch_identity(&acct.access_token, &acct)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "could not resolve this account's identity (offline?) — \
             run `usagio capture {slug}` for it while logged in"
            )
        })?;
    with_state_lock(|_| {
        let mut state = State::load()?;
        if let Some(a) = state.find_provider_account_mut(slug, key) {
            a.apply_identity_update(&update);
            state.save()?;
        }
        Ok(())
    })
}

fn prepare_provider_refresh(
    provider: &dyn Provider,
    key: &str,
) -> Result<PreparedRefresh<ProviderAccount>> {
    let slug = provider.provider_id();
    let (snapshot, active) = crate::credentials::with_state_lock(|_| {
        let state = crate::store::State::load()?;
        let active = state
            .provider_accounts(slug)
            .and_then(|p| p.active.as_deref())
            .is_some_and(|a| a.eq_ignore_ascii_case(key));
        let account = state
            .find_provider_account(slug, key)
            .ok_or_else(|| anyhow::anyhow!("no {slug} account matches '{key}'"))?;
        validate_stored_identity(provider, account)?;
        Ok((account.clone(), active))
    })?;
    // Saved selection can lag a vendor login. A credential currently owned by
    // the client must never be refreshed by us, even if state calls it inactive.
    // A read error fails closed for the REFRESH decision only: we cannot prove
    // the client does not own it, so skip our own refresh request and hand back
    // the saved credential so switches and polls keep working. An API-key-only
    // vendor blob proves the vendor holds no OAuth login, i.e. no match.
    let matched = match matching_active_blob(provider, &snapshot.identity_snapshot()) {
        Ok(m) => m,
        Err(e) if format!("{e:#}").contains(crate::providers::trait_def::API_KEY_ONLY_MARK) => None,
        Err(e) => {
            logging::log(&format!(
                "event=refresh_skipped provider={slug} account={key} reason=vendor_slot_unreadable:{e:#}"
            ));
            return Ok(PreparedRefresh {
                expires_at_ms: snapshot.expires_at.saturating_mul(1000),
                owned: true,
                value: snapshot,
            });
        }
    };
    if let Some(blob) = matched {
        let grant = require(provider.token_lifecycle())?.parse_stored_blob(&blob)?;
        let adopted = crate::credentials::with_state_lock(|_| {
            let mut state = crate::store::State::load()?;
            let account = state
                .find_provider_account_mut(slug, key)
                .ok_or_else(|| anyhow::anyhow!("no {slug} account matches '{key}'"))?;
            if account.secret_blob == snapshot.secret_blob {
                account.secret_blob = blob;
                account.access_token = grant.access;
                if let Some(refresh) = grant.refresh {
                    account.refresh_token = refresh;
                }
                account.expires_at = chrono::Utc::now()
                    .timestamp()
                    .saturating_add(grant.expires_in_secs);
                account.needs_relogin = false;
                let result = account.clone();
                state.save()?;
                return Ok(result);
            }
            Ok(account.clone())
        })?;
        return Ok(PreparedRefresh {
            expires_at_ms: adopted.expires_at.saturating_mul(1000),
            owned: true,
            value: adopted,
        });
    }
    Ok(PreparedRefresh {
        expires_at_ms: snapshot.expires_at.saturating_mul(1000),
        owned: active,
        value: snapshot,
    })
}

fn commit_provider_refresh(
    provider: &dyn Provider,
    slug: &str,
    key: &str,
    snapshot: &ProviderAccount,
    refreshed: Result<ProviderAccount>,
) -> Result<ProviderAccount> {
    crate::credentials::with_state_lock(|_| {
        let mut state = crate::store::State::load()?;
        let account = state
            .find_provider_account_mut(slug, key)
            .ok_or_else(|| anyhow::anyhow!("no {slug} account matches '{key}'"))?;
        // Capture/adoption may have installed a newer generation during the request.
        if account.secret_blob != snapshot.secret_blob
            || account.refresh_token != snapshot.refresh_token
        {
            validate_stored_identity(provider, account)?;
            return Ok(account.clone());
        }
        let candidate = match refreshed {
            Ok(value) => value,
            Err(error) => {
                if matches!(
                    error.downcast_ref::<crate::providers::ProviderError>(),
                    Some(crate::providers::ProviderError::Auth)
                ) {
                    account.needs_relogin = true;
                    state.save()?;
                }
                return Err(error);
            }
        };
        *account = candidate.clone();
        state.save()?;
        Ok(candidate)
    })
}

pub(crate) fn identity_fields_match(
    expected_uuid: Option<&str>,
    expected_email: Option<&str>,
    actual_uuid: Option<&str>,
    actual_email: Option<&str>,
) -> bool {
    match (expected_uuid, actual_uuid) {
        (Some(a), Some(b)) => a == b,
        _ => match (expected_email, actual_email) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            // No expected email: only an expected record with no uuid either
            // has nothing to contradict; a uuid-only record needs a uuid match.
            (None, _) => expected_uuid.is_none(),
            _ => false,
        },
    }
}

pub(crate) fn identity_matches(expected: &IdentitySnapshot, actual: &IdentitySnapshot) -> bool {
    // Adoption requires evidence of identity, even for legacy incomplete records.
    (expected.uuid.is_some() || expected.email.is_some())
        && identity_fields_match(
            expected.uuid.as_deref(),
            expected.email.as_deref(),
            actual.uuid.as_deref(),
            actual.email.as_deref(),
        )
}

pub(crate) fn validate_stored_identity(
    provider: &dyn Provider,
    account: &ProviderAccount,
) -> Result<()> {
    if let Some(key) = provider
        .credential_sync()
        .and_then(|sync| sync.identify_credential(&account.secret_blob))
    {
        if key.provider != provider.provider_id() || !key.key.eq_ignore_ascii_case(&account.key) {
            bail!(
                "stored credentials belong to another account; renew login for {}",
                account.key
            );
        }
    }
    Ok(())
}

pub(crate) fn set_provider_tokens(
    provider: &dyn Provider,
    account: &mut ProviderAccount,
    access: &str,
    refresh: &str,
    expires_at: i64,
) -> Result<()> {
    validate_stored_identity(provider, account)?;
    let grant = TokenGrant {
        access: access.to_owned(),
        refresh: Some(refresh.to_owned()),
        expires_in_secs: expires_at.saturating_sub(chrono::Utc::now().timestamp()),
    };
    let blob =
        require(provider.token_lifecycle())?.patch_stored_blob(&account.secret_blob, &grant)?;
    account.secret_blob = blob;
    account.access_token = grant.access;
    account.refresh_token = refresh.to_owned();
    account.expires_at = expires_at;
    account.needs_relogin = false;
    Ok(())
}

/// Read a vendor-owned credential only when its identity remains stable across
/// the read. Claude stores identity separately from its secret; Codex embeds it.
/// Neither path may adopt a different login into the selected saved account.
pub(crate) fn matching_active_blob(
    provider: &dyn Provider,
    expected: &IdentitySnapshot,
) -> Result<Option<String>> {
    let slot = require(provider.active_slot())?;
    let Some(before) = slot.read_active_identity()? else {
        return Ok(None);
    };
    if !identity_matches(expected, &before) {
        return Ok(None);
    }
    let blob = slot.read_active_slot()?;
    let Some(after) = slot.read_active_identity()? else {
        return Ok(None);
    };
    if !identity_matches(&before, &after) || !identity_matches(expected, &after) {
        return Ok(None);
    }
    Ok(blob)
}

/// Adopt the matching credential the vendor CLI holds into `slug`'s ACTIVE
/// account (the vendor rotates it; we never POST a refresh for it). Saves when
/// anything changed. A renewal whose live write failed left
/// `live_write_pending`; while that marker still names the stored refresh
/// token, the stored login is written back to the slot instead.
/// Refresh the ACTIVE account's expired login ourselves, for a provider whose
/// refresh tokens survive being spent (`TokenLifecycle::refresh_token_reusable`):
/// the vendor CLI isn't running to do it, and its copy stays valid. The new
/// credential goes to state and, if the vendor slot still holds this login,
/// back into the slot so the vendor CLI starts from it.
pub(crate) fn refresh_active_if_reusable(
    provider: &dyn Provider,
    key: &str,
) -> Result<ProviderAccount> {
    let slug = provider.provider_id();
    let _ownership = refresh_lock()?;
    let acct = State::load()?
        .find_provider_account(slug, key)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no {slug} account matches '{key}'"))?;
    if acct.refresh_token.is_empty()
        || !needs_refresh(
            acct.expires_at.saturating_mul(1000),
            Utc::now().timestamp_millis(),
            crate::credentials::REFRESH_SKEW_SECS,
        )
    {
        return Ok(acct);
    }
    let (grant, blob) = require(provider.token_lifecycle())?
        .refresh_credential(&acct.secret_blob, &acct.refresh_token)?;
    with_state_lock(|_| {
        let mut state = State::load()?;
        let Some(a) = state.find_provider_account_mut(slug, key) else {
            return Ok(acct.clone());
        };
        // A capture or adoption installed a newer credential meanwhile.
        if a.secret_blob != acct.secret_blob {
            return Ok(a.clone());
        }
        a.secret_blob = blob;
        a.access_token = grant.access.clone();
        if let Some(r) = grant.refresh.clone() {
            a.refresh_token = r;
        }
        a.expires_at = Utc::now().timestamp().saturating_add(grant.expires_in_secs);
        a.needs_relogin = false;
        let updated = a.clone();
        state.save()?;
        if matches!(
            matching_active_blob(provider, &updated.identity_snapshot()),
            Ok(Some(_))
        ) {
            if let Err(e) =
                write_active_slot(provider, &updated.secret_blob, &updated.identity_snapshot())
            {
                logging::log(&format!(
                    "event=active_refresh_slot_write_failed provider={slug} account={key}: {e}"
                ));
            }
        }
        logging::log(&format!(
            "event=active_refreshed provider={slug} account={key}"
        ));
        Ok(updated)
    })
}

/// Write `blob` into `provider`'s active slot, feeding the watchdog's
/// secret-write health signal (a run of failures is the fd-exhaustion
/// fingerprint; see `watchdog`).
pub(crate) fn write_active_slot(
    provider: &dyn Provider,
    blob: &str,
    identity: &IdentitySnapshot,
) -> crate::providers::PResult<()> {
    let result =
        require(provider.active_slot()).and_then(|slot| slot.write_active_account(blob, identity));
    crate::watchdog::record_keychain_result(result.is_ok());
    result
}

pub(crate) fn refresh_provider_active_account(slug: &str) {
    let Some(provider) = providers::get(slug) else {
        return;
    };
    if !provider
        .token_lifecycle()
        .is_some_and(|t| t.supports_active_refresh())
    {
        return;
    }
    let result = with_state_lock(|_| {
        let mut state = State::load()?;
        let Some(active_key) = state.active_key(slug).map(String::from) else {
            return Ok(()); // nothing captured / nothing active for this provider yet
        };
        let Some(acct) = state.find_provider_account(slug, &active_key).cloned() else {
            return Ok(()); // active key points at an account that's since been removed
        };
        let outcome = provider_active_refresh(provider, &acct);
        let Some(a) = state.find_provider_account_mut(slug, &active_key) else {
            return Ok(());
        };
        let changed = match outcome {
            ProviderRefreshOutcome::InSync => a.live_write_pending.take().is_some(),
            ProviderRefreshOutcome::Refreshed(new_blob, grant) => {
                a.secret_blob = new_blob;
                a.access_token = grant.access.clone();
                if let Some(r) = grant.refresh.clone() {
                    a.refresh_token = r;
                }
                a.expires_at = Utc::now().timestamp().saturating_add(grant.expires_in_secs);
                a.needs_relogin = false;
                a.live_write_pending = None;
                logging::log(&format!(
                    "event=active_refresh_adopted provider={slug} account={active_key}"
                ));
                true
            }
            ProviderRefreshOutcome::SlotRewritten => {
                a.live_write_pending = None;
                logging::log(&format!(
                    "event=active_refresh_rewrote_slot provider={slug} account={active_key} \
                     reason=pending_live_write"
                ));
                true
            }
            ProviderRefreshOutcome::Failed => false,
        };
        if changed {
            state.save()?;
        }
        Ok(())
    });
    if let Err(e) = result {
        logging::log(&format!(
            "poll: {slug} active-refresh CAS state operation failed: {e:#}"
        ));
    }
}

/// Outcome of one active-account adoption pass.
enum ProviderRefreshOutcome {
    /// The slot already holds the stored credential (or another login).
    InSync,
    /// New blob + token grant to persist against the active account.
    Refreshed(String, TokenGrant),
    /// The stored login was written back to the slot (pending live write).
    SlotRewritten,
    /// Anything else (unreadable slot, parse error, …) — already logged.
    /// Leave state alone, retry next cycle.
    Failed,
}

/// Read and decode the matching vendor credential; all adoption policy is shared.
fn provider_active_refresh(
    provider: &dyn Provider,
    acct: &ProviderAccount,
) -> ProviderRefreshOutcome {
    let slug = provider.provider_id();
    let lifecycle = match require(provider.token_lifecycle()) {
        Ok(t) => t,
        Err(_) => return ProviderRefreshOutcome::InSync,
    };
    match matching_active_blob(provider, &acct.identity_snapshot()) {
        Ok(Some(blob)) if blob != acct.secret_blob || acct.needs_relogin => {
            let grant = match lifecycle.parse_stored_blob(&blob) {
                Ok(g) => g,
                Err(e) => {
                    logging::log(&format!(
                        "event=active_adopt_failed provider={slug} reason=parse:{e:#}"
                    ));
                    return ProviderRefreshOutcome::Failed;
                }
            };
            // Expiry is never compared: clocks and server-chosen lifetimes are
            // not provenance. Only the marker decides who is newer.
            let pending = acct.live_write_pending.as_deref()
                == Some(logging::token_fingerprint(&acct.refresh_token).as_str());
            if pending && grant.refresh.as_deref() != Some(acct.refresh_token.as_str()) {
                return match write_active_slot(
                    provider,
                    &acct.secret_blob,
                    &acct.identity_snapshot(),
                ) {
                    Ok(()) => ProviderRefreshOutcome::SlotRewritten,
                    Err(e) => {
                        logging::log(&format!(
                            "event=active_adopt_failed provider={slug} reason=slot_rewrite:{e}"
                        ));
                        ProviderRefreshOutcome::Failed
                    }
                };
            }
            ProviderRefreshOutcome::Refreshed(blob, grant)
        }
        Ok(_) => ProviderRefreshOutcome::InSync,
        Err(e) => {
            logging::log(&format!(
                "event=active_adopt_failed provider={slug} reason={e:#}"
            ));
            ProviderRefreshOutcome::Failed
        }
    }
}

/// The running client's status; a stateless client (no handoff capability)
/// reports the default, not-running status.
pub(crate) fn client_status(
    provider: &dyn Provider,
) -> providers::PResult<providers::ClientStatus> {
    match provider.client_handoff() {
        Some(handoff) => handoff.client_status(),
        None => Ok(providers::ClientStatus::default()),
    }
}

/// Drain before changing credentials, under the state and refresh locks.
/// The durable receipt prevents retries from sending a second shutdown request,
/// which some vendors interpret as force termination.
pub(crate) fn prepare_handoff(
    _lock: &StateGuard,
    _refresh: &RefreshGuard,
    provider: &dyn Provider,
    status: &providers::ClientStatus,
    state: &mut State,
    key: &str,
    manual: bool,
) -> Result<bool> {
    let slug = provider.provider_id();
    // A stateless client (no handoff capability) needs no drain.
    let handoff = provider.client_handoff();
    let renewed_account = state
        .provider_accounts(slug)
        .and_then(|accounts| accounts.pending_switch.as_ref())
        .and_then(|pending| pending.renewed_account.clone());
    let was_renewal = state
        .provider_accounts(slug)
        .and_then(|accounts| accounts.pending_switch.as_ref())
        .is_some_and(|pending| pending.renewal && pending.key == key);
    if let Some(renewed) = &renewed_account {
        anyhow::ensure!(
            renewed.key == key,
            "a renewed login is still completing its handoff"
        );
    }
    if status.running
        && state
            .provider_accounts(slug)
            .is_none_or(|accounts| accounts.pending_switch.is_none())
    {
        if let Some(account) = state.find_provider_account(slug, key) {
            // The daemon reports the signed-in email; the workspace is
            // checked through `account_id` below.
            let email = account
                .identity_email
                .as_deref()
                .unwrap_or(crate::providers::trait_def::key_email(key));
            if status
                .account_key
                .as_deref()
                .is_some_and(|current| current.eq_ignore_ascii_case(email))
                && status.account_id == account.identity_uuid
                && matching_active_blob(provider, &account.identity_snapshot())?.is_some()
            {
                let accounts = state.provider_accounts_mut(slug);
                // Already live in both storage and the daemon: reconcile
                // selection without rewriting tokens or interrupting work.
                accounts.pending_switch = Some(crate::store::PendingSwitch {
                    key: key.to_owned(),
                    manual,
                    from: accounts.active.clone(),
                    drain_token: None,
                    credentials_written: true,
                    renewed_account: None,
                    renewal: false,
                    leave_latch: None,
                });
                state.save()?;
                return Ok(true);
            }
        }
    }
    if let Some(pending) = state
        .provider_accounts(slug)
        .and_then(|accounts| accounts.pending_switch.as_ref())
    {
        if pending.credentials_written && pending.key == key {
            if let Some(account) = state.find_provider_account(slug, key) {
                if matching_active_blob(provider, &account.identity_snapshot())?.is_some() {
                    // A replacement may already be running after a timeout or
                    // crash. Finish verification without draining it again.
                    return Ok(true);
                }
            }
        }
    }
    if !status.running {
        if let Some(token) = state
            .provider_accounts(provider.provider_id())
            .and_then(|accounts| accounts.pending_switch.as_ref())
            .and_then(|pending| pending.drain_token.as_deref())
        {
            if let Some(handoff) = handoff {
                handoff.verify_handoff_stopped(token)?;
            }
        }
        return Ok(true);
    }
    let token = status
        .handoff_token
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("client has no supported graceful handoff"))?;
    let accounts = state.provider_accounts_mut(slug);
    let already_requested = accounts
        .pending_switch
        .as_ref()
        .and_then(|pending| pending.drain_token.as_deref())
        == Some(token);
    let leave_latch = if manual {
        None
    } else {
        accounts
            .active
            .as_deref()
            .and_then(|from| crate::autoswap::shell::take_leave_latch(slug, from))
            .or_else(|| {
                accounts
                    .pending_switch
                    .as_ref()
                    .filter(|pending| !pending.manual && pending.from == accounts.active)
                    .and_then(|pending| pending.leave_latch.clone())
            })
    };
    let queued = crate::store::PendingSwitch {
        key: key.to_owned(),
        manual,
        from: accounts.active.clone(),
        drain_token: Some(token.to_owned()),
        credentials_written: false,
        leave_latch,
        renewed_account,
        // A renewal stays a renewal across drain retries, unless the user now
        // explicitly picks the account (manual).
        renewal: !manual && was_renewal,
    };
    // A retry that changes nothing must not rewrite state.json (each save
    // rotates a rolling backup).
    let changed = accounts.pending_switch.as_ref() != Some(&queued);
    accounts.pending_switch = Some(queued);
    if changed {
        state.save()?;
    }
    if !already_requested || handoff.is_some_and(|h| h.handoff_request_is_idempotent()) {
        if let Some(handoff) = handoff {
            handoff.begin_handoff(token)?;
        }
        logging::log(&format!(
            "event=client_drain_requested provider={slug} account={key}"
        ));
    }
    // A bounded provider stop can finish synchronously. Publish/restart in
    // this transaction instead of leaving clients disconnected until polling.
    if let Some(handoff) = handoff.filter(|h| h.handoff_stops_synchronously()) {
        if !handoff.client_status()?.running {
            handoff.verify_handoff_stopped(token)?;
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;
