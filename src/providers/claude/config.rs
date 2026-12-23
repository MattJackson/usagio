//! OAuth + API constants for Claude Code's public OAuth client.
//! These values are the ones the official Claude Code CLI uses for
//! subscription (Pro/Max) authentication; they are not secret.

use std::path::{Path, PathBuf};

pub(crate) const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

/// Endpoint the `/usage` command hits. Returns limits + reset times.
pub(crate) const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// Messages API. The usage probe sends a one-token request here and reads
/// the `anthropic-ratelimit-unified-*` response headers.
pub(crate) const MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
/// The cheapest model, for the probe (`max_tokens: 0`, ~33 input tokens).
pub(crate) const PROBE_MODEL: &str = "claude-haiku-5-5";
/// OAuth-bearer Messages requests must identify as Claude Code.
pub(crate) const PROBE_SYSTEM: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
/// Profile endpoint, used to label an account with its email/name.
pub(crate) const PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";

/// OAuth token endpoint (refresh_token grant).
pub(crate) const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";

/// Beta header required for OAuth-bearer requests.
pub(crate) const OAUTH_BETA: &str = "oauth-2025-04-20";

/// Claude Code version to present when the installed one is older or can't be
/// found. The `cedar_ember` reset-grant block on `/usage` is gated on a
/// *current* CLI version: a stale (or absent) user-agent comes back
/// `eligible: false, ineligible_reason: "cli_version"`. The base usage numbers
/// are returned regardless, so a drift here degrades to "no reset offered",
/// never to broken usage.
const MIN_CLI_VERSION: Version = (2, 1, 357);

type Version = (u32, u32, u32);

/// `User-Agent` sent on OAuth-bearer requests, matching what the installed
/// Claude Code sends, so the version keeps up without a usagio release.
pub(crate) fn cli_user_agent() -> String {
    let (major, minor, patch) = installed_cli_version()
        .unwrap_or(MIN_CLI_VERSION)
        .max(MIN_CLI_VERSION);
    format!("claude-cli/{major}.{minor}.{patch} (external, cli)")
}

/// The installed Claude Code's version, from where its `claude` command leads
/// (never by running it). Looked up per request: it is a few file lookups, and
/// Claude Code updates itself while usagio runs.
fn installed_cli_version() -> Option<Version> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    // A menu-bar app started at login gets a minimal PATH.
    dirs.extend(dirs::home_dir().map(|h| h.join(".local/bin")));
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    let name = format!("claude{}", std::env::consts::EXE_SUFFIX);
    dirs.iter()
        .filter_map(|d| std::fs::canonicalize(d.join(&name)).ok())
        .find_map(|p| version_of_install(&p))
}

/// The version of the Claude Code install that `binary` (symlinks resolved)
/// belongs to: npm's `package.json`, else the versioned folder the native
/// installer and Homebrew use (`…/claude/versions/2.1.357`,
/// `…/Caskroom/claude-code/2.1.357/claude`).
fn version_of_install(binary: &Path) -> Option<Version> {
    let from_npm = binary.ancestors().skip(1).take(3).find_map(|dir| {
        let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
        let pkg: serde_json::Value = serde_json::from_str(&text).ok()?;
        (pkg["name"] == "@anthropic-ai/claude-code")
            .then(|| parse_version(pkg["version"].as_str()?))?
    });
    from_npm.or_else(|| {
        let parts: Vec<&str> = binary.iter().filter_map(|c| c.to_str()).collect();
        // Only below a Claude folder: a Node install's path has a version too.
        let claude = parts.iter().position(|c| c.starts_with("claude"))?;
        parts[claude + 1..].iter().find_map(|c| parse_version(c))
    })
}

/// `2.1.357`, or a build of it (`2.1.357@72a7…`, `2.1.357-beta.1`).
fn parse_version(s: &str) -> Option<Version> {
    let mut nums = s.split(['@', '-', '+']).next()?.split('.');
    let mut next = || nums.next()?.parse::<u32>().ok();
    let version = (next()?, next()?, next()?);
    nums.next().is_none().then_some(version)
}

