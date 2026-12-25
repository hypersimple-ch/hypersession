#[path = "support/mod.rs"]
mod support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, PendingQuestion, QuestionOption, Store, AgentCli,
    AgentStatus,
};
use hypersession_daemon::{CreateAgentParams, DaemonRuntime, RestoreAgentParams};
use support::FakeAgentBackend;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git command failed");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn init_real_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test User"]);
    std::fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
    git(dir, &["add", "main.rs"]);
    git(dir, &["commit", "-m", "init"]);
}

fn make_runtime(
    root: &Path,
    project_roots: Vec<PathBuf>,
    backend: Arc<FakeAgentBackend>,
) -> (Arc<DaemonRuntime>, Arc<Store>) {
    let db = root.join("daemon.db");
    let sock = root.join("daemon.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        project_roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(","),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend));
    (runtime, store)
}

#[tokio::test]
async fn list_projects_and_models_combine_live_backend_and_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    init_real_repo(&projects_root.join("alpha-api"));
    init_real_repo(&projects_root.join("beta-web"));
    init_real_repo(&projects_root.join("node_modules").join("ignored-pkg"));

    let backend = Arc::new(FakeAgentBackend::default());
    *backend.models.lock().unwrap() = vec![
        "live-provider/custom-live-model".to_string(),
        "anthropic/claude-sonnet-5-5".to_string(),
    ];
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], backend);

    let now = "2026-12-24T00:00:00Z".to_string();
    store
        .upsert_agent(&hypersession_core::Agent {
            id: "omp-live".into(),
            cli: AgentCli::Omp,
            name: "Live OMP".into(),
            adopted: true,
            pid: 5100,
            proc_start_time: None,
            kitty_socket: None,
            kitty_window_id: None,
            session_id: None,
            session_name: None,
            transcript_path: None,
            repo_path: tmp.path().join("projects/alpha-api"),
            worktree_path: None,
            branch_name: None,
            model: None,
            status: AgentStatus::Running,
            previous_status: None,
            last_summary: None,
            needs_from_user: None,
            pending_question: None,
            last_turn_source: None,
            last_cursor: None,
            created_at: now.clone(),
            updated_at: now,
        })
        .unwrap();

    let all = runtime.list_projects(None).unwrap();
    let names: Vec<&str> = all.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["alpha-api", "beta-web"]);

    let filtered = runtime.list_projects(Some("beta")).unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].name, "beta-web");

    let live_models = runtime.list_models(Some("custom-live")).await;
    assert_eq!(live_models, vec!["live-provider/custom-live-model"]);

    let gemini_models = runtime.list_models(Some("gemini")).await;
    assert!(!gemini_models.is_empty());
    assert!(gemini_models.iter().all(|m| m.to_lowercase().contains("gemini")));
}

