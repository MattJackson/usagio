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
//!   `trigger`: `always_on` puts the whole file in the system prompt every
//!   turn; `model_decision` puts only its path and description there; `glob`
//!   and `manual` load nothing up front. Any one rule file is cut at 24,000
//!   bytes. Rules are cumulative: every one found loads.
//! - Skills: only the frontmatter (name, description) is injected. CLI
//!   personal dirs (`~/.gemini/antigravity-cli/skills/`, `~/.gemini/skills/`)
//!   beat the workspace (`<dir>/.agents/skills/`), which beats
//!   `~/.gemini/config/skills/`, which beats agy's built-in skills; a name
//!   counts once.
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

/// How a modular rule's frontmatter `trigger` loads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RuleLoad {
    /// `always_on`: the whole body (capped) every turn.
    Full,
    /// `model_decision`: the path and description only.
    Description(String),
    /// `glob`, `manual`, unknown or missing: nothing up front.
    Nothing,
}

/// Parse a modular rule's frontmatter into how agy loads it up front.
pub(super) fn rule_load(text: &str) -> RuleLoad {
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return RuleLoad::Nothing;
    }
    let mut trigger = None;
    let mut description = None;
    for line in lines {
        if line.trim_end() == "---" {
            return match trigger.as_deref() {
                Some("always_on") => RuleLoad::Full,
                Some("model_decision") => RuleLoad::Description(description.unwrap_or_default()),
                _ => RuleLoad::Nothing,
            };
        }
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
            match k.trim() {
                "trigger" => trigger = Some(v),
                "description" => description = Some(v),
                _ => {}
            }
        }
    }
    RuleLoad::Nothing // unterminated frontmatter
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

/// A standalone AGENTS.md / GEMINI.md: always on, cut at the rule cap.
fn push_standalone(items: &mut Vec<LedgerItem>, path: PathBuf, kind: ItemKind, name: String) {
    let Some(mut bytes) = crate::context_ledger::read_capped(&path) else {
        return;
    };
    bytes.truncate(RULE_MAX_BYTES);
    push_text(items, &path, kind, name, &String::from_utf8_lossy(&bytes));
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
            RuleLoad::Full => {
                let mut capped = bytes;
                capped.truncate(RULE_MAX_BYTES);
                let text = String::from_utf8_lossy(&capped);
                push_text(items, &path, kind, format!("{scope} rule: {stem}"), &text);
            }
            RuleLoad::Description(d) => {
                let text = format!("{}\n{d}", path.display());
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
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if seen.contains(&name) {
            continue;
        }
        seen.push(name.clone());
        crate::context_ledger::push_frontmatter_if_exists(
            items,
            dir.join("SKILL.md"),
            ItemKind::Skill,
            &format!("{scope} skill: {name}"),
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
    let gemini = home.map(|h| h.join(".gemini"));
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
    for dir in levels.iter().rev() {
        for ad in agents_dirs(dir) {
            push_skills(&mut items, &ad.join("skills"), &mut seen, "Project");
        }
    }
    if let (Some(g), Some(c)) = (&gemini, &config) {
        push_skills(&mut items, &c.join("skills"), &mut seen, "Global");
        push_skills(
            &mut items,
            &g.join("antigravity-cli").join("builtin").join("skills"),
            &mut seen,
            "Built-in",
        );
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
