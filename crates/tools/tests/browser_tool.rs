use std::sync::Arc;

use hypersession_core::test_support::FakeBrowserBackend;
use hypersession_core::{AppConfig, BROWSER_LIST_MAX_TABS, BrowserTab, Store};
use hypersession_daemon::DaemonRuntime;
use hypersession_terminal::test_support::FakeAgentBackend;
use hypersession_tools::{
    GROUP_BROWSER, ToolContext, ToolRegistry, ToolTranscriptPolicy, builtin_tool_registry,
};
use serde_json::json;

fn setup() -> (
    tempfile::TempDir,
    Arc<FakeBrowserBackend>,
    Arc<DaemonRuntime>,
    ToolRegistry,
) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let cfg = AppConfig::defaults(db.clone(), sock);
    let store = Arc::new(Store::open(&db).unwrap());
    let agent_backend = Arc::new(FakeAgentBackend::default());
    let browser = Arc::new(FakeBrowserBackend::new());
    let runtime = Arc::new(DaemonRuntime::with_backends(
        &cfg,
        store,
        agent_backend,
        browser.clone(),
    ));
    let registry = builtin_tool_registry(runtime.clone());
    (dir, browser, runtime, registry)
}

#[test]
fn browser_tool_is_registered_enabled_by_default_with_expected_schema_and_policies() {
    let (_dir, _browser, _runtime, registry) = setup();
    let specs = registry.active_specs();
    assert_eq!(specs.len(), 15);

    let spec = specs
        .iter()
        .find(|s| s.name == "browser")
        .expect("browser tool spec");
    assert_eq!(spec.group, GROUP_BROWSER);
    assert_eq!(GROUP_BROWSER, "browser");
    assert_eq!(spec.parameters["type"], "object");
    assert_eq!(spec.parameters["required"], json!(["action"]));
    assert_eq!(
        spec.parameters["properties"]["action"]["enum"],
        json!(["open", "list", "focus", "close", "hide"])
    );
    assert!(spec.parameters["properties"].get("url").is_some());
    assert!(spec.parameters["properties"].get("newTab").is_some());
    assert!(spec.parameters["properties"].get("reload").is_some());
    assert!(spec.parameters["properties"].get("tabId").is_some());

    let tool = registry.get("browser").expect("browser tool");
    assert!(!tool.changes_focus(&json!({ "action": "open", "url": "https://example.com" })));
    assert!(!tool.waits_for_focus_changes());
    assert!(!tool.deduplicates_dispatch());
    assert_eq!(
        tool.transcript_policy(&json!({ "action": "open" })),
        ToolTranscriptPolicy::None
    );

    // Toggle browser group off and back on cleanly.
    registry.set_group_enabled(GROUP_BROWSER, false).unwrap();
    assert!(registry.active_specs().iter().all(|s| s.name != "browser"));
    registry.set_group_enabled(GROUP_BROWSER, true).unwrap();
    assert!(registry.active_specs().iter().any(|s| s.name == "browser"));
}

#[tokio::test]
async fn browser_tool_validates_action_url_and_tab_id() {
    let (_dir, _browser, _runtime, registry) = setup();

    // Unknown action
    let r = registry
        .execute("browser", json!({ "action": "explode" }), ToolContext::default())
        .await;
    assert_eq!(r["ok"], false);

    // open missing / empty / non-web url
    for bad in [
        json!({ "action": "open" }),
        json!({ "action": "open", "url": "   " }),
        json!({ "action": "open", "url": "file:///etc/passwd" }),
        json!({ "action": "open", "url": "chrome://settings" }),
        json!({ "action": "open", "url": "javascript:alert(1)" }),
        json!({ "action": "open", "url": "data:text/html,hi" }),
    ] {
        let r = registry.execute("browser", bad.clone(), ToolContext::default()).await;
        assert_eq!(r["ok"], false, "expected failure for {bad}");
    }

    // focus / close missing or invalid tabId
    for bad in [
        json!({ "action": "focus" }),
        json!({ "action": "focus", "tabId": "abc" }),
        json!({ "action": "close" }),
        json!({ "action": "close", "tabId": 0 }),
    ] {
        let r = registry.execute("browser", bad.clone(), ToolContext::default()).await;
        assert_eq!(r["ok"], false, "expected failure for {bad}");
    }
}

