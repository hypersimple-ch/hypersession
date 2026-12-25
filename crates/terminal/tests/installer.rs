use hypersession_terminal::{
    InstallOptions, OMP_EXTENSION_FILENAME, OMP_EXTENSION_SOURCE, install,
};
use serde_json::{Value, json};

#[test]
fn install_is_idempotent_non_destructive_and_preserves_existing_hooks_and_extensions() {
    let dir = tempfile::tempdir().unwrap();
    let hooks_path = dir.path().join(".gemini/config/hooks.json");
    let omp_ext_dir = dir.path().join(".omp/agent/extensions");
    std::fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&omp_ext_dir).unwrap();

    let original_hooks = json!({
        "session-bridge": {
            "PreToolUse": [{ "matcher": "ask_question", "hooks": [{ "type": "command", "command": "sb.py", "timeout": 3 }] }]
        },
        "session-pins": {
            "PreInvocation": [{ "hooks": [{ "type": "command", "command": "pin.py", "timeout": 3 }] }]
        },
        "custom-user-hook": {
            "Stop": [{ "hooks": [{ "type": "command", "command": "notify.sh" }] }]
        }
    });
    std::fs::write(&hooks_path, serde_json::to_string_pretty(&original_hooks).unwrap()).unwrap();

    let other_ext_path = omp_ext_dir.join("session-bridge.ts");
    std::fs::write(&other_ext_path, "// keep me intact\n").unwrap();

    let opts = InstallOptions {
        hooks_path: hooks_path.clone(),
        omp_extensions_dir: omp_ext_dir.clone(),
        hypersession_bin: "/usr/local/bin/hypersession".to_string(),
        kitty_config_dir: None,
        hypr_user_keybinds_path: None,
        tui_focus_shortcut: "super+section".to_string(),
    };

    let report1 = install(&opts).unwrap();
    let after1 = std::fs::read_to_string(&hooks_path).unwrap();
    let parsed: Value = serde_json::from_str(&after1).unwrap();

    // Existing keys preserved verbatim
    assert_eq!(parsed["session-bridge"], original_hooks["session-bridge"]);
    assert_eq!(parsed["session-pins"], original_hooks["session-pins"]);
    assert_eq!(parsed["custom-user-hook"], original_hooks["custom-user-hook"]);

    // Dedicated hypersession key added with expected events
    let hs = &parsed["hypersession"];
    assert_eq!(hs["SessionStart"][0]["type"], "command");
    assert_eq!(
        hs["SessionStart"][0]["command"],
        "/usr/local/bin/hypersession hook agy"
    );
    assert_eq!(hs["SessionStart"][0]["timeout"], 3);
    assert!(hs["SessionStart"][0].get("hooks").is_none());
    assert_eq!(hs["PreInvocation"][0]["type"], "command");
    assert_eq!(
        hs["PreInvocation"][0]["command"],
        "/usr/local/bin/hypersession hook agy"
    );
    assert_eq!(hs["PreInvocation"][0]["timeout"], 3);
    assert!(hs["PreInvocation"][0].get("hooks").is_none());
    assert_eq!(hs["PreToolUse"][0]["matcher"], "ask_question");
    assert_eq!(
        hs["PreToolUse"][0]["hooks"][0]["command"],
        "/usr/local/bin/hypersession hook agy"
    );
    assert_eq!(hs["PostToolUse"][0]["matcher"], "ask_question");
    assert_eq!(
        hs["PostToolUse"][0]["hooks"][0]["command"],
        "/usr/local/bin/hypersession hook agy"
    );
    assert_eq!(hs["Stop"][0]["type"], "command");
    assert_eq!(
        hs["Stop"][0]["command"],
        "/usr/local/bin/hypersession hook agy"
    );
    assert_eq!(hs["Stop"][0]["timeout"], 3);
    assert!(hs["Stop"][0].get("hooks").is_none());

    // Self-contained omp extension installed, sibling extension untouched
    assert_eq!(report1.omp_extension_path, omp_ext_dir.join(OMP_EXTENSION_FILENAME));
    assert_eq!(
        std::fs::read_to_string(&report1.omp_extension_path).unwrap(),
        OMP_EXTENSION_SOURCE
    );
    assert_eq!(
        std::fs::read_to_string(&other_ext_path).unwrap(),
        "// keep me intact\n"
    );

    // Snippets mention hypersession ctl actions
    assert!(report1.kitty_snippets.contains("ctl toggle-mute"));
    assert!(report1.compositor_snippets.contains("ctl ptt-down"));

    // Running install a second time is byte-for-byte idempotent
    let report2 = install(&opts).unwrap();
    let after2 = std::fs::read_to_string(&hooks_path).unwrap();
    assert_eq!(after1, after2);
    assert_eq!(report1, report2);
}