#[tokio::test]
async fn create_diff_and_archive_agents_with_automatic_worktree_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let repo = projects_root.join("my-app");
    init_real_repo(&repo);
    let canonical_repo = std::fs::canonicalize(&repo).unwrap();

    let backend = Arc::new(FakeAgentBackend::default().with_kitty_spawn());
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], backend.clone());

    // First agent spawns directly in the clean unoccupied main checkout on a new branch.
    let w1 = runtime
        .create_agent(CreateAgentParams {
            project: "my-app".into(),
            cli: Some(AgentCli::Agy),
            name: Some("Primary".into()),
            model: Some("gemini-4-neon-high".into()),
            prompt: Some("inspect repo".into()),
            use_worktree: None,
            branch_name: None,
            base_branch: None,
            focus: true,
        })
        .await
        .unwrap();
    assert_eq!(w1.repo_path, canonical_repo);
    assert!(w1.worktree_path.is_none());
    assert!(w1.branch_name.is_some());
    assert_eq!(w1.kitty_window_id, Some(100));
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1.id.as_str()));
    assert_eq!(
        *backend.presented_agent_ids.lock().unwrap(),
        vec![w1.id.clone()]
    );

    // Check spawn request passed model & prompt for agy.
    {
        let spawned = backend.spawned.lock().unwrap();
        assert_eq!(spawned.len(), 1);
        assert_eq!(spawned[0].cwd, canonical_repo);
        assert_eq!(spawned[0].cli, AgentCli::Agy);
        assert_eq!(spawned[0].model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(spawned[0].prompt.as_deref(), Some("inspect repo"));
        assert_eq!(spawned[0].name.as_deref(), Some("Primary"));
    }

    // Second agent on same repo creates a new sibling slot my-app-1.
    let w2 = runtime
        .create_agent(CreateAgentParams {
            project: "my-app".into(),
            cli: Some(AgentCli::Omp),
            name: Some("Auth Fix".into()),
            model: Some("claude-sonnet-5-5".into()),
            prompt: Some("fix login".into()),
            use_worktree: None,
            branch_name: None,
            base_branch: None,
            focus: false,
        })
        .await
        .unwrap();
    let wt2 = w2.worktree_path.clone().expect("expected sibling worktree");
    let br2 = w2.branch_name.clone().expect("expected branch name");
    assert!(wt2.exists());
    assert_eq!(wt2, canonical_repo.parent().unwrap().join("my-app-1"));
    assert!(br2.contains("auth-fix"));
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1.id.as_str()));

    {
        let spawned = backend.spawned.lock().unwrap();
        assert_eq!(spawned.len(), 2);
        assert_eq!(spawned[1].cwd, wt2);
        assert_eq!(spawned[1].cli, AgentCli::Omp);
        assert_eq!(spawned[1].model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(spawned[1].prompt.as_deref(), Some("fix login"));
    }

    // Make uncommitted changes in w2 worktree and check truncated diff.
    std::fs::write(wt2.join("main.rs"), format!("fn main() {{ /* {} */ }}\n", "a".repeat(2000))).unwrap();
    std::fs::write(wt2.join("new_file.txt"), "draft\n").unwrap();
    let diff = runtime.get_agent_diff(&w2.id, 300).unwrap();
    assert!(diff.contains("main.rs"));
    assert!(diff.contains("new_file.txt"));
    assert!(diff.len() <= 300);
    assert!(diff.contains("truncated"));

    // Focus w2, queue attention, then archive w2 normally:
    // worktree MUST be retained on disk in the pool and branch preserved untouched.
    runtime.switch_focus(&w2.id).await.unwrap();
    store
        .upsert_attention(&hypersession_core::AttentionItem {
            id: "att-w2".into(),
            agent_id: w2.id.clone(),
            agent_name: w2.name.clone(),
            reason: hypersession_core::AttentionReason::Completed,
            summary: "Done".into(),
            needs_from_user: None,
            created_at: "2026-12-24T00:00:00Z".into(),
            updated_at: "2026-12-24T00:00:00Z".into(),
        })
        .unwrap();

    runtime.archive_agent(&w2.id, false).await.unwrap();
    assert!(wt2.exists(), "worktree must be retained on normal archive");
    assert_eq!(
        store.get_agent(&w2.id).unwrap().unwrap().status,
        AgentStatus::Archived
    );
    assert!(
        backend.closed_agent_ids.lock().unwrap().contains(&w2.id),
        "archive_agent must ask backend to close the underlying surface"
    );
    assert!(store.list_attention().unwrap().is_empty());
    assert_eq!(store.get_focus().unwrap(), None);
    assert!(git(&canonical_repo, &["branch", "--list", &br2]).contains(&br2));
    assert!(!canonical_repo.join("new_file.txt").exists());

    // Third agent with explicit branch sees dirty retained my-app-1 and creates my-app-2.
    let w3 = runtime
        .create_agent(CreateAgentParams {
            project: "my-app".into(),
            cli: Some(AgentCli::Omp),
            name: Some("Clean Task".into()),
            model: None,
            prompt: None,
            use_worktree: Some(true),
            branch_name: Some("feat/clean-task".into()),
            base_branch: None,
            focus: false,
        })
        .await
        .unwrap();
    let wt3 = w3.worktree_path.clone().unwrap();
    assert_eq!(wt3, canonical_repo.parent().unwrap().join("my-app-2"));
    std::fs::write(wt3.join("clean_only.txt"), "branch commit\n").unwrap();
    git(&wt3, &["add", "clean_only.txt"]);
    git(&wt3, &["commit", "-m", "clean task commit"]);

    // Archiving w3 retains wt3 on disk and preserves its branch without auto-merging.
    runtime.archive_agent(&w3.id, false).await.unwrap();
    assert!(wt3.exists(), "worktree must be retained on normal archive");
    assert_eq!(
        store.get_agent(&w3.id).unwrap().unwrap().status,
        AgentStatus::Archived
    );
    assert!(git(&canonical_repo, &["branch", "--list", "feat/clean-task"]).contains("feat/clean-task"));
    assert!(!canonical_repo.join("clean_only.txt").exists());
}

