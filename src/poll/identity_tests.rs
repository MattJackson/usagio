use super::*;
use crate::providers::trait_def::IdentitySnapshot;
use crate::providers::CLAUDE_SLUG;
use crate::store::ScopedConfigDir;

fn seed(key: &str, refresh_after: Option<i64>) {
    let now = Utc::now().timestamp();
    with_state_lock(|_| {
        let mut st = State::load()?;
        st.upsert_provider_account(
            CLAUDE_SLUG,
            ProviderAccount {
                key: key.into(),
                access_token: format!("at-{key}"),
                refresh_token: "rt".into(),
                expires_at: now + 3600,
                identity_refresh_after: refresh_after,
                ..Default::default()
            },
        );
        st.save()
    })
    .unwrap();
}

fn update(plan: &str) -> IdentityUpdate {
    IdentityUpdate {
        identity: IdentitySnapshot {
            email: None,
            uuid: None,
            display_name: Some("Ada".into()),
            native_blob: serde_json::Value::Null,
        },
        plan: Some(plan.into()),
        subscription_active: Some(true),
    }
}

fn account(key: &str) -> ProviderAccount {
    State::load()
        .unwrap()
        .find_provider_account(CLAUDE_SLUG, key)
        .cloned()
        .unwrap()
}

#[test]
fn refreshes_only_due_accounts_oldest_first_up_to_the_limit() {
    let _cfg = ScopedConfigDir::new();
    let now = Utc::now().timestamp();
    seed("a@x.io", Some(now - 10));
    seed("b@x.io", Some(now - 100));
    seed("c@x.io", Some(now + 3600)); // not due
    let provider = providers::get(CLAUDE_SLUG).unwrap();
    let mut asked = Vec::new();
    refresh_provider(&*provider, 1, false, |token, _| {
        asked.push(token.to_string());
        Some(update("Max"))
    });
    assert_eq!(asked, vec!["at-b@x.io".to_string()]);
    let b = account("b@x.io");
    assert_eq!(b.plan.as_deref(), Some("Max"));
    assert_eq!(b.identity_display_name.as_deref(), Some("Ada"));
    assert!(b.identity_refresh_after.unwrap() > now);
    assert_eq!(account("a@x.io").plan, None);
}

#[test]
fn force_ignores_the_schedule_and_a_failed_fetch_still_backs_off() {
    let _cfg = ScopedConfigDir::new();
    let now = Utc::now().timestamp();
    seed("a@x.io", Some(now + 3600));
    let provider = providers::get(CLAUDE_SLUG).unwrap();
    let mut calls = 0;
    refresh_provider(&*provider, 5, true, |_, _| {
        calls += 1;
        None
    });
    assert_eq!(calls, 1);
    // The claim persisted a retry time even though the fetch failed.
    assert!(account("a@x.io").identity_refresh_after.unwrap() > now);
    assert_eq!(account("a@x.io").plan, None);
}

#[test]
fn relogin_and_expired_accounts_are_skipped() {
    let _cfg = ScopedConfigDir::new();
    seed("a@x.io", None);
    with_state_lock(|_| {
        let mut st = State::load()?;
        st.find_provider_account_mut(CLAUDE_SLUG, "a@x.io")
            .unwrap()
            .needs_relogin = true;
        st.save()
    })
    .unwrap();
    let provider = providers::get(CLAUDE_SLUG).unwrap();
    refresh_provider(&*provider, 5, true, |_, _| panic!("must not fetch"));
}