/// Reset-grant program key used both to request the `cedar_ember` block on
/// `/usage` (`?cedar_ember=1`) and as the `program` field when claiming.
pub(crate) const RESET_PROGRAM: &str = "cedar_ember";

/// Claim endpoint for a banked usage-limit reset. `{org}` is the account's
/// organization uuid (from the profile endpoint). POST `{program, grant_id,
/// request_id}`; outcomes include `reset`, `already_used`, `not_limited`,
/// `cooldown`, `ineligible`, `unavailable`.
pub(crate) fn reset_claim_url(org_uuid: &str) -> String {
    format!("https://api.anthropic.com/api/organizations/{org_uuid}/reset_rate_limits")
}

/// Prepaid credit wallet for `{org}` — the "Usage credits" balance claude.ai
/// shows. `/usage` reports `spend.balance: null` even when the wallet holds
/// money, so this is the only place the real balance comes from. GET with the
/// OAuth bearer; the CLI reads `amount` (minor units) + `currency`.
pub(crate) fn prepaid_credits_url(org_uuid: &str) -> String {
    format!("https://api.anthropic.com/api/oauth/organizations/{org_uuid}/prepaid/credits")
}

/// claude.ai login page for Claude Code's OAuth client (subscription accounts).
pub(crate) const AUTHORIZE_URL: &str = "https://claude.com/cai/oauth/authorize";

/// Scopes Claude Code requests on a claude.ai login — what its keychain
/// credential carries, so a usagio-made login is indistinguishable.
pub(crate) const LOGIN_SCOPES: &[&str] = &[
    "user:profile",
    "user:inference",
    "user:sessions:claude_code",
    "user:mcp_servers",
    "user:file_upload",
    "user:plugins",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_version_comes_from_the_install_folder() {
        let v = |p: &str| version_of_install(Path::new(p));
        let native = "/no/such/.local/share/claude/versions";
        assert_eq!(v(&format!("{native}/2.1.357")), Some((2, 1, 357)));
        assert_eq!(
            v(&format!(
                "{native}/bundles/2.1.360@72a7.8f62/claude.app/Contents/MacOS/claude"
            )),
            Some((2, 1, 360))
        );
        assert_eq!(
            v("/no/such/Caskroom/claude-code/2.2.0/claude"),
            Some((2, 2, 0))
        );
        // Node's version is not Claude Code's.
        assert_eq!(v("/no/such/nodejs/22.3.0/bin/claude"), None);
        assert_eq!(v("/no/such/bin/claude"), None);
    }

    #[test]
    fn cli_version_comes_from_the_npm_package() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp
            .path()
            .join("nodejs/22.3.0/lib/node_modules/@anthropic-ai/claude-code");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"@anthropic-ai/claude-code","version":"2.3.4"}"#,
        )
        .unwrap();
        assert_eq!(version_of_install(&dir.join("cli.js")), Some((2, 3, 4)));
        assert_eq!(version_of_install(&dir.join("bin/claude")), Some((2, 3, 4)));
    }

    #[test]
    fn user_agent_is_never_older_than_the_known_good_version() {
        let ua = cli_user_agent();
        let version = ua
            .strip_prefix("claude-cli/")
            .and_then(|s| s.strip_suffix(" (external, cli)"))
            .and_then(parse_version)
            .unwrap_or_else(|| panic!("{ua}"));
        assert!(version >= MIN_CLI_VERSION, "{ua}");
    }

    #[test]
    fn versions_parse_with_and_without_a_build() {
        assert_eq!(parse_version("2.1.357@72a7"), Some((2, 1, 357)));
        assert_eq!(parse_version("2.1.357-beta.1"), Some((2, 1, 357)));
        assert_eq!(parse_version("2.1"), None);
        assert_eq!(parse_version("2.1.3.4"), None);
        assert_eq!(parse_version("versions"), None);
    }
}
