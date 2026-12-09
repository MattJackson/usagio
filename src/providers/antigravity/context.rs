//! Context discovery for Antigravity's `agy` CLI: what it injects every turn.
//!
//! From antigravity.google/docs (rules, customization-discovery; CLI tab),
//! checked 2026-12-09 against agy 1.5.27:
//!
//! - Rules. Standalone `AGENTS.md` / `GEMINI.md` (no frontmatter) are always
//!   on: globally `~/.gemini/{AGENTS,GEMINI}.md` and
//!   `~/.gemini/config/{AGENTS,GEMINI}.md`; in the workspace, at the start
//!   folder and every parent up to the repository root, `<dir>/{AGENTS,
//!   GEMINI}.md` and `<dir>/.agents/{AGENTS,GEMINI}.md`. Modular rules
//!   (`~/.gemini/config/rules/*.md`, `<dir>/.agents/rules/*.md`, and
//!   `~/.gemini/config/plugins/<p>/rules/*.md`) carry a frontmatter
//!   `trigger`: `always_on` puts the body (frontmatter stripped) in the system
//!   prompt every turn, `model_decision` only `- file://<path>:
//!   <description>`, `glob` and `manual` nothing up front. Any one rule file
//!   is cut at 24,000 bytes. Rules are cumulative: every one found loads.
//! - Skills: one line each, `- <name> (<path>): <description>` (name and
//!   description from the frontmatter); `disable-model-invocation: true`
//!   skills are left out. CLI personal dirs (`~/.gemini/antigravity-cli/
//!   skills/`, `~/.gemini/skills/`) and the cross-agent `~/.agents/skills/`
//!   beat the workspace (`<dir>/.agents/skills/`), which beats
//!   `~/.gemini/config/skills/`; a name counts once. agy's built-in skills
//!   are its baseline (and it gates which it offers), so they are not listed.
//!   `~/.claude/skills/` is not read.
//!
//! The formats and sources above were checked against the system prompt agy
//! 1.5.27 actually sends (a captured request from a project with one file of
//! each kind), not only the docs.
//! - Custom agents: `<n>.md` or `<n>/agent.md` under `.agents/agents/` and
//!   `~/.gemini/config/agents/`, frontmatter only.
//! - MCP: `mcpServers` in `~/.gemini/config/mcp_config.json` and
//!   `<dir>/.agents/mcp_config.json`; `disabled: true` servers never start.
//! - `.agent/`, `_agents/` and `_agent/` are read like `.agents/`.
//!
//! Not modelled: the 20,000-token rule budget that demotes the largest rules
//! to pointers when exceeded, and `.gemini/config.json`'s personal
//! customization dir.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::context_ledger::ledger_warn;
use crate::context_ledger::{file_mtime, tokenize, ItemKind, LedgerError, LedgerItem};

/// agy truncates a single rule file beyond this many bytes.
pub(super) const RULE_MAX_BYTES: usize = 24_000;

/// The folder names agy reads as the workspace customization folder.
const AGENTS_DIRS: &[&str] = &[".agents", ".agent", "_agents", "_agent"];

/// A file's YAML frontmatter as (key, value) pairs plus the body after it.
/// Values are unquoted; a block scalar (`>` / `|`) or indented continuation
/// lines are joined with spaces. `None` when there is no terminated block.
pub(super) fn frontmatter(text: &str) -> Option<(Vec<(String, String)>, &str)> {
    let rest = text
        .strip_prefix("---\r\n")
        .or_else(|| text.strip_prefix("---\n"))?;
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        offset += line.len();
        let l = line.trim_end();
        if l == "---" {
            for (_, v) in &mut pairs {
                *v = v.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
            }
            return Some((pairs, &rest[offset..]));
        }
        let continuation = l.starts_with([' ', '\t']);
        match (continuation, l.split_once(':')) {
            (false, Some((k, v))) => {
                let v = v.trim();
                let v = if matches!(v, ">" | "|" | ">-" | "|-") {
                    ""
                } else {
                    v
                };
                pairs.push((k.trim().to_string(), v.to_string()));
            }
            (true, _) => {
                if let Some((_, v)) = pairs.last_mut() {
                    if !v.is_empty() {
                        v.push(' ');
                    }
                    v.push_str(l.trim());
                }
            }
            _ => {}
        }
    }
    None
}

