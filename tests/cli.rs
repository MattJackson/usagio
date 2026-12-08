//! Black-box CLI integration tests. Each test runs the compiled `usagio`
//! binary as a subprocess with an isolated `HOME` (a fresh tempdir), so it never
//! touches the real `~/.config/usagio/state.json`, `~/.claude.json`, or the
//! network. (Keychain access isn't HOME-scoped, so `capture` is not exercised
//! here.) Accounts are keyed by email.
//!
//! Unix-only: the isolation trick relies on `HOME` — on Windows the config
//! path comes from `dirs::config_dir()` (`%APPDATA%`), which ignores `HOME`.
//! Wiring cross-platform test isolation via `WindowsPaths` overrides is a
//! v0.6 follow-up. Uses `cfg(unix)` so the strict-cfg guard leaves it alone.
#![cfg(unix)]

use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

// Compile-time anchor for the H4 fix (round-1 codeaudit): forces
// tests/common/mod.rs to at least compile in CI, so a future maintainer who
// starts using its `TestLogDir` / `TestConfigDir` immediately inherits the
// file-local `env_lock()` serialization rather than silently racing $HOME.
// The module is empty at the call sites we compile — every item is marked
// `#[allow(dead_code)]` — so this incurs no runtime cost.
mod common;

/// A `usagio` command pinned to an isolated HOME. On Linux the XDG spec
/// says `$XDG_CONFIG_HOME` (if set) wins over `$HOME/.config` — GitHub's
/// `ubuntu-latest` runner leaves it unset, but some Linux distros set it
/// system-wide, so we `env_remove` it to force the fall-through path.
/// Same for `$XDG_CACHE_HOME`. macOS ignores both.
fn bin(home: &TempDir) -> Command {
    let mut c = Command::cargo_bin("usagio").expect("binary builds");
    c.env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_CACHE_HOME");
    c
}

fn state_path(home: &TempDir) -> PathBuf {
    home.path()
        .join(".config")
        .join("usagio")
        .join("state.json")
}

fn seed_state(home: &TempDir, json: &str) {
    let p = state_path(home);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, json).unwrap();
}

/// Two fake accounts in the email-keyed shape. `keychain_blob` is only parsed on
/// capture, never on load, so a dummy value is fine here.
const TWO_ACCOUNTS: &str = r#"{
  "accounts": [
    {"email":"personal@example.org","access_token":"a","refresh_token":"b","expires_at":0,"keychain_blob":"{}","oauth_account":null,"user_id":null,"cached_usage":null},
    {"email":"dev@example.com","access_token":"c","refresh_token":"d","expires_at":0,"keychain_blob":"{}","oauth_account":null,"user_id":null,"cached_usage":null}
  ],
  "active": null,
  "autoswap_disabled": false,
  "trigger_pct": null
}"#;

/// The legacy name-keyed shape, to prove migration on load.
const OLD_SHAPE: &str = r#"{
  "accounts": [
    {"name":"dev1","email":"dev@example.com","access_token":"c","refresh_token":"d","expires_at":0,"keychain_blob":"{}"},
    {"name":"Personal","email":"personal@example.org","access_token":"a","refresh_token":"b","expires_at":0,"keychain_blob":"{}"}
  ],
  "active": "Personal"
}"#;

fn account_emails_lower(home: &TempDir) -> Vec<String> {
    let s = fs::read_to_string(state_path(home)).unwrap();
    let v: serde_json::Value = serde_json::from_str(&s).unwrap();
    // Saved as schema v3: Claude's accounts live under providers.claude.
    v["providers"]["claude"]["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["key"].as_str().unwrap().to_lowercase())
        .collect()
}

#[test]
fn help_lists_subcommands() {
    let home = TempDir::new().unwrap();
    bin(&home)
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("usagio capture"))
        .stdout(predicate::str::contains("switch"))
        .stdout(predicate::str::contains("start"))
        .stdout(predicate::str::contains("continue"))
        .stdout(predicate::str::contains("token"))
        .stdout(predicate::str::contains("watch"))
        .stdout(predicate::str::contains("report"))
        .stdout(predicate::str::contains("install"))
        .stdout(predicate::str::contains("uninstall"))
        .stdout(predicate::str::contains("rm <email>"));
}