#[tokio::test]
async fn list_projects_excludes_linked_worktrees_and_create_agent_resolves_logical_name() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let project_parent = projects_root.join("hypersession");
    let main_repo = project_parent.join("hypersession-main");
    let linked_wt_1 = project_parent.join("hypersession-1");
    let linked_wt_2 = project_parent.join("hypersession-wt-old");
    init_real_repo(&main_repo);
    let canonical_main = std::fs::canonicalize(&main_repo).unwrap();

    git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "agent/existing-1",
            &linked_wt_1.to_string_lossy(),
        ],
    );
    git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "agent/existing-2",
            &linked_wt_2.to_string_lossy(),
        ],
    );

    let backend = Arc::new(FakeAgentBackend::default().with_kitty_spawn());
    let (runtime, _store) = make_runtime(tmp.path(), vec![projects_root], backend);

    let listed = runtime.list_projects(None).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "hypersession");
    assert_eq!(listed[0].path, canonical_main);
    assert!(listed[0].is_git_repo);

    let filtered = runtime.list_projects(Some("hyper")).unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].name, "hypersession");

    let agent = runtime
        .create_agent(CreateAgentParams {
            project: "hypersession".into(),
            cli: Some(AgentCli::Omp),
            name: Some("SlotCheck".into()),
            model: None,
            prompt: None,
            use_worktree: Some(false),
            branch_name: None,
            base_branch: None,
            focus: false,
        })
        .await
        .unwrap();
    assert_eq!(agent.repo_path, canonical_main);
    assert!(agent.worktree_path.is_none());
}

