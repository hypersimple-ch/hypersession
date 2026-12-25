use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use hypersession_core::test_support::{FakeBrowserBackend, FakeBrowserCall, sample_agent};
use hypersession_core::{
    AgentCli, AgentStatus, AppConfig, BrowserError, BrowserHideResult, BrowserOpenRequest,
    DispatchMode, Store,
};
use hypersession_daemon::{CreateAgentParams, DaemonRuntime, RestoreAgentParams};
use hypersession_terminal::test_support::FakeAgentBackend;

fn init_git_repo(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    let run = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(path)
            .status()
            .unwrap();
        assert!(st.success(), "git {:?} failed", args);
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    std::fs::write(path.join("README.md"), "# demo\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "init"]);
}

fn setup_runtime_with_browser() -> (
    tempfile::TempDir,
    Arc<Store>,
    Arc<FakeAgentBackend>,
    Arc<FakeBrowserBackend>,
    Arc<DaemonRuntime>,
) {
    let dir = tempfile::tempdir().unwrap();
    let projects = dir.path().join("projects");
    let repo = projects.join("alpha");
    init_git_repo(&repo);

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut cfg = AppConfig::defaults(db.clone(), sock);
    cfg.project_roots = vec![projects];

    let store = Arc::new(Store::open(&db).unwrap());
    let agent_backend = Arc::new(FakeAgentBackend::default().with_kitty_spawn());
    let browser_backend = Arc::new(FakeBrowserBackend::new());
    let runtime = Arc::new(DaemonRuntime::with_backends(
        &cfg,
        store.clone(),
        agent_backend.clone(),
        browser_backend.clone(),
    ));
    (dir, store, agent_backend, browser_backend, runtime)
}

#[tokio::test]
async fn default_runtime_uses_noop_browser_backend() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let cfg = AppConfig::defaults(db.clone(), sock);
    let store = Arc::new(Store::open(&db).unwrap());
    let agent_backend = Arc::new(FakeAgentBackend::default());
    let runtime = DaemonRuntime::with_backend(&cfg, store, agent_backend);

    let hide = runtime.browser_hide().await.unwrap();
    assert_eq!(
        hide,
        BrowserHideResult {
            hidden: false,
            compositor_active: false,
        }
    );
    assert!(matches!(
        runtime.browser_list_tabs().await,
        Err(BrowserError::NotConnected(_))
    ));
}

#[tokio::test]
async fn daemon_browser_facade_delegates_all_operations() {
    let (_dir, _store, _agent_backend, browser, runtime) = setup_runtime_with_browser();

    let opened = runtime
        .browser_open_url(&BrowserOpenRequest {
            url: "https://example.com".into(),
            new_tab: false,
            reload: false,
        })
        .await
        .unwrap();
    assert!(!opened.reused);
    assert_eq!(opened.tab_id, Some(1));

    let listed = runtime.browser_list_tabs().await.unwrap();
    assert_eq!(listed.total_count, 1);
    assert_eq!(listed.tabs[0].url, "https://example.com");

    let focused = runtime.browser_focus_tab(1).await.unwrap();
    assert_eq!(focused.tab_id, 1);
    assert!(focused.workspace_shown);

    let hidden = runtime.browser_hide().await.unwrap();
    assert!(hidden.hidden);
    assert!(hidden.compositor_active);

    let closed = runtime.browser_close_tab(1).await.unwrap();
    assert_eq!(closed.tab_id, 1);
    assert!(runtime.browser_list_tabs().await.unwrap().tabs.is_empty());

    assert!(
        browser
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, FakeBrowserCall::Hide))
    );
}