#[test]
fn help_subcommand_matches_flag() {
    let home = TempDir::new().unwrap();
    let help = bin(&home)
        .arg("help")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "usage & automatic account switching",
        ))
        .stdout(predicate::str::contains("<provider>:email"))
        .get_output()
        .stdout
        .clone();
    let flag = bin(&home)
        .arg("--help")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(help, flag);
}

#[test]
fn version_flag() {
    let home = TempDir::new().unwrap();
    bin(&home)
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("usagio "));
}

#[test]
fn unknown_command_exits_two() {
    let home = TempDir::new().unwrap();
    bin(&home)
        .arg("bogus")
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("unknown command"));
}

#[test]
fn bare_list_with_no_accounts() {
    let home = TempDir::new().unwrap();
    bin(&home)
        .assert()
        .success()
        .stdout(predicate::str::contains("No accounts yet"));
}

#[test]
fn rm_missing_account_errors() {
    let home = TempDir::new().unwrap();
    seed_state(&home, TWO_ACCOUNTS);
    bin(&home)
        .args(["rm", "nobody@example.com"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no account matches"));
}

#[test]
fn switch_with_no_accounts_errors() {
    let home = TempDir::new().unwrap();
    bin(&home)
        .args(["switch", "nope@example.com"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no accounts yet"));
}

#[test]
fn rm_removes_seeded_account_by_prefix() {
    let home = TempDir::new().unwrap();
    seed_state(&home, TWO_ACCOUNTS);
    // Unique prefix "dev" resolves to dev@example.com.
    bin(&home)
        .args(["rm", "dev"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed dev@example.com"));
    let emails = account_emails_lower(&home);
    assert!(!emails.contains(&"dev@example.com".to_string()));
    assert!(emails.contains(&"personal@example.org".to_string()));
}

#[test]
fn rm_of_active_account_clears_active() {
    let home = TempDir::new().unwrap();
    seed_state(
        &home,
        &TWO_ACCOUNTS.replace("\"active\": null", "\"active\": \"dev@example.com\""),
    );
    assert!(
        fs::read_to_string(state_path(&home))
            .unwrap()
            .contains("\"active\": \"dev@example.com\""),
        "fixture must seed an active account"
    );
    bin(&home)
        .args(["rm", "dev"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed dev@example.com"));
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state_path(&home)).unwrap()).unwrap();
    assert!(
        state["active"].is_null(),
        "removing the active account must clear state.active, got {}",
        state["active"]
    );
}

#[test]
fn rm_is_case_insensitive() {
    let home = TempDir::new().unwrap();
    seed_state(&home, TWO_ACCOUNTS);
    bin(&home)
        .args(["rm", "PERSONAL@EXAMPLE.ORG"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed personal@example.org"));
    let emails = account_emails_lower(&home);
    assert!(!emails.contains(&"personal@example.org".to_string()));
    assert!(emails.contains(&"dev@example.com".to_string()));
}

#[test]
fn rm_ambiguous_prefix_errors() {
    let home = TempDir::new().unwrap();
    seed_state(
        &home,
        r#"{"accounts":[
            {"email":"dev1@e.com","access_token":"a","refresh_token":"b","expires_at":0,"keychain_blob":"{}"},
            {"email":"dev2@e.com","access_token":"c","refresh_token":"d","expires_at":0,"keychain_blob":"{}"}
        ],"active":null}"#,
    );
    bin(&home)
        .args(["rm", "dev"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("matches more than one account"));
}

#[test]
fn migrates_old_name_keyed_state_on_load() {
    let home = TempDir::new().unwrap();
    seed_state(&home, OLD_SHAPE);
    // `list` reads (and migrates) the old shape; accounts show by email.
    bin(&home)
        .assert()
        .success()
        .stdout(predicate::str::contains("dev@example.com"))
        .stdout(predicate::str::contains("personal@example.org"));
}
