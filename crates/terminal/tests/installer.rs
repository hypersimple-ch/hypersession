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
        chrome_extension_dir: None,
        chrome_native_host_script_path: None,
        chrome_native_messaging_hosts_dir: None,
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
        chrome_extension_dir: None,
        chrome_native_host_script_path: None,
        chrome_native_messaging_hosts_dir: None,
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

#[test]
fn derive_chrome_extension_id_matches_nist_sha256_and_bundled_manifest_key() {
    use hypersession_terminal::installer::{
        CHROME_EXTENSION_MANIFEST, derive_chrome_extension_id, sha256,
    };

    // Standard FIPS 180-4 SHA-256 test vectors.
    let empty_hex: String = sha256(b"").iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        empty_hex,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    let abc_hex: String = sha256(b"abc").iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        abc_hex,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    // Independently verified via `base64 -d | sha256sum | cut -c1-32 | tr '0-9a-f' 'a-p'`.
    let manifest: Value = serde_json::from_str(CHROME_EXTENSION_MANIFEST).unwrap();
    let key = manifest["key"].as_str().expect("manifest must have key");
    let ext_id = derive_chrome_extension_id(key).unwrap();
    assert_eq!(ext_id, "lmnmjagemamgeklihjhdbkkfgolanoap");
    assert_eq!(ext_id.len(), 32);
    assert!(ext_id.chars().all(|c| ('a'..='p').contains(&c)));

    // Rejects empty and invalid base64 keys.
    assert!(derive_chrome_extension_id("").is_err());
    assert!(derive_chrome_extension_id("!!!not-base64!!!").is_err());
}

