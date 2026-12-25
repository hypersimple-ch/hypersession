use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use hypersession_core::config::{DEFAULT_TUI_FOCUS_SHORTCUT, parse_shortcut};
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::kitty::discover_kitty_sockets_in;

pub const OMP_EXTENSION_FILENAME: &str = "hypersession-bridge.ts";
pub const OMP_EXTENSION_SOURCE: &str = include_str!("../assets/hypersession-bridge.ts");
pub const KITTY_CONF_FILENAME: &str = "hypersession.conf";

const HYPR_BEGIN_MARKER: &str = "-- BEGIN HYPERSESSION MANAGED KEYBINDS";
const HYPR_END_MARKER: &str = "-- END HYPERSESSION MANAGED KEYBINDS";

#[derive(Debug, Error)]
pub enum InstallError {
    #[error("failed to resolve home directory")]
    NoHomeDir,
    #[error("invalid shortcut: {0}")]
    InvalidShortcut(String),
    #[error("invalid existing JSON in {path}: {source}")]
    InvalidJson {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("expected top-level JSON object in {0}")]
    NotJsonObject(PathBuf),
    #[error("filesystem error at {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub hooks_path: PathBuf,
    pub omp_extensions_dir: PathBuf,
    pub hypersession_bin: String,
    pub kitty_config_dir: Option<PathBuf>,
    pub hypr_user_keybinds_path: Option<PathBuf>,
    pub tui_focus_shortcut: String,
}