#[tokio::test]
async fn switch_focus_hides_browser_best_effort_and_present_agent_visual_does_not() {
    let (dir, store, agent_backend, browser, runtime) = setup_runtime_with_browser();
    let repo = dir.path().join("projects/alpha");

    let mut a1 = sample_agent("a1", AgentCli::Omp, 1001);
    a1.repo_path = repo.clone();
    let mut a2 = sample_agent("a2", AgentCli::Omp, 1002);
    a2.repo_path = repo;
    store.upsert_agent(&a1).unwrap();
    store.upsert_agent(&a2).unwrap();

    // Inject hide failure: switch_focus must still succeed and shift Focus.
    *browser.hide_error.lock().unwrap() = Some(BrowserError::Compositor("hyprctl failed".into()));
    runtime.switch_focus("a1").await.unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("a1"));
    assert_eq!(browser.hide_call_count(), 1);
    assert_eq!(agent_backend.presented_agent_ids.lock().unwrap().len(), 1);

    // present_agent_visual must NOT call browser.hide().
    *browser.hide_error.lock().unwrap() = None;
    runtime.present_agent_visual("a2").await.unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("a1"));
    assert_eq!(browser.hide_call_count(), 1);
    assert_eq!(agent_backend.presented_agent_ids.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn create_restore_and_auto_focus_hide_browser_only_when_focus_shifts() {
    let (_dir, store, _agent_backend, browser, runtime) = setup_runtime_with_browser();

    // create_agent with focus: false must NOT hide.
    let c_no_focus = runtime
        .create_agent_detailed(CreateAgentParams {
            project: "alpha".into(),
            cli: Some(AgentCli::Omp),
            model: None,
            name: None,
            prompt: None,
            use_worktree: Some(false),
            branch_name: None,
            base_branch: None,
            focus: false,
        })
        .await
        .unwrap();
    assert_eq!(browser.hide_call_count(), 0);

    // create_agent with focus: true MUST hide.
    let c_focus = runtime
        .create_agent_detailed(CreateAgentParams {
            project: "alpha".into(),
            cli: Some(AgentCli::Omp),
            model: None,
            name: None,
            prompt: None,
            use_worktree: Some(false),
            branch_name: None,
            base_branch: None,
            focus: true,
        })
        .await
        .unwrap();
    assert_eq!(browser.hide_call_count(), 1);
    assert_eq!(
        store.get_focus().unwrap().as_deref(),
        Some(c_focus.agent.id.as_str())
    );

    // Mark first agent Interrupted, restore with focus: false -> no hide.
    let mut interrupted = store.get_agent(&c_no_focus.agent.id).unwrap().unwrap();
    interrupted.status = AgentStatus::Interrupted;
    interrupted.previous_status = Some(AgentStatus::Idle);
    store.upsert_agent(&interrupted).unwrap();

    runtime
        .restore_agent(RestoreAgentParams {
            agent: Some(interrupted.id.clone()),
            resume_turn: None,
            prompt: None,
            focus: false,
        })
        .await
        .unwrap();
    assert_eq!(browser.hide_call_count(), 1);

    // Mark interrupted again, restore with focus: true -> MUST hide.
    interrupted.status = AgentStatus::Interrupted;
    store.upsert_agent(&interrupted).unwrap();
    runtime
        .restore_agent(RestoreAgentParams {
            agent: Some(interrupted.id.clone()),
            resume_turn: None,
            prompt: None,
            focus: true,
        })
        .await
        .unwrap();
    assert_eq!(browser.hide_call_count(), 2);

    // Implicit dispatch (agent_id: None) -> no hide.
    runtime
        .dispatch_to_agent(None, "hello", DispatchMode::Steer)
        .await
        .unwrap();
    assert_eq!(browser.hide_call_count(), 2);

    // Explicit dispatch to already focused agent -> no hide.
    runtime
        .dispatch_to_agent(Some(&interrupted.id), "still me", DispatchMode::Steer)
        .await
        .unwrap();
    assert_eq!(browser.hide_call_count(), 2);

    // Explicit dispatch to DIFFERENT agent -> auto_focus_if_explicit shifts Focus & MUST hide.
    runtime
        .dispatch_to_agent(Some(&c_focus.agent.id), "switch to you", DispatchMode::Steer)
        .await
        .unwrap();
    assert_eq!(browser.hide_call_count(), 3);
    assert_eq!(
        store.get_focus().unwrap().as_deref(),
        Some(c_focus.agent.id.as_str())
    );
}
