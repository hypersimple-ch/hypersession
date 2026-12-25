use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use hypersession_core::WorkerCli;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillKind {
    Skill,
    Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    Project,
    Global,
    Plugin,
    Builtin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillEntry {
    pub name: String,
    pub slash_command: String,
    pub kind: SkillKind,
    pub source: SkillSource,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSearchPaths {
    pub agy_global_config_dir: PathBuf,
    pub agy_builtin_dir: PathBuf,
    pub omp_agent_dir: PathBuf,
    pub omp_plugins_dir: PathBuf,
    pub omp_skillshare_dir: PathBuf,
    pub user_home_dir: PathBuf,
}

impl SkillSearchPaths {
    pub fn default_paths() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
        let agy_global_config_dir = home.join(".gemini").join("config");
        let agy_builtin_dir = home.join(".gemini").join("antigravity-cli").join("builtin");
        let omp_agent_dir = std::env::var_os("PI_CODING_AGENT_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".omp").join("agent"));
        let omp_plugins_dir = home.join(".omp").join("plugins");
        let omp_skillshare_dir = home.join(".omp").join("skillshare");
        Self {
            agy_global_config_dir,
            agy_builtin_dir,
            omp_agent_dir,
            omp_plugins_dir,
            omp_skillshare_dir,
            user_home_dir: home,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillMatchOutcome {
    Matched {
        entry: SkillEntry,
        score: u16,
        exact: bool,
    },
    Ambiguous {
        suggestions: Vec<SkillEntry>,
    },
    NotFound {
        suggestions: Vec<SkillEntry>,
    },
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct SkillFrontmatter {
    name: Option<String>,
    disable_slash_command: bool,
    enabled: Option<bool>,
}

fn strip_matching_quotes(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.len() >= 2 {
        let bytes = trimmed.as_bytes();
        if (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
        {
            return trimmed[1..trimmed.len() - 1].trim();
        }
    }
    trimmed
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_skill_frontmatter(content: &str) -> SkillFrontmatter {
    let mut fm = SkillFrontmatter::default();
    let mut lines = content.lines();
    let Some(first) = lines.next() else {
        return fm;
    };
    if first.trim() != "---" {
        return fm;
    }

    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Only inspect top-level keys (not indented nested fields).
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let Some((key, raw_val)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let val = strip_matching_quotes(raw_val);
        match key.as_str() {
            "name" if !val.is_empty() => {
                fm.name = Some(val.to_string());
            }
            "disable-slash-command" | "disable_slash_command" => {
                if parse_bool(val) == Some(true) {
                    fm.disable_slash_command = true;
                }
            }
            "enabled" => {
                fm.enabled = parse_bool(val);
            }
            _ => {}
        }
    }
    fm
}

fn walk_up_to_repo_root(cwd: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut current = Some(cwd);
    let mut found_git = false;

    while let Some(dir) = current {
        chain.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            found_git = true;
            break;
        }
        current = dir.parent();
    }

    if found_git {
        chain
    } else {
        vec![cwd.to_path_buf()]
    }
}

fn sorted_dir_entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<(String, PathBuf)> = read
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            Some((name, entry.path()))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.into_iter().map(|(_, path)| path).collect()
}

fn push_unique(out: &mut Vec<SkillEntry>, seen: &mut HashSet<String>, entry: SkillEntry) {
    let key = entry.slash_command.to_ascii_lowercase();
    if seen.insert(key) {
        out.push(entry);
    }
}

fn load_skill_from_file(
    skill_md: &Path,
    default_name: &str,
    source: SkillSource,
    cli: WorkerCli,
) -> Option<SkillEntry> {
    if !skill_md.is_file() {
        return None;
    }
    let content = std::fs::read_to_string(skill_md).ok()?;
    let fm = parse_skill_frontmatter(&content);

    match cli {
        WorkerCli::Agy => {
            if fm.disable_slash_command {
                return None;
            }
        }
        WorkerCli::Omp => {
            if fm.enabled == Some(false) || fm.disable_slash_command {
                return None;
            }
        }
    }

    let name = fm
        .name
        .filter(|n| match cli {
            WorkerCli::Agy => !n.is_empty(),
            WorkerCli::Omp => !n.is_empty() && !n.contains('/') && !n.contains('\\'),
        })
        .unwrap_or_else(|| default_name.to_string());

    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return None;
    }

    let slash_command = match cli {
        WorkerCli::Agy => format!("/{trimmed_name}"),
        WorkerCli::Omp => format!("/skill:{trimmed_name}"),
    };

    Some(SkillEntry {
        name: trimmed_name.to_string(),
        slash_command,
        kind: SkillKind::Skill,
        source,
        path: skill_md.to_path_buf(),
    })
}

fn scan_skills_dir(
    skills_dir: &Path,
    source: SkillSource,
    cli: WorkerCli,
    out: &mut Vec<SkillEntry>,
    seen: &mut HashSet<String>,
) {
    if !skills_dir.is_dir() {
        return;
    }
    for path in sorted_dir_entries(skills_dir) {
        if !path.is_dir() {
            continue;
        }
        let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let skill_md = path.join("SKILL.md");
        if let Some(entry) = load_skill_from_file(&skill_md, dir_name, source, cli) {
            push_unique(out, seen, entry);
        }
    }
}

fn scan_commands_dir(
    commands_dir: &Path,
    source: SkillSource,
    out: &mut Vec<SkillEntry>,
    seen: &mut HashSet<String>,
) {
    if !commands_dir.is_dir() {
        return;
    }
    for path in sorted_dir_entries(commands_dir) {
        if !path.is_file() {
            continue;
        }
        let is_md = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"));
        if !is_md {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let fm = parse_skill_frontmatter(&content);
        if fm.disable_slash_command || fm.enabled == Some(false) {
            continue;
        }
        let name = fm.name.unwrap_or_else(|| stem.to_string());
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        push_unique(
            out,
            seen,
            SkillEntry {
                name: trimmed.to_string(),
                slash_command: format!("/{trimmed}"),
                kind: SkillKind::Command,
                source,
                path,
            },
        );
    }
}

fn read_agy_plugin_overrides(config_json_path: &Path) -> HashMap<String, bool> {
    let mut overrides = HashMap::new();
    let Ok(raw) = std::fs::read_to_string(config_json_path) else {
        return overrides;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return overrides;
    };
    let Some(plugins) = val.get("plugins").and_then(Value::as_object) else {
        return overrides;
    };
    for (name, cfg) in plugins {
        if let Some(enabled) = cfg.get("enabled").and_then(Value::as_bool) {
            overrides.insert(name.clone(), enabled);
        }
    }
    overrides
}

fn find_agy_plugin_manifest(plugin_dir: &Path) -> Option<PathBuf> {
    [
        plugin_dir.join("plugin.json"),
        plugin_dir.join(".antigravity-plugin").join("plugin.json"),
        plugin_dir.join(".gemini-plugin").join("plugin.json"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

fn is_agy_plugin_enabled(
    dir_name: &str,
    manifest_path: &Path,
    overrides: &HashMap<String, bool>,
) -> bool {
    if let Some(&enabled) = overrides.get(dir_name) {
        return enabled;
    }
    let Ok(raw) = std::fs::read_to_string(manifest_path) else {
        return true;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return true;
    };
    !val.get("disabled").and_then(Value::as_bool).unwrap_or(false)
}

fn load_agy_plugin_dir(
    plugin_dir: &Path,
    source: SkillSource,
    overrides: &HashMap<String, bool>,
    out: &mut Vec<SkillEntry>,
    seen: &mut HashSet<String>,
) {
    if !plugin_dir.is_dir() {
        return;
    }
    let Some(dir_name) = plugin_dir.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let Some(manifest) = find_agy_plugin_manifest(plugin_dir) else {
        return;
    };
    if !is_agy_plugin_enabled(dir_name, &manifest, overrides) {
        return;
    }
    scan_skills_dir(&plugin_dir.join("skills"), source, WorkerCli::Agy, out, seen);
    scan_commands_dir(&plugin_dir.join("workflows"), source, out, seen);
    scan_commands_dir(&plugin_dir.join("commands"), source, out, seen);
}

fn load_agy_plugins_in(
    plugins_dir: &Path,
    source: SkillSource,
    overrides: &HashMap<String, bool>,
    out: &mut Vec<SkillEntry>,
    seen: &mut HashSet<String>,
) {
    if !plugins_dir.is_dir() {
        return;
    }
    for plugin_dir in sorted_dir_entries(plugins_dir) {
        load_agy_plugin_dir(&plugin_dir, source, overrides, out, seen);
    }
}

fn read_json_config_entries(json_path: &Path) -> Vec<PathBuf> {
    let Ok(raw) = std::fs::read_to_string(json_path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(parent) = json_path.parent() else {
        return Vec::new();
    };
    let Some(entries) = val.get("entries").and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|item| {
            let s = item
                .as_str()
                .or_else(|| item.get("path").and_then(Value::as_str))?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            let p = Path::new(trimmed);
            if p.is_absolute() {
                Some(p.to_path_buf())
            } else {
                Some(parent.join(p))
            }
        })
        .collect()
}

fn load_agy_skills_json(
    json_path: &Path,
    source: SkillSource,
    out: &mut Vec<SkillEntry>,
    seen: &mut HashSet<String>,
) {
    for entry_path in read_json_config_entries(json_path) {
        let direct = entry_path.join("SKILL.md");
        if direct.is_file() {
            if let Some(dir_name) = entry_path.file_name().and_then(|n| n.to_str())
                && let Some(entry) = load_skill_from_file(&direct, dir_name, source, WorkerCli::Agy)
            {
                push_unique(out, seen, entry);
            }
        } else {
            scan_skills_dir(&entry_path, source, WorkerCli::Agy, out, seen);
        }
    }
}

fn load_agy_plugins_json(
    json_path: &Path,
    source: SkillSource,
    overrides: &HashMap<String, bool>,
    out: &mut Vec<SkillEntry>,
    seen: &mut HashSet<String>,
) {
    for entry_path in read_json_config_entries(json_path) {
        if find_agy_plugin_manifest(&entry_path).is_some() {
            load_agy_plugin_dir(&entry_path, source, overrides, out, seen);
        } else {
            load_agy_plugins_in(&entry_path, source, overrides, out, seen);
        }
    }
}

pub fn discover_agy_skills(cwd: &Path, paths: &SkillSearchPaths) -> Vec<SkillEntry> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let overrides = read_agy_plugin_overrides(&paths.agy_global_config_dir.join("config.json"));

    // 1. Project / worktree (walk up to repo root).
    for dir in walk_up_to_repo_root(cwd) {
        for root in [".agents", ".agent", "_agents", "_agent"] {
            let base = dir.join(root);
            if !base.is_dir() {
                continue;
            }
            scan_skills_dir(
                &base.join("skills"),
                SkillSource::Project,
                WorkerCli::Agy,
                &mut out,
                &mut seen,
            );
            load_agy_plugins_in(
                &base.join("plugins"),
                SkillSource::Project,
                &overrides,
                &mut out,
                &mut seen,
            );
            scan_commands_dir(&base.join("workflows"), SkillSource::Project, &mut out, &mut seen);
            scan_commands_dir(&base.join("commands"), SkillSource::Project, &mut out, &mut seen);
            load_agy_skills_json(
                &base.join("skills.json"),
                SkillSource::Project,
                &mut out,
                &mut seen,
            );
            load_agy_plugins_json(
                &base.join("plugins.json"),
                SkillSource::Project,
                &overrides,
                &mut out,
                &mut seen,
            );
        }
    }

    // 2. Global user skills, plugins, workflows, and commands.
    scan_skills_dir(
        &paths.agy_global_config_dir.join("skills"),
        SkillSource::Global,
        WorkerCli::Agy,
        &mut out,
        &mut seen,
    );
    load_agy_plugins_in(
        &paths.agy_global_config_dir.join("plugins"),
        SkillSource::Plugin,
        &overrides,
        &mut out,
        &mut seen,
    );
    scan_commands_dir(
        &paths.agy_global_config_dir.join("workflows"),
        SkillSource::Global,
        &mut out,
        &mut seen,
    );
    scan_commands_dir(
        &paths.agy_global_config_dir.join("global_workflows"),
        SkillSource::Global,
        &mut out,
        &mut seen,
    );
    scan_commands_dir(
        &paths.agy_global_config_dir.join("commands"),
        SkillSource::Global,
        &mut out,
        &mut seen,
    );

    // 3. Built-in skills and plugins.
    scan_skills_dir(
        &paths.agy_builtin_dir.join("skills"),
        SkillSource::Builtin,
        WorkerCli::Agy,
        &mut out,
        &mut seen,
    );
    load_agy_plugins_in(
        &paths.agy_builtin_dir.join("plugins"),
        SkillSource::Builtin,
        &overrides,
        &mut out,
        &mut seen,
    );

    // 4. Global declared configs.
    load_agy_skills_json(
        &paths.agy_global_config_dir.join("skills.json"),
        SkillSource::Global,
        &mut out,
        &mut seen,
    );
    load_agy_plugins_json(
        &paths.agy_global_config_dir.join("plugins.json"),
        SkillSource::Plugin,
        &overrides,
        &mut out,
        &mut seen,
    );

    out
}

fn read_omp_disabled_providers(config_yml_path: &Path) -> HashSet<String> {
    let mut disabled = HashSet::new();
    let Ok(content) = std::fs::read_to_string(config_yml_path) else {
        return disabled;
    };

    let mut in_list = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if in_list {
            if let Some(item) = trimmed.strip_prefix('-') {
                let value = strip_matching_quotes(item).to_ascii_lowercase();
                if !value.is_empty() {
                    disabled.insert(value);
                }
                continue;
            }
            if !line.starts_with(' ') && !line.starts_with('\t') {
                in_list = false;
            } else {
                continue;
            }
        }
        if !line.starts_with(' ')
            && !line.starts_with('\t')
            && let Some(rest) = trimmed.strip_prefix("disabledProviders:")
        {
            let rest = rest.trim();
            if let Some(inner) = rest.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                for item in inner.split(',') {
                    let value = strip_matching_quotes(item).to_ascii_lowercase();
                    if !value.is_empty() {
                        disabled.insert(value);
                    }
                }
            } else {
                in_list = true;
            }
        }
    }
    disabled
}

fn scan_skillshare_recursive(
    dir: &Path,
    depth: usize,
    out: &mut Vec<SkillEntry>,
    seen: &mut HashSet<String>,
) {
    if depth > 4 || !dir.is_dir() {
        return;
    }
    let skill_md = dir.join("SKILL.md");
    if skill_md.is_file() {
        if let Some(dir_name) = dir.file_name().and_then(|n| n.to_str())
            && let Some(entry) =
                load_skill_from_file(&skill_md, dir_name, SkillSource::Global, WorkerCli::Omp)
        {
            push_unique(out, seen, entry);
        }
        return;
    }
    for child in sorted_dir_entries(dir) {
        if child.is_dir() {
            scan_skillshare_recursive(&child, depth + 1, out, seen);
        }
    }
}

pub fn discover_omp_skills(cwd: &Path, paths: &SkillSearchPaths) -> Vec<SkillEntry> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let disabled = read_omp_disabled_providers(&paths.omp_agent_dir.join("config.yml"));
    let walk = walk_up_to_repo_root(cwd);

    // 1. Native Project.
    for dir in &walk {
        let base = dir.join(".omp");
        scan_skills_dir(
            &base.join("skills"),
            SkillSource::Project,
            WorkerCli::Omp,
            &mut out,
            &mut seen,
        );
        scan_commands_dir(&base.join("commands"), SkillSource::Project, &mut out, &mut seen);
    }

    // 2. Native Global.
    scan_skills_dir(
        &paths.omp_agent_dir.join("skills"),
        SkillSource::Global,
        WorkerCli::Omp,
        &mut out,
        &mut seen,
    );
    scan_commands_dir(
        &paths.omp_agent_dir.join("commands"),
        SkillSource::Global,
        &mut out,
        &mut seen,
    );

    // 3. Skillshare.
    if paths.omp_skillshare_dir.is_dir() {
        scan_skillshare_recursive(&paths.omp_skillshare_dir, 0, &mut out, &mut seen);
    }

    // 4. OMP Plugins / Extensions.
    let extensions_dir = paths.omp_agent_dir.join("extensions");
    for ext in sorted_dir_entries(&extensions_dir) {
        if ext.is_dir() {
            scan_skills_dir(
                &ext.join("skills"),
                SkillSource::Plugin,
                WorkerCli::Omp,
                &mut out,
                &mut seen,
            );
        }
    }
    let node_modules = paths.omp_plugins_dir.join("node_modules");
    for entry in sorted_dir_entries(&node_modules) {
        if !entry.is_dir() {
            continue;
        }
        let is_scope = entry
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('@'));
        if is_scope {
            for scoped in sorted_dir_entries(&entry) {
                if scoped.is_dir() {
                    scan_skills_dir(
                        &scoped.join("skills"),
                        SkillSource::Plugin,
                        WorkerCli::Omp,
                        &mut out,
                        &mut seen,
                    );
                }
            }
        } else {
            scan_skills_dir(
                &entry.join("skills"),
                SkillSource::Plugin,
                WorkerCli::Omp,
                &mut out,
                &mut seen,
            );
        }
    }

    // 5. Secondary providers (respecting disabledProviders).
    if !disabled.contains("claude") {
        for dir in &walk {
            let base = dir.join(".claude");
            scan_skills_dir(
                &base.join("skills"),
                SkillSource::Project,
                WorkerCli::Omp,
                &mut out,
                &mut seen,
            );
            scan_commands_dir(&base.join("commands"), SkillSource::Project, &mut out, &mut seen);
        }
        let user_claude = paths.user_home_dir.join(".claude");
        scan_skills_dir(
            &user_claude.join("skills"),
            SkillSource::Global,
            WorkerCli::Omp,
            &mut out,
            &mut seen,
        );
        scan_commands_dir(
            &user_claude.join("commands"),
            SkillSource::Global,
            &mut out,
            &mut seen,
        );
    }

    if !disabled.contains("agents") {
        for dir in &walk {
            for root in [".agents", ".agent"] {
                scan_skills_dir(
                    &dir.join(root).join("skills"),
                    SkillSource::Project,
                    WorkerCli::Omp,
                    &mut out,
                    &mut seen,
                );
            }
        }
        for root in [".agents", ".agent"] {
            scan_skills_dir(
                &paths.user_home_dir.join(root).join("skills"),
                SkillSource::Global,
                WorkerCli::Omp,
                &mut out,
                &mut seen,
            );
        }
    }

    if !disabled.contains("codex") && !disabled.contains("openai-codex") {
        for dir in &walk {
            scan_skills_dir(
                &dir.join(".codex").join("skills"),
                SkillSource::Project,
                WorkerCli::Omp,
                &mut out,
                &mut seen,
            );
        }
    }

    if !disabled.contains("opencode") {
        for dir in &walk {
            let base = dir.join(".opencode");
            scan_skills_dir(
                &base.join("skills"),
                SkillSource::Project,
                WorkerCli::Omp,
                &mut out,
                &mut seen,
            );
            scan_commands_dir(&base.join("commands"), SkillSource::Project, &mut out, &mut seen);
        }
    }

    // 6. Managed skills.
    scan_skills_dir(
        &paths.omp_agent_dir.join("managed-skills"),
        SkillSource::Builtin,
        WorkerCli::Omp,
        &mut out,
        &mut seen,
    );

    out
}

pub fn discover_skills(cli: WorkerCli, cwd: &Path, paths: &SkillSearchPaths) -> Vec<SkillEntry> {
    match cli {
        WorkerCli::Agy => discover_agy_skills(cwd, paths),
        WorkerCli::Omp => discover_omp_skills(cwd, paths),
    }
}

fn strip_skill_prefixes(raw: &str) -> (&str, bool) {
    let mut s = raw.trim();
    while let Some(rest) = s.strip_prefix('/') {
        s = rest;
    }
    let mut had_skill_prefix = false;
    if s.len() >= 6 && s[..6].eq_ignore_ascii_case("skill:") {
        had_skill_prefix = true;
        s = &s[6..];
        while let Some(rest) = s.strip_prefix('/') {
            s = rest;
        }
    }
    (s, had_skill_prefix)
}

pub fn normalize_skill_key(raw: &str) -> String {
    let (stripped, _) = strip_skill_prefixes(raw);
    stripped
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn tokenize_skill(raw: &str) -> Vec<String> {
    let (stripped, _) = strip_skill_prefixes(raw);
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;

    for ch in stripped.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower && !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
        prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        current.push(ch.to_ascii_lowercase());
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let m = a_chars.len();
    let n = b_chars.len();
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }

    let mut prev_prev = vec![0usize; n + 1];
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];

    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
            let mut best = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1
                && j > 1
                && a_chars[i - 1] == b_chars[j - 2]
                && a_chars[i - 2] == b_chars[j - 1]
            {
                best = best.min(prev_prev[j - 2] + 1);
            }
            curr[j] = best;
        }
        std::mem::swap(&mut prev_prev, &mut prev);
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

fn token_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let max_len = a.chars().count().max(b.chars().count());
    if max_len == 0 {
        return 0.0;
    }
    let dist = damerau_levenshtein(a, b);
    (1.0 - dist as f64 / max_len as f64).max(0.0)
}

fn symmetric_token_score(q_tokens: &[String], e_tokens: &[String]) -> u16 {
    if q_tokens.is_empty() || e_tokens.is_empty() {
        return 0;
    }
    let avg_best = |from: &[String], to: &[String]| -> f64 {
        let sum: f64 = from
            .iter()
            .map(|f| {
                to.iter()
                    .map(|t| token_similarity(f, t))
                    .fold(0.0_f64, f64::max)
            })
            .sum();
        sum / from.len() as f64
    };
    let forward = avg_best(q_tokens, e_tokens);
    let backward = avg_best(e_tokens, q_tokens);
    ((forward + backward) * 0.5 * 880.0).round() as u16
}

pub fn match_skill(query: &str, entries: &[SkillEntry]) -> SkillMatchOutcome {
    let q_norm = normalize_skill_key(query);
    if q_norm.is_empty() || entries.is_empty() {
        return SkillMatchOutcome::NotFound {
            suggestions: Vec::new(),
        };
    }

    let (q_stripped, prefer_skill) = strip_skill_prefixes(query);
    let q_lower = q_stripped.to_ascii_lowercase();

    // Pass 1: Exact normalized match.
    let exact_matches: Vec<&SkillEntry> = entries
        .iter()
        .filter(|e| {
            normalize_skill_key(&e.name) == q_norm
                || normalize_skill_key(&e.slash_command) == q_norm
        })
        .collect();

    if exact_matches.len() == 1 {
        return SkillMatchOutcome::Matched {
            entry: exact_matches[0].clone(),
            score: 1000,
            exact: true,
        };
    }

    if exact_matches.len() > 1 {
        let raw_matches: Vec<&SkillEntry> = exact_matches
            .iter()
            .copied()
            .filter(|e| {
                let slash_no_lead = e.slash_command.trim_start_matches('/').to_ascii_lowercase();
                e.name.to_ascii_lowercase() == q_lower || slash_no_lead == q_lower
            })
            .collect();
        if raw_matches.len() == 1 {
            return SkillMatchOutcome::Matched {
                entry: raw_matches[0].clone(),
                score: 1000,
                exact: true,
            };
        }
        if prefer_skill {
            let skill_only: Vec<&SkillEntry> = exact_matches
                .iter()
                .copied()
                .filter(|e| e.kind == SkillKind::Skill)
                .collect();
            if skill_only.len() == 1 {
                return SkillMatchOutcome::Matched {
                    entry: skill_only[0].clone(),
                    score: 1000,
                    exact: true,
                };
            }
        }
        let suggestions = exact_matches.into_iter().take(5).cloned().collect();
        return SkillMatchOutcome::Ambiguous { suggestions };
    }

    // Pass 2: Fuzzy scoring (0..=999).
    let q_tokens = tokenize_skill(query);
    let mut scored: Vec<(u16, &SkillEntry)> = entries
        .iter()
        .map(|entry| {
            let e_norm = normalize_skill_key(&entry.name);
            let max_len = q_norm.len().max(e_norm.len());
            let min_len = q_norm.len().min(e_norm.len());

            let lev_score = if max_len > 0 {
                let dist = damerau_levenshtein(&q_norm, &e_norm);
                ((1.0 - dist as f64 / max_len as f64).max(0.0) * 950.0).round() as u16
            } else {
                0
            };

            let containment_score = if max_len > 0
                && (e_norm.starts_with(&q_norm) || q_norm.starts_with(&e_norm))
            {
                (650.0 + 250.0 * (min_len as f64 / max_len as f64)).round() as u16
            } else if max_len > 0 && (e_norm.contains(&q_norm) || q_norm.contains(&e_norm)) {
                (550.0 + 250.0 * (min_len as f64 / max_len as f64)).round() as u16
            } else {
                0
            };

            let e_tokens = tokenize_skill(&entry.name);
            let tok_score = symmetric_token_score(&q_tokens, &e_tokens);

            let score = lev_score.max(containment_score).max(tok_score).min(999);
            (score, entry)
        })
        .collect();

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.name.len().cmp(&b.1.name.len()))
            .then_with(|| a.1.name.cmp(&b.1.name))
    });

    let suggestions: Vec<SkillEntry> = scored
        .iter()
        .filter(|(score, _)| *score >= 450)
        .take(5)
        .map(|(_, entry)| (*entry).clone())
        .collect();

    let (top_score, top_entry) = scored[0];
    let second_score = scored.get(1).map(|(s, _)| *s).unwrap_or(0);

    if top_score >= 820 && top_score.saturating_sub(second_score) >= 120 {
        SkillMatchOutcome::Matched {
            entry: top_entry.clone(),
            score: top_score,
            exact: false,
        }
    } else if top_score >= 650
        && suggestions.len() > 1
        && top_score.saturating_sub(second_score) < 120
    {
        SkillMatchOutcome::Ambiguous { suggestions }
    } else {
        SkillMatchOutcome::NotFound { suggestions }
    }
}

pub fn format_skill_invocation(entry: &SkillEntry, prompt: Option<&str>) -> String {
    match prompt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => format!("{} {p}", entry.slash_command),
        None => entry.slash_command.clone(),
    }
}
