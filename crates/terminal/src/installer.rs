use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use thiserror::Error;

pub const OMP_EXTENSION_FILENAME: &str = "hypersession-bridge.ts";
pub const OMP_EXTENSION_SOURCE: &str = include_str!("../assets/hypersession-bridge.ts");

#[derive(Debug, Error)]
pub enum InstallError {
    #[error("failed to resolve home directory")]
    NoHomeDir,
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
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub hooks_path: PathBuf,
    pub omp_extension_path: PathBuf,
    pub kitty_snippets: String,
    pub compositor_snippets: String,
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
        "Stop": [
            {
                "hooks": hook_entry,
            }
        ]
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

pub fn kitty_keybinding_snippets(hypersession_bin: &str) -> String {
    let bin = quote_command_if_needed(hypersession_bin);
    format!(
        r#"# kitty.conf
allow_remote_control yes
listen_on unix:/tmp/kitty
map ctrl+shift+m launch --type=background {bin} ctl toggle-mute
map ctrl+shift+p launch --type=background {bin} ctl ptt-toggle
map ctrl+shift+v launch --type=background {bin} ctl toggle-voice
map ctrl+shift+o launch --type=background {bin} ctl switch-provider"#
    )
}

pub fn compositor_keybinding_snippets(hypersession_bin: &str) -> String {
    let bin = quote_command_if_needed(hypersession_bin);
    format!(
        r#"# Hyprland (hyprland.conf)
bind = SUPER, M, exec, {bin} ctl toggle-mute
bind = SUPER, Space, exec, {bin} ctl ptt-down
bindr = SUPER, Space, exec, {bin} ctl ptt-up
bind = SUPER SHIFT, V, exec, {bin} ctl toggle-voice
bind = SUPER SHIFT, P, exec, {bin} ctl switch-provider

# Sway / i3
# bindsym $mod+m exec {bin} ctl toggle-mute
# bindsym $mod+space exec {bin} ctl ptt-down
# bindsym --release $mod+space exec {bin} ctl ptt-up
# bindsym $mod+Shift+v exec {bin} ctl toggle-voice
# bindsym $mod+Shift+p exec {bin} ctl switch-provider"#
    )
}

pub fn install(options: &InstallOptions) -> Result<InstallReport, InstallError> {
    merge_agy_hooks(&options.hooks_path, &options.hypersession_bin)?;
    let omp_extension_path = install_omp_extension(&options.omp_extensions_dir)?;
    Ok(InstallReport {
        hooks_path: options.hooks_path.clone(),
        omp_extension_path,
        kitty_snippets: kitty_keybinding_snippets(&options.hypersession_bin),
        compositor_snippets: compositor_keybinding_snippets(&options.hypersession_bin),
    })
}
