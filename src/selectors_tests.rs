use super::*;
use crate::providers::CLAUDE_SLUG;
use crate::store::State;
use crate::test_support::{claude_account, codex_account, usage_at};

#[test]
fn resolve_provider_selector_matches_exact_and_unique_prefix() {
    let mut state = State::default();
    state.upsert_provider_account(
        "codex",
        crate::store::ProviderAccount {
            key: "dev@example.com".into(),
            secret_blob: "{}".into(),
            access_token: "at".into(),
            refresh_token: "rt".into(),
            expires_at: 0,
            identity_email: Some("dev@example.com".into()),
            ..Default::default()
        },
    );

    assert_eq!(
        resolve_provider_selector(&state, "dev@example.com"),
        Some(("codex".to_string(), "dev@example.com".to_string()))
    );
    assert_eq!(
        resolve_provider_selector(&state, "dev"),
        Some(("codex".to_string(), "dev@example.com".to_string()))
    );
    assert_eq!(resolve_provider_selector(&state, "nobody"), None);
}

#[test]
fn select_account_resolves_a_selector_or_auto_picks_without_one() {
    let mut st = State::default();
    let mut busy = claude_account("busy@e.com", 3_600_000);
    busy.cached_usage = Some(usage_at(80.0));
    let mut calm = claude_account("calm@e.com", 3_600_000);
    calm.cached_usage = Some(usage_at(10.0));
    st.upsert_provider_account(CLAUDE_SLUG, busy);
    st.upsert_provider_account(CLAUDE_SLUG, calm);
    assert_eq!(
        select_account(&st, CLAUDE_SLUG, None).unwrap(),
        "calm@e.com"
    );
    assert_eq!(
        select_account(&st, CLAUDE_SLUG, Some("busy")).unwrap(),
        "busy@e.com"
    );
    assert!(select_account(&st, CLAUDE_SLUG, Some("nobody")).is_err());
}

#[test]
fn unqualified_selector_matching_several_providers_must_be_qualified() {
    let mut state = State::default();
    state.upsert_provider_account(CLAUDE_SLUG, claude_account("dev@a.com", 3_600_000));
    state.upsert_provider_account("codex", codex_account("dev@b.com", None));
    state.upsert_provider_account("codex", codex_account("dev@c.com", None));
    // `rm dev` matched three accounts in two providers: every match is
    // named, qualified with its provider.
    let err = resolve_account_selector(&state, "dev")
        .unwrap_err()
        .to_string();
    assert!(err.contains("more than one"), "{err}");
    assert!(
        err.contains("claude:dev@a.com") && err.contains("codex:dev@b.com"),
        "{err}"
    );
    // A provider prefix disambiguates.
    assert_eq!(
        resolve_account_selector(&state, "claude:dev").unwrap(),
        ("claude".to_string(), "dev@a.com".to_string())
    );
    // No Claude match, two Codex matches: ambiguous, not "no account".
    let mut codex_only = State::default();
    codex_only.upsert_provider_account("codex", codex_account("dev@b.com", None));
    codex_only.upsert_provider_account("codex", codex_account("dev@c.com", None));
    let err = resolve_account_selector(&codex_only, "dev").unwrap_err();
    assert!(err.to_string().contains("more than one"), "{err}");
}

#[test]
fn provider_selector_refuses_a_shared_prefix_and_a_key_in_two_providers() {
    // Two Codex accounts share the prefix "dev": a bare "dev" is ambiguous and
    // must not resolve to whichever comes first. The exact key still wins.
    let mut state = State::default();
    let codex = state.provider_accounts_mut("codex");
    codex.accounts.push(codex_account("dev@example.com", None));
    codex.accounts.push(codex_account("dev2@example.com", None));
    assert_eq!(resolve_provider_selector(&state, "dev"), None);
    assert_eq!(
        resolve_provider_selector(&state, "dev@example.com"),
        Some(("codex".to_string(), "dev@example.com".to_string()))
    );
    assert_eq!(
        resolve_provider_selector(&state, "dev2"),
        Some(("codex".to_string(), "dev2@example.com".to_string()))
    );

    // The same key under two providers is ambiguous too.
    let mut two = State::default();
    two.provider_accounts_mut("codex")
        .accounts
        .push(codex_account("same@example.com", None));
    two.provider_accounts_mut("opencode")
        .accounts
        .push(codex_account("same@example.com", None));
    assert_eq!(resolve_provider_selector(&two, "same@example.com"), None);
    assert_eq!(resolve_provider_selector(&two, "same"), None);
}