fn fm_get<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// How a modular rule's frontmatter `trigger` loads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RuleLoad {
    /// `always_on`: the body (frontmatter stripped, capped) every turn.
    Full(String),
    /// `model_decision`: `- file://<path>: <description>` only.
    Description(String),
    /// `glob`, `manual`, unknown or missing: nothing up front.
    Nothing,
}

/// Parse a modular rule into how agy loads it up front.
pub(super) fn rule_load(text: &str) -> RuleLoad {
    let Some((pairs, body)) = frontmatter(text) else {
        return RuleLoad::Nothing;
    };
    match fm_get(&pairs, "trigger") {
        Some("always_on") => RuleLoad::Full(body.to_string()),
        Some("model_decision") => {
            RuleLoad::Description(fm_get(&pairs, "description").unwrap_or("").to_string())
        }
        _ => RuleLoad::Nothing,
    }
}

/// The skill line agy puts in its system prompt, or `None` if the skill is
/// never offered to the model (`disable-model-invocation: true`).
pub(super) fn skill_line(text: &str, path: &Path, dir_name: &str) -> Option<(String, String)> {
    let (pairs, _) = frontmatter(text).unwrap_or_default();
    if fm_get(&pairs, "disable-model-invocation") == Some("true") {
        return None;
    }
    let name = fm_get(&pairs, "name")
        .filter(|n| !n.is_empty())
        .unwrap_or(dir_name)
        .to_string();
    let desc = fm_get(&pairs, "description").unwrap_or("");
    let line = format!("- {name} ({}): {desc}\n", path.display());
    Some((name, line))
}

fn count(text: &str) -> usize {
    tokenize::count_tokens(text, tokenize::TokenizerHint::Approx)
}

fn push_text(items: &mut Vec<LedgerItem>, path: &Path, kind: ItemKind, name: String, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    items.push(LedgerItem {
        kind,
        name,
        path: path.to_path_buf(),
        mtime: file_mtime(path),
        token_count: count(text),
        content_bytes: text.len(),
        tool_count: None,
    });
}

/// `text` cut at agy's per-rule cap (on a char boundary).
fn cap(text: &str) -> &str {
    if text.len() <= RULE_MAX_BYTES {
        return text;
    }
    let mut end = RULE_MAX_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A standalone AGENTS.md / GEMINI.md: always on, cut at the rule cap.
fn push_standalone(items: &mut Vec<LedgerItem>, path: PathBuf, kind: ItemKind, name: String) {
    let Some(bytes) = crate::context_ledger::read_capped(&path) else {
        return;
    };
    let text = String::from_utf8_lossy(&bytes);
    push_text(items, &path, kind, name, cap(&text));
}

/// Every `*.md` directly in `dir` (agy scans one level), sorted.
fn md_files(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md") && p.is_file())
        .collect();
    out.sort();
    out
}

/// Modular rules in `dir`, each as its trigger loads it.
fn push_rules(items: &mut Vec<LedgerItem>, dir: &Path, kind: ItemKind, scope: &str) {
    for path in md_files(dir) {
        let Some(bytes) = crate::context_ledger::read_capped(&path) else {
            continue;
        };
        let full = String::from_utf8_lossy(&bytes).into_owned();
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        match rule_load(&full) {
            RuleLoad::Full(body) => {
                let text = cap(&body);
                push_text(items, &path, kind, format!("{scope} rule: {stem}"), text);
            }
            RuleLoad::Description(d) => {
                let text = format!("- file://{}: {d}\n", path.display());
                push_text(
                    items,
                    &path,
                    kind,
                    format!("{scope} rule: {stem} (on demand)"),
                    &text,
                );
            }
            RuleLoad::Nothing => {}
        }
    }
}

/// Skill dirs (`<root>/<name>/SKILL.md`) not already seen by name.
fn push_skills(items: &mut Vec<LedgerItem>, root: &Path, seen: &mut Vec<String>, scope: &str) {
    let mut dirs: Vec<PathBuf> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("SKILL.md").is_file())
        .collect();
    dirs.sort();
    for dir in dirs {
        let path = dir.join("SKILL.md");
        let Some(bytes) = crate::context_ledger::read_capped(&path) else {
            continue;
        };
        let dir_name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some((name, line)) = skill_line(&String::from_utf8_lossy(&bytes), &path, &dir_name)
        else {
            continue;
        };
        if seen.contains(&name) {
            continue;
        }
        seen.push(name.clone());
        push_text(
            items,
            &path,
            ItemKind::Skill,
            format!("{scope} skill: {name}"),
            &line,
        );
    }
}