impl InstallOptions {
    pub fn default_options(hypersession_bin: Option<String>) -> Result<Self, InstallError> {
        let home = dirs::home_dir().ok_or(InstallError::NoHomeDir)?;
        let bin = hypersession_bin
            .or_else(|| {
                std::env::current_exe()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "hypersession".to_string());
        Ok(Self {
            hooks_path: home.join(".gemini").join("config").join("hooks.json"),
            omp_extensions_dir: home.join(".omp").join("agent").join("extensions"),
            hypersession_bin: bin,
            kitty_config_dir: Some(home.join(".config").join("kitty")),
            hypr_user_keybinds_path: Some(
                home.join(".config")
                    .join("hypr")
                    .join("UserConfigs")
                    .join("user_keybinds.lua"),
            ),
            tui_focus_shortcut: DEFAULT_TUI_FOCUS_SHORTCUT.to_string(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub hooks_path: PathBuf,
    pub omp_extension_path: PathBuf,
    pub kitty_conf_path: Option<PathBuf>,
    pub hypr_keybinds_path: Option<PathBuf>,
    pub kitty_snippets: String,
    pub compositor_snippets: String,
    pub shell_wrapper_snippet: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortcutSyncReport {
    pub kitty_conf_path: Option<PathBuf>,
    pub hypr_keybinds_path: Option<PathBuf>,
    pub kitty_reloaded: bool,
    pub hypr_reloaded: bool,
}

fn quote_command_if_needed(bin: &str) -> String {
    if bin.contains(' ') || bin.contains('\t') {
        format!("\"{}\"", bin.replace('"', "\\\""))
    } else {
        bin.to_string()
    }
}

/// Builds the dedicated `"hypersession"` hook group for `~/.gemini/config/hooks.json`.
pub fn build_hypersession_hooks_group(hypersession_bin: &str) -> Value {
    let command = format!("{} hook agy", quote_command_if_needed(hypersession_bin));
    let hook_entry = json!([{ "type": "command", "command": command, "timeout": 3 }]);
    json!({
        "SessionStart": hook_entry.clone(),
        "PreInvocation": hook_entry.clone(),
        "PreToolUse": [
            {
                "matcher": "ask_question",
                "hooks": hook_entry.clone(),
            }
        ],
        "PostToolUse": [
            {
                "matcher": "ask_question",
                "hooks": hook_entry.clone(),
            }
        ],
        "Stop": hook_entry
    })
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), InstallError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|source| InstallError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmpfile");
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(source) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(InstallError::Io {
            path: tmp_path,
            source,
        });
    }

    std::fs::rename(&tmp_path, path).map_err(|source| {
        let _ = std::fs::remove_file(&tmp_path);
        InstallError::Io {
            path: path.to_path_buf(),
            source,
        }
    })
}

/// Returns the default path to AGY's CLI settings file (`~/.gemini/antigravity-cli/settings.json`).
pub fn default_agy_settings_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| {
        h.join(".gemini")
            .join("antigravity-cli")
            .join("settings.json")
    })
}

fn normalize_workspace_path(workspace_dir: &Path) -> String {
    let canonical =
        std::fs::canonicalize(workspace_dir).unwrap_or_else(|_| workspace_dir.to_path_buf());
    let rendered = canonical.to_string_lossy();
    if rendered.len() > 1 {
        rendered.trim_end_matches('/').to_string()
    } else {
        rendered.into_owned()
    }
}

/// Idempotently and non-destructively ensures `workspace_dir` is listed in
/// `trustedWorkspaces` inside AGY's `settings.json`, preserving all other keys.
/// Returns `Ok(true)` if the file was updated, or `Ok(false)` if already trusted.
pub fn ensure_agy_workspace_trusted(
    settings_path: &Path,
    workspace_dir: &Path,
) -> Result<bool, InstallError> {
    let target_dir = normalize_workspace_path(workspace_dir);
    let mut root: Map<String, Value> = if settings_path.exists() {
        let raw = std::fs::read_to_string(settings_path).map_err(|source| InstallError::Io {
            path: settings_path.to_path_buf(),
            source,
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            Map::new()
        } else {
            let parsed: Value =
                serde_json::from_str(trimmed).map_err(|source| InstallError::InvalidJson {
                    path: settings_path.to_path_buf(),
                    source,
                })?;
            match parsed {
                Value::Object(map) => map,
                _ => return Err(InstallError::NotJsonObject(settings_path.to_path_buf())),
            }
        }
    } else {
        Map::new()
    };

    let entry = root
        .entry("trustedWorkspaces".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let arr = match entry {
        Value::Array(items) => items,
        _ => {
            *entry = Value::Array(Vec::new());
            entry.as_array_mut().expect("just set to array")
        }
    };

    let already_trusted = arr.iter().any(|v| v.as_str() == Some(target_dir.as_str()));
    if already_trusted {
        return Ok(false);
    }

    arr.push(Value::String(target_dir));

    let mut rendered = serde_json::to_string_pretty(&Value::Object(root)).map_err(|source| {
        InstallError::InvalidJson {
            path: settings_path.to_path_buf(),
            source,
        }
    })?;
    rendered.push('\n');
    atomic_write_bytes(settings_path, rendered.as_bytes())?;
    Ok(true)
}

/// Idempotently and non-destructively merges `"hypersession"` into `hooks_path`,
/// preserving `"session-bridge"`, `"session-pins"`, and any other top-level keys.
pub fn merge_agy_hooks(hooks_path: &Path, hypersession_bin: &str) -> Result<(), InstallError> {
    let mut root: Map<String, Value> = if hooks_path.exists() {
        let raw = std::fs::read_to_string(hooks_path).map_err(|source| InstallError::Io {
            path: hooks_path.to_path_buf(),
            source,
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            Map::new()
        } else {
            let parsed: Value =
                serde_json::from_str(trimmed).map_err(|source| InstallError::InvalidJson {
                    path: hooks_path.to_path_buf(),
                    source,
                })?;
            match parsed {
                Value::Object(map) => map,
                _ => return Err(InstallError::NotJsonObject(hooks_path.to_path_buf())),
            }
        }
    } else {
        Map::new()
    };

    root.insert(
        "hypersession".to_string(),
        build_hypersession_hooks_group(hypersession_bin),
    );

    let mut rendered = serde_json::to_string_pretty(&Value::Object(root)).map_err(|source| {
        InstallError::InvalidJson {
            path: hooks_path.to_path_buf(),
            source,
        }
    })?;
    rendered.push('\n');
    atomic_write_bytes(hooks_path, rendered.as_bytes())
}

/// Installs Hypersession's self-contained `omp` extension without touching sibling extensions.
pub fn install_omp_extension(extensions_dir: &Path) -> Result<PathBuf, InstallError> {
    let target = extensions_dir.join(OMP_EXTENSION_FILENAME);
    atomic_write_bytes(&target, OMP_EXTENSION_SOURCE.as_bytes())?;
    Ok(target)
}

fn escape_lua_string(input: &str) -> String {
    input.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Idempotently writes `<kitty_dir>/hypersession.conf` and ensures `<kitty_dir>/kitty.conf`
/// includes it without disturbing any existing configuration lines.
pub fn install_kitty_config(
    kitty_dir: &Path,
    hypersession_bin: &str,
    focus_shortcut: &str,
) -> Result<PathBuf, InstallError> {
    let spec = parse_shortcut(focus_shortcut).map_err(InstallError::InvalidShortcut)?;
    let bin = quote_command_if_needed(hypersession_bin);
    let chord = spec.kitty_chord();

    let conf_path = kitty_dir.join(KITTY_CONF_FILENAME);
    let conf_content = format!(
        "# Managed by hypersession (updated via `hypersession install` or TUI Settings)\nallow_remote_control yes\nmap {chord} launch --type=background {bin} ctl focus-tui\n"
    );
    let needs_write = match std::fs::read_to_string(&conf_path) {
        Ok(existing) => existing != conf_content,
        Err(_) => true,
    };
    if needs_write {
        atomic_write_bytes(&conf_path, conf_content.as_bytes())?;
    }

    let kitty_conf_path = kitty_dir.join("kitty.conf");
    if kitty_conf_path.exists() {
        let existing =
            std::fs::read_to_string(&kitty_conf_path).map_err(|source| InstallError::Io {
                path: kitty_conf_path.clone(),
                source,
            })?;
        let has_include = existing.lines().any(|line| {
            let trimmed = line.trim();
            !trimmed.starts_with('#')
                && (trimmed == "include hypersession.conf"
                    || trimmed == "include ./hypersession.conf")
        });
        if !has_include {
            let mut next = existing;
            if !next.is_empty() && !next.ends_with('\n') {
                next.push('\n');
            }
            next.push_str("\n# hypersession\ninclude hypersession.conf\n");
            atomic_write_bytes(&kitty_conf_path, next.as_bytes())?;
        }
    } else {
        atomic_write_bytes(&kitty_conf_path, b"include hypersession.conf\n")?;
    }

    Ok(conf_path)
}

/// Idempotently inserts or updates the Hypersession managed keybind block inside a
/// Hyprland Lua keybinds file (`user_keybinds.lua`). Returns `Ok(true)` if the file
/// was modified, or `Ok(false)` if unchanged or missing.
pub fn sync_hyprland_lua_keybind(
    lua_path: &Path,
    hypersession_bin: &str,
    focus_shortcut: &str,
) -> Result<bool, InstallError> {
    if !lua_path.exists() {
        return Ok(false);
    }
    let spec = parse_shortcut(focus_shortcut).map_err(InstallError::InvalidShortcut)?;
    let (mods, key) = spec.hyprland_mods_and_key();
    let bin = escape_lua_string(&quote_command_if_needed(hypersession_bin));
    let block = format!(
        "{HYPR_BEGIN_MARKER}\nbind(\"{mods}\", \"{key}\", exec_cmd(\"{bin} ctl focus-tui\"), {{ description = \"Focus Hypersession TUI\" }})\n{HYPR_END_MARKER}"
    );

    let existing = std::fs::read_to_string(lua_path).map_err(|source| InstallError::Io {
        path: lua_path.to_path_buf(),
        source,
    })?;

    let updated = if let (Some(start), Some(end_rel)) = (
        existing.find(HYPR_BEGIN_MARKER),
        existing.find(HYPR_END_MARKER),
    ) && end_rel >= start
    {
        let end = end_rel + HYPR_END_MARKER.len();
        format!("{}{}{}", &existing[..start], block, &existing[end..])
    } else {
        let mut next = existing.trim_end_matches('\n').to_string();
        if !next.is_empty() {
            next.push_str("\n\n");
        }
        next.push_str(&block);
        next.push('\n');
        next
    };

    if updated == existing {
        return Ok(false);
    }
    atomic_write_bytes(lua_path, updated.as_bytes())?;
    Ok(true)
}

/// Applies `focus_shortcut` to `~/.config/kitty/hypersession.conf` and
/// `~/.config/hypr/UserConfigs/user_keybinds.lua` (when present) and triggers
/// best-effort live reloads of Kitty and Hyprland.
pub fn apply_tui_focus_shortcut(
    focus_shortcut: &str,
    hypersession_bin: Option<&str>,
) -> Result<ShortcutSyncReport, InstallError> {
    let spec = parse_shortcut(focus_shortcut).map_err(InstallError::InvalidShortcut)?;
    let canonical = spec.canonical();
    let home = dirs::home_dir().ok_or(InstallError::NoHomeDir)?;
    let resolved_bin = hypersession_bin
        .map(str::to_string)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "hypersession".to_string());

    let mut report = ShortcutSyncReport::default();

    let kitty_dir = home.join(".config").join("kitty");
    if kitty_dir.is_dir() {
        let conf_path = install_kitty_config(&kitty_dir, &resolved_bin, &canonical)?;
        report.kitty_conf_path = Some(conf_path);
        let env_socket = std::env::var("KITTY_LISTEN_ON").ok();
        let sockets = discover_kitty_sockets_in(Path::new("/tmp"), env_socket.as_deref());
        let mut reloaded = false;
        for sock in sockets {
            if let Ok(status) = Command::new("kitty")
                .args(["@", "--to", &sock, "load-config"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                && status.success()
            {
                reloaded = true;
            }
        }
        report.kitty_reloaded = reloaded;
    }

    let hypr_lua = home
        .join(".config")
        .join("hypr")
        .join("UserConfigs")
        .join("user_keybinds.lua");
    if hypr_lua.is_file() {
        let changed = sync_hyprland_lua_keybind(&hypr_lua, &resolved_bin, &canonical)?;
        report.hypr_keybinds_path = Some(hypr_lua);
        if changed
            && std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
            && let Ok(status) = Command::new("hyprctl")
                .arg("reload")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
        {
            report.hypr_reloaded = status.success();
        }
    }

    Ok(report)
}

pub fn kitty_keybinding_snippets(hypersession_bin: &str) -> String {
    kitty_keybinding_snippets_with_shortcut(hypersession_bin, DEFAULT_TUI_FOCUS_SHORTCUT)
}

pub fn kitty_keybinding_snippets_with_shortcut(
    hypersession_bin: &str,
    focus_shortcut: &str,
) -> String {
    let bin = quote_command_if_needed(hypersession_bin);
    let chord = parse_shortcut(focus_shortcut)
        .map(|s| s.kitty_chord())
        .unwrap_or_else(|_| DEFAULT_TUI_FOCUS_SHORTCUT.to_string());
    format!(
        r#"# kitty.conf
allow_remote_control yes
listen_on unix:/tmp/kitty
map {chord} launch --type=background {bin} ctl focus-tui
map ctrl+shift+m launch --type=background {bin} ctl toggle-mute
map ctrl+shift+p launch --type=background {bin} ctl ptt-toggle
map ctrl+shift+v launch --type=background {bin} ctl toggle-voice
map ctrl+shift+o launch --type=background {bin} ctl switch-provider"#
    )
}

pub fn compositor_keybinding_snippets(hypersession_bin: &str) -> String {
    compositor_keybinding_snippets_with_shortcut(hypersession_bin, DEFAULT_TUI_FOCUS_SHORTCUT)
}

pub fn compositor_keybinding_snippets_with_shortcut(
    hypersession_bin: &str,
    focus_shortcut: &str,
) -> String {
    let bin = quote_command_if_needed(hypersession_bin);
    let spec = parse_shortcut(focus_shortcut)
        .or_else(|_| parse_shortcut(DEFAULT_TUI_FOCUS_SHORTCUT))
        .expect("default shortcut is valid");
    let (hypr_mods, hypr_key) = spec.hyprland_mods_and_key();
    let sway_chord = spec.sway_chord();
    format!(
        r#"# Hyprland (hyprland.conf)
bind = {hypr_mods}, {hypr_key}, exec, {bin} ctl focus-tui
bind = SUPER, M, exec, {bin} ctl toggle-mute
bind = SUPER, Space, exec, {bin} ctl ptt-down
bindr = SUPER, Space, exec, {bin} ctl ptt-up
bind = SUPER SHIFT, V, exec, {bin} ctl toggle-voice
bind = SUPER SHIFT, P, exec, {bin} ctl switch-provider

# Sway / i3
# bindsym {sway_chord} exec {bin} ctl focus-tui
# bindsym $mod+m exec {bin} ctl toggle-mute
# bindsym $mod+space exec {bin} ctl ptt-down
# bindsym --release $mod+space exec {bin} ctl ptt-up
# bindsym $mod+Shift+v exec {bin} ctl toggle-voice
# bindsym $mod+Shift+p exec {bin} ctl switch-provider"#
    )
}

/// Optional shell function snippet wrapping manually launched `agy` sessions
/// with `hypersession run-agent` so voluntary exits are distinguished from crashes.
pub fn agy_shell_wrapper_snippet(hypersession_bin: &str) -> String {
    let bin = quote_command_if_needed(hypersession_bin);
    format!(
        r#"# Optional shell wrapper for manually launched agy sessions (bash/zsh)
agy() {{
  {bin} run-agent --cli agy -- command agy "$@"
}}"#
    )
}

pub fn install(options: &InstallOptions) -> Result<InstallReport, InstallError> {
    merge_agy_hooks(&options.hooks_path, &options.hypersession_bin)?;
    let omp_extension_path = install_omp_extension(&options.omp_extensions_dir)?;
    let kitty_conf_path = match &options.kitty_config_dir {
        Some(dir) => Some(install_kitty_config(
            dir,
            &options.hypersession_bin,
            &options.tui_focus_shortcut,
        )?),
        None => None,
    };
    let hypr_keybinds_path = match &options.hypr_user_keybinds_path {
        Some(path) if path.exists() => {
            sync_hyprland_lua_keybind(path, &options.hypersession_bin, &options.tui_focus_shortcut)?;
            Some(path.clone())
        }
        _ => None,
    };
    Ok(InstallReport {
        hooks_path: options.hooks_path.clone(),
        omp_extension_path,
        kitty_conf_path,
        hypr_keybinds_path,
        kitty_snippets: kitty_keybinding_snippets_with_shortcut(
            &options.hypersession_bin,
            &options.tui_focus_shortcut,
        ),
        compositor_snippets: compositor_keybinding_snippets_with_shortcut(
            &options.hypersession_bin,
            &options.tui_focus_shortcut,
        ),
        shell_wrapper_snippet: agy_shell_wrapper_snippet(&options.hypersession_bin),
    })
}