#[test]
fn ensure_agy_workspace_trusted_creates_preserves_and_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let settings_path = tmp.path().join("antigravity-cli").join("settings.json");
    let ws1 = tmp.path().join("repo-a");
    let ws2 = tmp.path().join("repo-b");
    std::fs::create_dir_all(&ws1).unwrap();
    std::fs::create_dir_all(&ws2).unwrap();

    // Creates settings.json when missing
    assert!(hypersession_terminal::ensure_agy_workspace_trusted(&settings_path, &ws1).unwrap());
    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(
        parsed["trustedWorkspaces"],
        serde_json::json!([std::fs::canonicalize(&ws1).unwrap().to_string_lossy()])
    );

    // Calling again for the same directory is a no-op
    assert!(!hypersession_terminal::ensure_agy_workspace_trusted(&settings_path, &ws1).unwrap());

    // Preserves unrelated keys when appending a new workspace
    let existing = serde_json::json!({
        "model": "Gemini Helium (Medium)",
        "orchestrator": { "planner": "Gemini Neon (Medium)" },
        "trustedWorkspaces": [std::fs::canonicalize(&ws1).unwrap().to_string_lossy()],
    });
    std::fs::write(
        &settings_path,
        serde_json::to_string_pretty(&existing).unwrap(),
    )
    .unwrap();

    assert!(hypersession_terminal::ensure_agy_workspace_trusted(&settings_path, &ws2).unwrap());
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(after["model"], "Gemini Helium (Medium)");
    assert_eq!(after["orchestrator"]["planner"], "Gemini Neon (Medium)");
    assert_eq!(
        after["trustedWorkspaces"],
        serde_json::json!([
            std::fs::canonicalize(&ws1).unwrap().to_string_lossy(),
            std::fs::canonicalize(&ws2).unwrap().to_string_lossy(),
        ])
    );
}

#[test]
fn install_kitty_config_creates_managed_conf_and_appends_include_idempotently() {
    let tmp = tempfile::tempdir().unwrap();
    let kitty_dir = tmp.path().join("kitty");
    std::fs::create_dir_all(&kitty_dir).unwrap();
    let kitty_conf = kitty_dir.join("kitty.conf");
    let original = "allow_remote_control yes\nlisten_on unix:/tmp/kitty-{kitty_pid}\n";
    std::fs::write(&kitty_conf, original).unwrap();

    let conf_path = hypersession_terminal::install_kitty_config(
        &kitty_dir,
        "/usr/local/bin/hypersession",
        "super+§",
    )
    .unwrap();
    assert_eq!(conf_path, kitty_dir.join("hypersession.conf"));
    let managed = std::fs::read_to_string(&conf_path).unwrap();
    assert!(managed.contains("map super+section launch --type=background /usr/local/bin/hypersession ctl focus-tui"));

    let after_kitty = std::fs::read_to_string(&kitty_conf).unwrap();
    assert!(after_kitty.starts_with(original));
    assert_eq!(after_kitty.matches("include hypersession.conf").count(), 1);

    // Updating the shortcut updates hypersession.conf and does not duplicate include.
    hypersession_terminal::install_kitty_config(
        &kitty_dir,
        "/usr/local/bin/hypersession",
        "alt+h",
    )
    .unwrap();
    let managed2 = std::fs::read_to_string(&conf_path).unwrap();
    assert!(managed2.contains("map alt+h launch --type=background /usr/local/bin/hypersession ctl focus-tui"));
    assert!(!managed2.contains("super+section"));
    let after_kitty2 = std::fs::read_to_string(&kitty_conf).unwrap();
    assert_eq!(after_kitty, after_kitty2);
}

#[test]
fn sync_hyprland_lua_keybind_inserts_updates_and_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("missing.lua");
    assert!(!hypersession_terminal::sync_hyprland_lua_keybind(
        &missing,
        "/usr/local/bin/hypersession",
        "super+section"
    )
    .unwrap());

    let lua_path = tmp.path().join("user_keybinds.lua");
    let original = "bind(\"ALT\", \"section\", exec_cmd(\"recover.sh\"), { description = \"recover\" })\n";
    std::fs::write(&lua_path, original).unwrap();

    assert!(hypersession_terminal::sync_hyprland_lua_keybind(
        &lua_path,
        "/usr/local/bin/hypersession",
        "super+§"
    )
    .unwrap());
    let after1 = std::fs::read_to_string(&lua_path).unwrap();
    assert!(after1.starts_with(original));
    assert!(after1.contains("bind(\"SUPER\", \"section\", exec_cmd(\"/usr/local/bin/hypersession ctl focus-tui\")"));

    // Idempotent second run.
    assert!(!hypersession_terminal::sync_hyprland_lua_keybind(
        &lua_path,
        "/usr/local/bin/hypersession",
        "super+section"
    )
    .unwrap());

    // Updating shortcut replaces managed block in place.
    assert!(hypersession_terminal::sync_hyprland_lua_keybind(
        &lua_path,
        "/usr/local/bin/hypersession",
        "SUPER + Shift + H"
    )
    .unwrap());
    let after2 = std::fs::read_to_string(&lua_path).unwrap();
    assert!(after2.starts_with(original));
    assert!(after2.contains("bind(\"SUPER SHIFT\", \"H\", exec_cmd(\"/usr/local/bin/hypersession ctl focus-tui\")"));
    assert!(!after2.contains("bind(\"SUPER\", \"section\""));
    assert_eq!(after2.matches("BEGIN HYPERSESSION MANAGED KEYBINDS").count(), 1);
}

#[test]
fn install_outputs_optional_agy_shell_wrapper_snippet() {
    let tmp = tempfile::tempdir().unwrap();
    let opts = InstallOptions {
        hooks_path: tmp.path().join("hooks.json"),
        omp_extensions_dir: tmp.path().join("omp_ext"),
        hypersession_bin: "/opt/hs/hypersession".to_string(),
        kitty_config_dir: None,
        hypr_user_keybinds_path: None,
        tui_focus_shortcut: "super+h".to_string(),
    };
    let report = install(&opts).unwrap();
    assert!(
        report.shell_wrapper_snippet.contains("agy()"),
        "expected agy() function in snippet: {}",
        report.shell_wrapper_snippet
    );
    assert!(
        report
            .shell_wrapper_snippet
            .contains("/opt/hs/hypersession run-agent --cli agy -- command agy \"$@\""),
        "expected run-agent command agy wrapping in snippet: {}",
        report.shell_wrapper_snippet
    );
}