/// Custom agents: `<root>/<n>.md` or `<root>/<n>/agent.md`.
fn push_agents(items: &mut Vec<LedgerItem>, root: &Path, scope: &str) {
    let mut found: Vec<(String, PathBuf)> = md_files(root)
        .into_iter()
        .map(|p| {
            let n = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            (n, p)
        })
        .collect();
    for e in fs::read_dir(root).into_iter().flatten().flatten() {
        let p = e.path().join("agent.md");
        if p.is_file() {
            found.push((e.file_name().to_string_lossy().into_owned(), p));
        }
    }
    found.sort();
    for (name, path) in found {
        crate::context_ledger::push_frontmatter_if_exists(
            items,
            path,
            ItemKind::SubagentDef,
            &format!("{scope} agent: {name}"),
        );
    }
}

/// `mcpServers` of one `mcp_config.json`, as (name, config) to probe.
pub(super) fn mcp_servers(config: &Value) -> Vec<(String, Value)> {
    config
        .get("mcpServers")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(_, c)| c.get("disabled").and_then(Value::as_bool) != Some(true))
                .map(|(n, c)| (n.clone(), c.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn push_mcp(items: &mut Vec<LedgerItem>, path: &Path) {
    let Some(bytes) =
        crate::context_ledger::read_capped_max(path, crate::context_ledger::MAX_CONFIG_FILE_BYTES)
    else {
        return;
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return; // agy writes an empty file until a server is added
    }
    let config: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            ledger_warn!("could not parse {}: {}", path.display(), e);
            return;
        }
    };
    let launches = mcp_servers(&config)
        .into_iter()
        .map(|(name, cfg)| {
            // agy's remote servers use `serverUrl` / `httpUrl`.
            let launch = if cfg.get("serverUrl").is_some() || cfg.get("httpUrl").is_some() {
                Err("http transport not yet supported".to_string())
            } else {
                crate::context_ledger::mcp::stdio_json_launch(&cfg)
            };
            (name, launch)
        })
        .collect();
    for (name, result) in crate::context_ledger::probe_launches(launches) {
        match result {
            Ok(summary) => items.push(LedgerItem {
                kind: ItemKind::McpTools,
                name: format!("mcp: {name}"),
                path: path.to_path_buf(),
                mtime: file_mtime(path),
                token_count: summary.token_count,
                content_bytes: summary.byte_count,
                tool_count: Some(summary.tool_count),
            }),
            Err(err) => ledger_warn!("antigravity mcp {} skipped: {}", name, err),
        }
    }
}

pub(crate) fn collect(project: Option<&Path>) -> Result<Vec<LedgerItem>, LedgerError> {
    collect_from(crate::paths::user_home(), project)
}