#[tokio::test]
async fn browser_tool_executes_open_reuse_new_tab_reload_list_focus_close_hide_and_logs() {
    let (_dir, browser, _runtime, registry) = setup();
    let tool = registry.get("browser").expect("browser tool");

    // open (creates tab 1)
    let r = registry
        .execute(
            "browser",
            json!({ "action": "open", "url": "https://example.com" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["reused"], false);
    assert_eq!(r["reloaded"], false);
    assert_eq!(r["tabId"], 1);
    let (ok, log) = tool.format_log(&json!({ "action": "open", "url": "https://example.com" }), &r);
    assert!(ok);
    assert_eq!(log, "browser(open): ok");

    // open same URL (reuses tab 1, optional reload)
    let r = registry
        .execute(
            "browser",
            json!({ "action": "open", "url": "https://example.com", "reload": true }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["reused"], true);
    assert_eq!(r["reloaded"], true);
    assert_eq!(r["tabId"], 1);

    // open with newTab: true (creates tab 2)
    let r = registry
        .execute(
            "browser",
            json!({ "action": "open", "url": "https://example.com", "newTab": true }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["reused"], false);
    assert_eq!(r["tabId"], 2);

    // list filters non-web, active first, caps at 25 with totalCount & truncated
    {
        let mut tabs = browser.tabs.lock().unwrap();
        tabs.push(BrowserTab {
            tab_id: 99,
            window_id: 1,
            title: "Settings".into(),
            url: "chrome://settings".into(),
            active: true,
        });
        for id in 10..=40 {
            tabs.push(BrowserTab {
                tab_id: id,
                window_id: 1,
                title: format!("Site {id}"),
                url: format!("https://s{id}.example"),
                active: false,
            });
        }
    }
    let listed = registry
        .execute("browser", json!({ "action": "list" }), ToolContext::default())
        .await;
    assert_eq!(listed["ok"], true, "{listed}");
    assert_eq!(listed["totalCount"], 33);
    assert_eq!(listed["truncated"], true);
    assert_eq!(listed["tabs"].as_array().unwrap().len(), BROWSER_LIST_MAX_TABS);
    assert_eq!(listed["tabs"][0]["tabId"], 2);
    let (ok, log) = tool.format_log(&json!({ "action": "list" }), &listed);
    assert!(ok);
    assert_eq!(log, "browser(list): ok");

    // focus
    let focused = registry
        .execute(
            "browser",
            json!({ "action": "focus", "tabId": 1 }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(focused["ok"], true, "{focused}");
    assert_eq!(focused["tabId"], 1);
    assert_eq!(focused["workspace_shown"], true);
    let (ok, log) = tool.format_log(&json!({ "action": "focus", "tabId": 1 }), &focused);
    assert!(ok);
    assert_eq!(log, "browser(focus, tab=1): ok");

    // hide
    let hidden = registry
        .execute("browser", json!({ "action": "hide" }), ToolContext::default())
        .await;
    assert_eq!(hidden["ok"], true, "{hidden}");
    assert_eq!(hidden["hidden"], true);
    let (ok, log) = tool.format_log(&json!({ "action": "hide" }), &hidden);
    assert!(ok);
    assert_eq!(log, "browser(hide): ok");

    // close
    let closed = registry
        .execute(
            "browser",
            json!({ "action": "close", "tabId": 1 }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(closed["ok"], true, "{closed}");
    assert_eq!(closed["tabId"], 1);
    let (ok, log) = tool.format_log(&json!({ "action": "close", "tabId": 1 }), &closed);
    assert!(ok);
    assert_eq!(log, "browser(close, tab=1): ok");

    // Error log formatting
    let err = registry
        .execute(
            "browser",
            json!({ "action": "focus", "tabId": 9999 }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(err["ok"], false);
    let (ok, log) = tool.format_log(&json!({ "action": "focus", "tabId": 9999 }), &err);
    assert!(!ok);
    assert!(log.starts_with("browser(focus, tab=9999): error:"), "got {log}");
}
