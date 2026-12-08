use super::*;
use crate::providers::CLAUDE_SLUG;
use crate::store::State;
use crate::test_support::{
    claude_account_with_identity, claude_expired, hit_count, mock_claude_blob,
    prime_active_account, seed_claude_state, spawn_mock_token_server, with_claude_home,
    POLL_ACTIVE_LOCK,
};

fn access_token_of(email: &str) -> String {
    State::load()
        .unwrap()
        .find_provider_account(CLAUDE_SLUG, email)
        .unwrap()
        .access_token
        .clone()
}

#[test]
fn token_command_prints_a_refreshed_inactive_token_and_adopts_for_the_active_one() {
    let _poll = POLL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    with_claude_home("scratch-json@e.com", |_| {
        let (base_url, hits) = spawn_mock_token_server();
        crate::endpoints::set_test_override(
            crate::endpoints::Endpoint::ClaudeToken,
            Some(&format!("{base_url}/v1/oauth/token")),
        );
        // No accounts / several accounts without a selector are errors.
        assert!(format!("{}", cmd_token(None).unwrap_err()).contains("no accounts"));
        seed_claude_state(vec![claude_expired("solo@e.com")], None);
        // Exactly one account needs no selector, and being inactive and expired
        // it is refreshed and the rotation saved.
        cmd_token(None).unwrap();
        assert_eq!(hit_count(&hits), 1);
        assert_eq!(access_token_of("solo@e.com"), "mock-refreshed-access-token");
        let mut st = State::load().unwrap();
        st.upsert_provider_account(CLAUDE_SLUG, claude_expired("duo@e.com"));
        st.save().unwrap();
        assert!(format!("{}", cmd_token(None).unwrap_err()).contains("multiple accounts"));
        // The ACTIVE account's token belongs to the vendor CLI: adopt what its
        // slot holds, never POST.
        let mut st = State::load().unwrap();
        st.provider_accounts_mut(CLAUDE_SLUG).active = Some("duo@e.com".to_string());
        st.save().unwrap();
        let mut slot = claude_account_with_identity("duo@e.com", 3_600_000);
        slot.secret_blob = mock_claude_blob("slot-at", "slot-rt", 9_999_999_999_999);
        prime_active_account(&slot);
        cmd_token(Some("duo")).unwrap();
        assert_eq!(hit_count(&hits), 1, "no POST for the active account");
        assert_eq!(access_token_of("duo@e.com"), "slot-at");
        crate::endpoints::set_test_override(crate::endpoints::Endpoint::ClaudeToken, None);
    });
}

#[test]
fn an_in_sync_active_adoption_does_not_rewrite_state() {
    let _poll = POLL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    with_claude_home("live@e.com", |_| {
        let mut a = claude_account_with_identity("live@e.com", 3_600_000);
        a.secret_blob = mock_claude_blob("live-at", "live-rt", 9_999_999_999_999);
        a.access_token = "live-at".into();
        a.refresh_token = "live-rt".into();
        prime_active_account(&a);
        seed_claude_state(vec![a], Some("live@e.com"));
        let backups = || {
            std::fs::read_dir(crate::store::config_dir().unwrap().join("backups"))
                .map(|d| d.count())
                .unwrap_or(0)
        };
        // First pass may normalise; an idle repeat must not rotate a backup.
        crate::lifecycle::refresh_provider_active_account(CLAUDE_SLUG);
        let before = backups();
        crate::lifecycle::refresh_provider_active_account(CLAUDE_SLUG);
        assert_eq!(access_token_of("live@e.com"), "live-at");
        assert_eq!(backups(), before, "an idle adoption rewrote state.json");
    });
}