#[tokio::test]
async fn worktree_pool_reuses_siblings_guards_dirty_and_occupied_and_retains_on_reconcile_and_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let proj_parent = projects_root.join("demo");
    let main_repo = proj_parent.join("demo-main");
    init_real_repo(&main_repo);
    let canonical_main = std::fs::canonicalize(&main_repo).unwrap();
    let canonical_parent = std::fs::canonicalize(&proj_parent).unwrap();

    // Add a feature commit on a separate branch for explicit baseBranch verification.
    git(&main_repo, &["checkout", "-b", "feat/base"]);
    std::fs::write(main_repo.join("base.txt"), "from feat/base\n").unwrap();
    git(&main_repo, &["add", "base.txt"]);
    git(&main_repo, &["commit", "-m", "feat base"]);
    git(&main_repo, &["checkout", "main"]);

    // External worktree outside parent dir (must be ignored by pool).
    let ext_wt = tmp.path().join(".paseo").join("worktrees").join("demo-ext");
    std::fs::create_dir_all(ext_wt.parent().unwrap()).unwrap();
    git(
        &main_repo,
        &["worktree", "add", "-b", "agent/ext", &ext_wt.to_string_lossy()],
    );

    // One dirty sibling worktree (staged change) and one clean sibling worktree.
    let wt_dirty = proj_parent.join("demo-1");
    let wt_clean = proj_parent.join("demo-2");
    git(
        &main_repo,
        &["worktree", "add", "-b", "agent/old-1", &wt_dirty.to_string_lossy()],
    );
    std::fs::write(wt_dirty.join("staged.txt"), "staged\n").unwrap();
    git(&wt_dirty, &["add", "staged.txt"]);

    git(
        &main_repo,
        &["worktree", "add", "-b", "agent/old-2", &wt_clean.to_string_lossy()],
    );
    let canonical_clean = std::fs::canonicalize(&wt_clean).unwrap();

    let backend = Arc::new(FakeAgentBackend::default().with_kitty_spawn());
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], backend.clone());

    // 1. First agent skips dirty demo-1 and external .paseo, picks clean sibling demo-2,
    //    and branches from explicit baseBranch feat/base.
    let w1 = runtime
        .create_agent(CreateAgentParams {
            project: "demo".into(),
            cli: Some(AgentCli::Omp),
            name: Some("First".into()),
            base_branch: Some("feat/base".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w1.worktree_path, Some(canonical_clean.clone()));
    assert!(canonical_clean.join("base.txt").exists());

    // 2. Second agent skips dirty demo-1 and occupied demo-2, falls back to clean main checkout.
    let w2 = runtime
        .create_agent(CreateAgentParams {
            project: "demo".into(),
            cli: Some(AgentCli::Omp),
            name: Some("Second".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w2.worktree_path, None);
    assert_eq!(w2.repo_path, canonical_main);
    assert!(!canonical_main.join("base.txt").exists());

    // 3. Third agent creates new sibling slot demo-3 (demo-1 dirty, demo-2 and main occupied, .paseo ignored).
    let w3 = runtime
        .create_agent(CreateAgentParams {
            project: "demo".into(),
            cli: Some(AgentCli::Omp),
            name: Some("Third".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    let expected_slot3 = canonical_parent.join("demo-3");
    assert_eq!(w3.worktree_path, Some(expected_slot3.clone()));
    assert!(expected_slot3.exists());

    // 4. Reconciliation interrupts unexpectedly exited agent w3 (reported dead by backend),
    //    keeping demo-3 reserved on disk in the pool until explicitly archived.
    backend.dead_agent_ids.lock().unwrap().push(w3.id.clone());
    let report = runtime.reconcile_agents().await.unwrap();
    assert!(report.interrupted.contains(&w3.id));
    assert!(report.archived.is_empty());
    let w3_after = store.get_agent(&w3.id).unwrap().unwrap();
    assert_eq!(w3_after.status, AgentStatus::Interrupted);
    assert_eq!(w3_after.previous_status, Some(AgentStatus::Idle));
    assert!(expected_slot3.exists());

    // Archiving w3 explicitly releases demo-3 back to the pool and removes its attention entry.
    runtime.archive_agent(&w3.id, false).await.unwrap();
    assert_eq!(
        store.get_agent(&w3.id).unwrap().unwrap().status,
        AgentStatus::Archived
    );
    assert!(
        !store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == w3.id)
    );
    assert!(expected_slot3.exists());

    // 5. Archiving w1 normally also retains demo-2 on disk, allowing reuse.
    runtime.archive_agent(&w1.id, false).await.unwrap();
    assert!(canonical_clean.exists());
    let w4 = runtime
        .create_agent(CreateAgentParams {
            project: "demo".into(),
            cli: Some(AgentCli::Omp),
            name: Some("Reuse".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        w4.worktree_path == Some(canonical_clean) || w4.worktree_path == Some(expected_slot3),
        "expected w4 to reuse a retained sibling worktree, got {:?}",
        w4.worktree_path
    );
}

#[tokio::test]
async fn create_agent_auto_names_fictional_characters_uses_agent_branch_and_collision_suffix() {
    use hypersession_daemon::DEFAULT_AGENT_NAMES;
    use hypersession_terminal::slugify_branch_name;

    // Verify all newly added names are included.
    for added in [
        "Scooby", "Dumbo", "Bambi", "Tigrou", "Riri", "Fifi", "Loulou", "Scrat", "Sid", "Pingu",
    ] {
        assert!(
            DEFAULT_AGENT_NAMES.contains(&added),
            "missing expected name {added}"
        );
    }

    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let repo = projects_root.join("alpha");
    init_real_repo(&repo);
    let canonical_repo = std::fs::canonicalize(&repo).unwrap();

    // Pre-create agent/<slug> for every default name so the first auto-named agent hits a git branch collision.
    for name in DEFAULT_AGENT_NAMES {
        git(
            &canonical_repo,
            &["branch", &format!("agent/{}", slugify_branch_name(name))],
        );
    }

    let backend = Arc::new(FakeAgentBackend::default().with_kitty_spawn());
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], backend.clone());

    // First auto-named agent gets a name from DEFAULT_AGENT_NAMES and a disambiguated branch suffix.
    let c1 = runtime
        .create_agent_detailed(CreateAgentParams {
            project: "alpha".into(),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        DEFAULT_AGENT_NAMES.contains(&c1.agent.name.as_str()),
        "unexpected name {}",
        c1.agent.name
    );
    assert_eq!(c1.base_branch, "main");
    let slug1 = slugify_branch_name(&c1.agent.name);
    let prefix1 = format!("agent/{slug1}-");
    let b1 = c1.agent.branch_name.as_deref().unwrap();
    assert!(
        b1.starts_with(&prefix1) && b1.len() > prefix1.len(),
        "expected collision suffix on {b1} for {slug1}"
    );

    // Second auto-named agent gets a different unused name from DEFAULT_AGENT_NAMES.
    let c2 = runtime
        .create_agent_detailed(CreateAgentParams {
            project: "alpha".into(),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        DEFAULT_AGENT_NAMES.contains(&c2.agent.name.as_str()),
        "unexpected name {}",
        c2.agent.name
    );
    assert_ne!(
        c2.agent.name.to_lowercase(),
        c1.agent.name.to_lowercase()
    );
    assert_eq!(c2.base_branch, "main");

    // Case-insensitive collision check: an active agent named "JACK" is never picked again.
    let mut manual = c2.agent.clone();
    manual.id = "manual-jack".into();
    manual.name = "JACK".into();
    manual.pid = 7777;
    manual.kitty_window_id = Some(999);
    manual.worktree_path = Some(tmp.path().join("fake-jack"));
    store.upsert_agent(&manual).unwrap();

    let c3 = runtime
        .create_agent_detailed(CreateAgentParams {
            project: "alpha".into(),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        DEFAULT_AGENT_NAMES.contains(&c3.agent.name.as_str()),
        "unexpected name {}",
        c3.agent.name
    );
    assert_ne!(c3.agent.name.to_lowercase(), "jack");
    assert_ne!(
        c3.agent.name.to_lowercase(),
        c1.agent.name.to_lowercase()
    );
    assert_ne!(
        c3.agent.name.to_lowercase(),
        c2.agent.name.to_lowercase()
    );

    // Explicit name overrides auto-naming and uses agent/<slug>.
    let c4 = runtime
        .create_agent_detailed(CreateAgentParams {
            project: "alpha".into(),
            name: Some("Custom Bot".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(c4.agent.name, "Custom Bot");
    assert_eq!(c4.agent.branch_name.as_deref(), Some("agent/custom-bot"));

    // Backend spawn requests receive the resolved agent names.
    let spawned = backend.spawned.lock().unwrap();
    assert_eq!(spawned[0].name.as_deref(), Some(c1.agent.name.as_str()));
    assert_eq!(spawned[1].name.as_deref(), Some(c2.agent.name.as_str()));
    assert_eq!(spawned[2].name.as_deref(), Some(c3.agent.name.as_str()));
    assert_eq!(spawned[3].name.as_deref(), Some("Custom Bot"));
}

#[tokio::test]
async fn create_agent_reads_default_cli_and_model_live_from_sqlite() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let repo = projects_root.join("beta");
    init_real_repo(&repo);

    let backend = Arc::new(FakeAgentBackend::default().with_kitty_spawn());
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root.clone()], backend.clone());

    // Configure initial SQLite defaults: agy + gemini-4-neon-high.
    let mut cfg = AppConfig::defaults(tmp.path().join("daemon.db"), tmp.path().join("daemon.sock"));
    cfg.project_roots = vec![projects_root];
    cfg.default_agent_cli = AgentCli::Agy;
    cfg.default_agent_model = Some("gemini-4-neon-high".into());
    store.save_settings(&cfg).unwrap();

    let w1 = runtime
        .create_agent(CreateAgentParams {
            project: "beta".into(),
            cli: None,
            model: None,
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w1.cli, AgentCli::Agy);
    assert_eq!(w1.model.as_deref(), Some("gemini-4-neon-high"));
    {
        let spawned = backend.spawned.lock().unwrap();
        assert_eq!(spawned[0].cli, AgentCli::Agy);
        assert_eq!(spawned[0].model.as_deref(), Some("gemini-4-neon-high"));
    }

    // Update defaults live in SQLite without recreating DaemonRuntime.
    cfg.default_agent_cli = AgentCli::Omp;
    cfg.default_agent_model = Some("anthropic/claude-opus-5-5".into());
    store.save_settings(&cfg).unwrap();

    let w2 = runtime
        .create_agent(CreateAgentParams {
            project: "beta".into(),
            cli: None,
            model: None,
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w2.cli, AgentCli::Omp);
    assert_eq!(w2.model.as_deref(), Some("anthropic/claude-opus-5-5"));
    {
        let spawned = backend.spawned.lock().unwrap();
        assert_eq!(spawned[1].cli, AgentCli::Omp);
        assert_eq!(spawned[1].model.as_deref(), Some("anthropic/claude-opus-5-5"));
    }
}

#[tokio::test]
async fn create_agent_auto_name_falls_back_to_numeric_suffix_when_list_exhausted() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let repo = projects_root.join("gamma");
    init_real_repo(&repo);

    let backend = Arc::new(FakeAgentBackend::default().with_kitty_spawn());
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], backend);

    // Mark every curated default name as occupied by an active non-archived agent.
    let now = "2026-12-24T00:00:00Z".to_string();
    for (idx, name) in hypersession_daemon::DEFAULT_AGENT_NAMES.iter().enumerate() {
        store
            .upsert_agent(&hypersession_core::Agent {
                id: format!("occ-{idx}"),
                cli: AgentCli::Omp,
                name: name.to_lowercase(),
                adopted: false,
                pid: 8000 + idx as u32,
                proc_start_time: None,
                kitty_socket: Some("unix:/tmp/kitty-test".into()),
                kitty_window_id: Some(800 + idx as u64),
                session_id: None,
                session_name: None,
                transcript_path: None,
                repo_path: repo.clone(),
                worktree_path: Some(tmp.path().join(format!("fake-wt-{idx}"))),
                branch_name: Some(format!("agent/occ-{idx}")),
                model: None,
                status: AgentStatus::Idle,
                previous_status: None,
                last_summary: None,
                needs_from_user: None,
                pending_question: None,
                last_turn_source: None,
                last_cursor: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .unwrap();
    }

    let w = runtime
        .create_agent(CreateAgentParams {
            project: "gamma".into(),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        w.name.ends_with("-2"),
        "expected numeric suffix -2, got {}",
        w.name
    );
    let expected_branch = format!(
        "agent/{}",
        hypersession_terminal::slugify_branch_name(&w.name)
    );
    assert_eq!(w.branch_name.as_deref(), Some(expected_branch.as_str()));
}

#[tokio::test]
async fn create_agent_auto_name_avoids_recently_archived_names() {
    use hypersession_daemon::DEFAULT_AGENT_NAMES;

    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let repo = projects_root.join("delta");
    init_real_repo(&repo);

    let backend = Arc::new(FakeAgentBackend::default().with_kitty_spawn());
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], backend);

    // Archive every name except the last one; the new agent must pick the never-archived name.
    let last_name = *DEFAULT_AGENT_NAMES.last().unwrap();
    for (idx, name) in DEFAULT_AGENT_NAMES
        .iter()
        .take(DEFAULT_AGENT_NAMES.len() - 1)
        .enumerate()
    {
        let ts = format!("2026-12-24T00:{:02}:00Z", idx);
        store
            .upsert_agent(&hypersession_core::Agent {
                id: format!("arch-{idx}"),
                cli: AgentCli::Omp,
                name: (*name).to_string(),
                adopted: false,
                pid: 9000 + idx as u32,
                proc_start_time: None,
                kitty_socket: Some("unix:/tmp/kitty-test".into()),
                kitty_window_id: Some(900 + idx as u64),
                session_id: None,
                session_name: None,
                transcript_path: None,
                repo_path: repo.clone(),
                worktree_path: None,
                branch_name: None,
                model: None,
                status: AgentStatus::Archived,
                previous_status: None,
                last_summary: None,
                needs_from_user: None,
                pending_question: None,
                last_turn_source: None,
                last_cursor: None,
                created_at: ts.clone(),
                updated_at: ts,
            })
            .unwrap();
    }

    let w1 = runtime
        .create_agent(CreateAgentParams {
            project: "delta".into(),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w1.name, last_name);

    // Now archive that last agent too with the newest timestamp.
    let mut w1_arch = w1.clone();
    w1_arch.status = AgentStatus::Archived;
    w1_arch.updated_at = "2026-12-25T12:00:00Z".into();
    store.upsert_agent(&w1_arch).unwrap();

    // Next agent must pick from the oldest archived half, never the most recently archived one.
    let w2 = runtime
        .create_agent(CreateAgentParams {
            project: "delta".into(),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    let half = DEFAULT_AGENT_NAMES.len() / 2;
    assert!(
        DEFAULT_AGENT_NAMES[..half].contains(&w2.name.as_str()),
        "expected name from oldest half {:?}, got {}",
        &DEFAULT_AGENT_NAMES[..half],
        w2.name
    );
}

#[tokio::test]
async fn create_agent_can_spawn_directly_on_main_with_pool_and_without_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let proj_parent = projects_root.join("alpha");
    let main_repo = proj_parent.join("alpha-main");
    init_real_repo(&main_repo);
    let canonical_main = std::fs::canonicalize(&main_repo).unwrap();
    let canonical_parent = std::fs::canonicalize(&proj_parent).unwrap();

    // Pre-create a clean sibling worktree while main is checked out in main_repo.
    let wt1 = proj_parent.join("alpha-1");
    git(
        &main_repo,
        &["worktree", "add", "-b", "agent/existing", &wt1.to_string_lossy()],
    );
    let canonical_wt1 = std::fs::canonicalize(&wt1).unwrap();

    let backend = Arc::new(FakeAgentBackend::default().with_kitty_spawn());
    let (runtime, _store) = make_runtime(tmp.path(), vec![projects_root], backend);

    // 1. Pooled spawn with branch_name = "main" reuses main_repo even when a clean sibling exists.
    let c1 = runtime
        .create_agent_detailed(CreateAgentParams {
            project: "alpha".into(),
            branch_name: Some("main".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(c1.agent.worktree_path, None);
    assert_eq!(c1.agent.branch_name.as_deref(), Some("main"));
    assert_eq!(c1.base_branch, "main");
    runtime.archive_agent(&c1.agent.id, false).await.unwrap();

    // 2. When main is not checked out anywhere and all existing worktrees are occupied,
    //    spawning on main creates a new sibling slot (alpha-2) on existing main.
    git(&canonical_main, &["checkout", "-b", "agent/other"]);
    let w_main_occ = runtime
        .create_agent_detailed(CreateAgentParams {
            project: "alpha".into(),
            use_worktree: Some(false),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w_main_occ.agent.branch_name.as_deref(), Some("agent/other"));

    let w_wt1_occ = runtime
        .create_agent_detailed(CreateAgentParams {
            project: "alpha".into(),
            branch_name: Some("agent/existing".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w_wt1_occ.agent.worktree_path, Some(canonical_wt1));

    let c2 = runtime
        .create_agent_detailed(CreateAgentParams {
            project: "alpha".into(),
            branch_name: Some("main".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    let expected_slot2 = canonical_parent.join("alpha-2");
    assert_eq!(c2.agent.worktree_path, Some(expected_slot2.clone()));
    assert_eq!(c2.agent.branch_name.as_deref(), Some("main"));
    assert_eq!(
        git(&expected_slot2, &["branch", "--show-current"]).trim(),
        "main"
    );

    // 3. Remove slot 2 so main is free again, then test use_worktree = false + branch_name = "main".
    runtime.archive_agent(&c2.agent.id, false).await.unwrap();
    git(&canonical_main, &["worktree", "remove", &expected_slot2.to_string_lossy()]);
    let c3 = runtime
        .create_agent_detailed(CreateAgentParams {
            project: "alpha".into(),
            use_worktree: Some(false),
            branch_name: Some("main".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(c3.agent.worktree_path, None);
    assert_eq!(c3.agent.branch_name.as_deref(), Some("main"));
    assert_eq!(c3.base_branch, "main");
    assert_eq!(
        git(&canonical_main, &["branch", "--show-current"]).trim(),
        "main"
    );
}

fn interrupted_agent(
    id: &str,
    name: &str,
    cli: AgentCli,
    repo_path: PathBuf,
    worktree_path: Option<PathBuf>,
    previous_status: Option<AgentStatus>,
    session_id: Option<&str>,
) -> hypersession_core::Agent {
    let now = "2026-12-25T10:00:00Z".to_string();
    hypersession_core::Agent {
        id: id.into(),
        cli,
        name: name.into(),
        adopted: false,
        pid: 0,
        proc_start_time: None,
        kitty_socket: None,
        kitty_window_id: None,
        session_id: session_id.map(str::to_string),
        session_name: None,
        transcript_path: None,
        repo_path,
        worktree_path,
        branch_name: Some(format!("agent/{}", name.to_lowercase())),
        model: Some("anthropic/claude-sonnet-5-5".into()),
        status: AgentStatus::Interrupted,
        previous_status,
        last_summary: Some("was working on auth".into()),
        needs_from_user: Some("Pick an option".into()),
        pending_question: Some(PendingQuestion {
            request_id: "q-1".into(),
            question: "Which DB?".into(),
            options: vec![QuestionOption {
                id: "1".into(),
                label: "SQLite".into(),
                description: None,
                selected: false,
            }],
            multi_select: false,
            questions: Vec::new(),
            current_index: 0,
            answered: Vec::new(),
            raw_html: None,
            created_at: now.clone(),
        }),
        last_turn_source: None,
        last_cursor: None,
        created_at: now.clone(),
        updated_at: now,
    }
}

#[tokio::test]
async fn restore_agent_updates_in_place_syncs_attention_and_handles_focus_and_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("alpha");
    init_real_repo(&repo);
    let wt_running = tmp.path().join("alpha-running");
    let wt_needs = tmp.path().join("alpha-needs");
    let wt_missing = tmp.path().join("alpha-missing");
    std::fs::create_dir_all(&wt_running).unwrap();
    std::fs::create_dir_all(&wt_needs).unwrap();

    let backend = Arc::new(FakeAgentBackend::default().with_kitty_spawn());
    let (runtime, store) = make_runtime(tmp.path(), vec![tmp.path().to_path_buf()], backend.clone());

    let a_running = interrupted_agent(
        "omp-run",
        "Milou",
        AgentCli::Omp,
        repo.clone(),
        Some(wt_running.clone()),
        Some(AgentStatus::Running),
        Some("sess-run"),
    );
    let a_needs = interrupted_agent(
        "agy-needs",
        "Paf",
        AgentCli::Agy,
        repo.clone(),
        Some(wt_needs.clone()),
        Some(AgentStatus::NeedsInput),
        Some("conv-needs"),
    );
    let a_missing = interrupted_agent(
        "omp-miss",
        "Ghost",
        AgentCli::Omp,
        repo.clone(),
        Some(wt_missing.clone()),
        Some(AgentStatus::Running),
        Some("sess-miss"),
    );
    let a_live = hypersession_core::Agent {
        id: "omp-live".into(),
        status: AgentStatus::Idle,
        previous_status: None,
        pending_question: None,
        needs_from_user: None,
        ..a_running.clone()
    };

    for a in [&a_running, &a_needs, &a_missing, &a_live] {
        store.upsert_agent(a).unwrap();
    }
    for (id, name) in [
        ("omp-run", "Milou"),
        ("agy-needs", "Paf"),
        ("omp-miss", "Ghost"),
    ] {
        store
            .upsert_attention(&AttentionItem {
                id: format!("att-{id}"),
                agent_id: id.into(),
                agent_name: name.into(),
                reason: AttentionReason::Interrupted,
                summary: "stopped".into(),
                needs_from_user: None,
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T10:00:00Z".into(),
            })
            .unwrap();
    }
    store.set_focus(Some("omp-live")).unwrap();

    // 1. list_stopped_agents returns only Interrupted agents.
    let stopped = runtime.list_stopped_agents().unwrap();
    assert_eq!(stopped.len(), 3);

    // 2. Reject restoring a non-Interrupted agent.
    let err = runtime
        .restore_agent(RestoreAgentParams {
            agent: Some("omp-live".into()),
            focus: true,
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(err.to_string().to_lowercase().contains("interrupted"));

    // 3. Reject restoring when working dir is missing without recreating or mutating DB.
    let err = runtime
        .restore_agent(RestoreAgentParams {
            agent: Some("omp-miss".into()),
            focus: true,
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("missing")
            || err.to_string().to_lowercase().contains("exist")
    );
    assert!(!wt_missing.exists());
    assert_eq!(
        store.get_agent("omp-miss").unwrap().unwrap().status,
        AgentStatus::Interrupted
    );

    // 4. Single restore of previously Running agent: defaults resume_turn=true, shifts focus, removes attention.
    let restored_run = runtime
        .restore_agent(RestoreAgentParams {
            agent: Some("omp-run".into()),
            resume_turn: None,
            prompt: None,
            focus: true,
        })
        .await
        .unwrap();
    assert_eq!(restored_run.id, "omp-run");
    assert_eq!(restored_run.name, "Milou");
    assert_eq!(restored_run.worktree_path, Some(wt_running));
    assert_eq!(restored_run.branch_name.as_deref(), Some("agent/milou"));
    assert_eq!(restored_run.status, AgentStatus::Running);
    assert_eq!(restored_run.previous_status, None);
    assert_eq!(restored_run.pending_question, None);
    assert_eq!(restored_run.needs_from_user, None);
    assert!(restored_run.pid > 0);
    assert!(restored_run.kitty_window_id.is_some());
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("omp-run"));
    assert!(
        backend
            .presented_agent_ids
            .lock()
            .unwrap()
            .contains(&"omp-run".to_string())
    );
    assert!(
        store
            .list_attention()
            .unwrap()
            .iter()
            .all(|i| i.agent_id != "omp-run")
    );
    let reqs = backend.restored.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].resume_turn);
    drop(reqs);

    // 5. Single restore of previously NeedsInput agent with focus=false: defaults resume_turn=false, Idle, clears question, syncs Idle attention.
    let restored_needs = runtime
        .restore_agent(RestoreAgentParams {
            agent: Some("agy-needs".into()),
            resume_turn: None,
            prompt: None,
            focus: false,
        })
        .await
        .unwrap();
    assert_eq!(restored_needs.status, AgentStatus::Idle);
    assert_eq!(restored_needs.previous_status, None);
    assert_eq!(restored_needs.pending_question, None);
    assert_eq!(restored_needs.needs_from_user, None);
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("omp-run"));
    let needs_att: Vec<_> = store
        .list_attention()
        .unwrap()
        .into_iter()
        .filter(|i| i.agent_id == "agy-needs")
        .collect();
    assert_eq!(needs_att.len(), 1);
    assert_eq!(needs_att[0].reason, AttentionReason::Idle);
    let reqs = backend.restored.lock().unwrap();
    assert!(!reqs[1].resume_turn);
    drop(reqs);

    // 6. Batch restore preserves Focus and reports partial failure for missing worktree.
    let wt_batch_ok = tmp.path().join("alpha-batch-ok");
    std::fs::create_dir_all(&wt_batch_ok).unwrap();
    let a_batch_ok = interrupted_agent(
        "omp-batch-ok",
        "Gizmo",
        AgentCli::Omp,
        repo,
        Some(wt_batch_ok),
        Some(AgentStatus::Running),
        Some("sess-batch"),
    );
    store.upsert_agent(&a_batch_ok).unwrap();
    let batch = runtime.restore_all_interrupted(None, None).await.unwrap();
    assert_eq!(batch.restored.len(), 1);
    assert_eq!(batch.restored[0].id, "omp-batch-ok");
    assert_eq!(batch.failed.len(), 1);
    assert_eq!(batch.failed[0].agent_id, "omp-miss");
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("omp-run"));
}