#[test]
fn install_materializes_chrome_extension_wrapper_and_native_host_manifest_idempotently() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use hypersession_terminal::installer::{
        CHROME_EXTENSION_BACKGROUND_FILENAME, CHROME_EXTENSION_MANIFEST_FILENAME,
        CHROME_NATIVE_HOST_MANIFEST_FILENAME, CHROME_NATIVE_HOST_NAME,
        CHROME_NATIVE_HOST_SCRIPT_FILENAME, derive_chrome_extension_id,
    };

    let tmp = tempfile::tempdir().unwrap();
    let opts = InstallOptions::default_for_home(
        tmp.path(),
        Some("/opt/hypersession/hypersession".to_string()),
    );

    let report1 = install(&opts).unwrap();

    let ext_dir = report1
        .chrome_extension_dir
        .as_ref()
        .expect("chrome_extension_dir should be populated");
    assert_eq!(
        ext_dir,
        &tmp.path().join(".local/share/hypersession/chrome-extension")
    );

    let manifest_path = ext_dir.join(CHROME_EXTENSION_MANIFEST_FILENAME);
    let background_path = ext_dir.join(CHROME_EXTENSION_BACKGROUND_FILENAME);
    assert!(manifest_path.is_file());
    assert!(background_path.is_file());

    // Valid MV3 manifest with strictly tabs and nativeMessaging permissions.
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    assert_eq!(manifest["manifest_version"], 3);
    assert_eq!(manifest["permissions"], json!(["tabs", "nativeMessaging"]));
    assert!(manifest.get("host_permissions").is_none());
    assert_eq!(manifest["background"]["service_worker"], "background.js");
    let derived_id = derive_chrome_extension_id(manifest["key"].as_str().unwrap()).unwrap();
    assert_eq!(derived_id, "lmnmjagemamgeklihjhdbkkfgolanoap");
    assert_eq!(
        report1.chrome_extension_id.as_deref(),
        Some(derived_id.as_str())
    );

    // background.js passes node syntax validation.
    let node_check = Command::new("node")
        .arg("--check")
        .arg(&background_path)
        .status()
        .expect("node must be available to syntax check background.js");
    assert!(node_check.success(), "background.js failed node --check");

    // isWebUrl in background.js accepts http/https case-insensitively and rejects other schemes.
    let is_web_url_script = format!(
        r#"
const fs = require("fs");
const vm = require("vm");
const code = fs.readFileSync({}, "utf8");
const sandbox = {{
  chrome: {{
    runtime: {{
      connectNative: () => ({{
        onMessage: {{ addListener: () => {{}} }},
        onDisconnect: {{ addListener: () => {{}} }},
        postMessage: () => {{}},
      }}),
      onStartup: {{ addListener: () => {{}} }},
      onInstalled: {{ addListener: () => {{}} }},
      lastError: null,
    }},
    tabs: {{
      onActivated: {{ addListener: () => {{}} }},
      onCreated: {{ addListener: () => {{}} }},
      onUpdated: {{ addListener: () => {{}} }},
    }},
  }},
  setTimeout: () => 0,
  clearTimeout: () => {{}},
}};
vm.runInNewContext(code, sandbox);
const assert = require("assert");
assert.strictEqual(sandbox.isWebUrl("http://example.com"), true);
assert.strictEqual(sandbox.isWebUrl("https://example.com"), true);
assert.strictEqual(sandbox.isWebUrl("HTTP://example.com"), true);
assert.strictEqual(sandbox.isWebUrl("HTTPS://example.com"), true);
assert.strictEqual(sandbox.isWebUrl("HtTpS://example.com/path"), true);
assert.strictEqual(sandbox.isWebUrl("chrome://extensions"), false);
assert.strictEqual(sandbox.isWebUrl("file:///etc/passwd"), false);
assert.strictEqual(sandbox.isWebUrl("javascript:alert(1)"), false);
assert.strictEqual(sandbox.isWebUrl(null), false);
"#,
        serde_json::to_string(&background_path.to_string_lossy().as_ref()).unwrap()
    );
    let node_url_check = Command::new("node")
        .args(["-e", &is_web_url_script])
        .status()
        .expect("node must be available to run isWebUrl check");
    assert!(
        node_url_check.success(),
        "background.js isWebUrl case-insensitivity check failed"
    );

    // Executable wrapper script invoking hypersession chrome-host.
    let script_path = report1
        .chrome_native_host_script_path
        .as_ref()
        .expect("chrome_native_host_script_path should be populated");
    assert_eq!(
        script_path,
        &tmp.path()
            .join(".local/share/hypersession")
            .join(CHROME_NATIVE_HOST_SCRIPT_FILENAME)
    );
    let mode = std::fs::metadata(script_path).unwrap().permissions().mode();
    assert_ne!(
        mode & 0o111,
        0,
        "wrapper script must be executable, got mode {mode:#o}"
    );
    let script_body = std::fs::read_to_string(script_path).unwrap();
    assert!(script_body.starts_with("#!/usr/bin/env sh\n"));
    assert!(script_body.contains("exec '/opt/hypersession/hypersession' chrome-host \"$@\""));

    // Chrome Native Messaging host manifest aligned with derived extension ID.
    let host_manifest_path = report1
        .chrome_native_host_manifest_path
        .as_ref()
        .expect("chrome_native_host_manifest_path should be populated");
    assert_eq!(
        host_manifest_path,
        &tmp.path()
            .join(".config/google-chrome/NativeMessagingHosts")
            .join(CHROME_NATIVE_HOST_MANIFEST_FILENAME)
    );
    let host_manifest_raw1 = std::fs::read_to_string(host_manifest_path).unwrap();
    let host_manifest: Value = serde_json::from_str(&host_manifest_raw1).unwrap();
    assert_eq!(host_manifest["name"], CHROME_NATIVE_HOST_NAME);
    assert_eq!(host_manifest["type"], "stdio");
    assert_eq!(host_manifest["path"], script_path.to_string_lossy().as_ref());
    assert_eq!(
        host_manifest["allowed_origins"],
        json!([format!("chrome-extension://{derived_id}/")])
    );

    // Second install is byte-for-byte idempotent.
    let manifest_raw1 = std::fs::read_to_string(&manifest_path).unwrap();
    let bg_raw1 = std::fs::read_to_string(&background_path).unwrap();
    let report2 = install(&opts).unwrap();
    assert_eq!(report1, report2);
    assert_eq!(std::fs::read_to_string(&manifest_path).unwrap(), manifest_raw1);
    assert_eq!(std::fs::read_to_string(&background_path).unwrap(), bg_raw1);
    assert_eq!(std::fs::read_to_string(script_path).unwrap(), script_body);
    assert_eq!(
        std::fs::read_to_string(host_manifest_path).unwrap(),
        host_manifest_raw1
    );
}