/// `collect` with the home directory given (tests use a temp home).
pub(super) fn collect_from(
    home: Option<PathBuf>,
    project: Option<&Path>,
) -> Result<Vec<LedgerItem>, LedgerError> {
    let mut items = Vec::new();
    let gemini = home.as_ref().map(|h| h.join(".gemini"));
    // The cross-agent personal skills folder (`npx skills` installs here).
    let shared_skills = home.as_ref().map(|h| h.join(".agents").join("skills"));
    let config = gemini.as_ref().map(|g| g.join("config"));
    let proj = project.map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
    // Workspace levels, repository root first (outermost to innermost).
    let mut levels: Vec<PathBuf> = proj
        .as_deref()
        .map(|p| {
            crate::context_ledger::dirs_up_to_git_root(p)
                .into_iter()
                .map(Path::to_path_buf)
                .collect()
        })
        .unwrap_or_default();
    levels.reverse();
    let agents_dirs = |dir: &Path| -> Vec<PathBuf> {
        AGENTS_DIRS
            .iter()
            .map(|d| dir.join(d))
            .filter(|d| d.is_dir())
            .collect()
    };

    // Global rules.
    if let (Some(g), Some(c)) = (&gemini, &config) {
        for (dir, label) in [(g, "~/.gemini"), (c, "~/.gemini/config")] {
            for f in ["AGENTS.md", "GEMINI.md"] {
                push_standalone(
                    &mut items,
                    dir.join(f),
                    ItemKind::GlobalInstructions,
                    format!("Global {f} ({label})"),
                );
            }
        }
        push_rules(
            &mut items,
            &c.join("rules"),
            ItemKind::GlobalInstructions,
            "Global",
        );
        let mut plugins: Vec<PathBuf> = fs::read_dir(c.join("plugins"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        plugins.sort();
        for p in plugins {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            push_rules(
                &mut items,
                &p.join("rules"),
                ItemKind::PluginManifest,
                &format!("Plugin {name}"),
            );
        }
    }

    // Workspace rules, every level up to the repository root.
    for dir in &levels {
        let here = proj.as_deref() == Some(dir.as_path());
        let label = |f: &str| {
            if here {
                format!("Project {f}")
            } else {
                format!("{f} ({})", dir.display())
            }
        };
        for f in ["AGENTS.md", "GEMINI.md"] {
            push_standalone(
                &mut items,
                dir.join(f),
                ItemKind::ProjectInstructions,
                label(f),
            );
        }
        for ad in agents_dirs(dir) {
            let dname = ad.file_name().unwrap_or_default().to_string_lossy();
            for f in ["AGENTS.md", "GEMINI.md"] {
                push_standalone(
                    &mut items,
                    ad.join(f),
                    ItemKind::ProjectInstructions,
                    label(&format!("{dname}/{f}")),
                );
            }
            push_rules(
                &mut items,
                &ad.join("rules"),
                ItemKind::ProjectInstructions,
                "Project",
            );
        }
    }

    // Skills, highest precedence first so a name counts once.
    let mut seen: Vec<String> = Vec::new();
    if let Some(g) = &gemini {
        push_skills(
            &mut items,
            &g.join("antigravity-cli").join("skills"),
            &mut seen,
            "CLI",
        );
        push_skills(&mut items, &g.join("skills"), &mut seen, "Personal");
    }
    if let Some(s) = &shared_skills {
        push_skills(&mut items, s, &mut seen, "Personal");
    }
    for dir in levels.iter().rev() {
        for ad in agents_dirs(dir) {
            push_skills(&mut items, &ad.join("skills"), &mut seen, "Project");
        }
    }
    // agy's own built-in skills are not listed: like the CLI's system prompt,
    // they are agy's baseline, and agy decides which it offers (feature-gated).
    if let Some(c) = &config {
        push_skills(&mut items, &c.join("skills"), &mut seen, "Global");
    }

    // Custom agents.
    if let Some(c) = &config {
        push_agents(&mut items, &c.join("agents"), "Global");
    }
    for dir in &levels {
        for ad in agents_dirs(dir) {
            push_agents(&mut items, &ad.join("agents"), "Project");
        }
    }

    // MCP servers.
    if let Some(c) = &config {
        push_mcp(&mut items, &c.join("mcp_config.json"));
    }
    for dir in &levels {
        for ad in agents_dirs(dir) {
            push_mcp(&mut items, &ad.join("mcp_config.json"));
        }
    }

    Ok(items)
}
