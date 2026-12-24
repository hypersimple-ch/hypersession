#[path = "support/mod.rs"]
mod support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use hypersession_core::{AppConfig, Store, WorkerCli, WorkerStatus};
use hypersession_daemon::{CreateWorkerParams, DaemonError, DaemonRuntime};
use support::FakeWorkerBackend;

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
    backend: Arc<FakeWorkerBackend>,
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

    let backend = Arc::new(FakeWorkerBackend::default());
    *backend.models.lock().unwrap() = vec![
        "live-provider/custom-live-model".to_string(),
        "anthropic/claude-sonnet-5-5".to_string(),
    ];
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], backend);

    let now = "2026-12-24T00:00:00Z".to_string();
    store
        .upsert_worker(&hypersession_core::Worker {
            id: "omp-live".into(),
            cli: WorkerCli::Omp,
            name: "Live OMP".into(),
            adopted: true,
            pid: 5100,
            proc_start_time: None,
            kitty_socket: None,
            kitty_window_id: None,
            session_id: None,
            transcript_path: None,
            repo_path: tmp.path().join("projects/alpha-api"),
            worktree_path: None,
            branch_name: None,
            model: None,
            status: WorkerStatus::Running,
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
async fn create_diff_and_archive_workers_with_automatic_worktree_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let repo = projects_root.join("my-app");
    init_real_repo(&repo);
    let canonical_repo = std::fs::canonicalize(&repo).unwrap();

    let backend = Arc::new(FakeWorkerBackend::default().with_kitty_spawn());
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], backend.clone());

    // First worker spawns directly in the repo (no worktree needed).
    let w1 = runtime
        .create_worker(CreateWorkerParams {
            project: "my-app".into(),
            cli: WorkerCli::Agy,
            name: Some("Primary".into()),
            model: Some("gemini-4-neon-high".into()),
            prompt: Some("inspect repo".into()),
            use_worktree: None,
            branch_name: None,
            focus: true,
        })
        .await
        .unwrap();
    assert_eq!(w1.repo_path, canonical_repo);
    assert!(w1.worktree_path.is_none());
    assert_eq!(w1.kitty_window_id, Some(100));
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1.id.as_str()));
    assert_eq!(
        *backend.presented_worker_ids.lock().unwrap(),
        vec![w1.id.clone()]
    );

    // Check spawn request passed model & prompt for agy.
    {
        let spawned = backend.spawned.lock().unwrap();
        assert_eq!(spawned.len(), 1);
        assert_eq!(spawned[0].cwd, canonical_repo);
        assert_eq!(spawned[0].cli, WorkerCli::Agy);
        assert_eq!(spawned[0].model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(spawned[0].prompt.as_deref(), Some("inspect repo"));
        assert_eq!(spawned[0].name.as_deref(), Some("Primary"));
    }

    // Second worker on same repo MUST automatically create an isolated sibling worktree.
    let w2 = runtime
        .create_worker(CreateWorkerParams {
            project: "my-app".into(),
            cli: WorkerCli::Omp,
            name: Some("Auth Fix".into()),
            model: Some("claude-sonnet-5-5".into()),
            prompt: Some("fix login".into()),
            use_worktree: None,
            branch_name: None,
            focus: false,
        })
        .await
        .unwrap();
    let wt2 = w2.worktree_path.clone().expect("expected sibling worktree");
    let br2 = w2.branch_name.clone().expect("expected branch name");
    assert!(wt2.exists());
    assert_ne!(wt2, canonical_repo);
    assert!(br2.contains("auth-fix"));
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1.id.as_str()));

    {
        let spawned = backend.spawned.lock().unwrap();
        assert_eq!(spawned.len(), 2);
        assert_eq!(spawned[1].cwd, wt2);
        assert_eq!(spawned[1].cli, WorkerCli::Omp);
        assert_eq!(spawned[1].model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(spawned[1].prompt.as_deref(), Some("fix login"));
    }

    // Make uncommitted changes in w2 worktree and check truncated diff.
    std::fs::write(wt2.join("main.rs"), format!("fn main() {{ /* {} */ }}\n", "a".repeat(2000))).unwrap();
    std::fs::write(wt2.join("new_file.txt"), "draft\n").unwrap();
    let diff = runtime.get_worker_diff(&w2.id, 300).unwrap();
    assert!(diff.contains("main.rs"));
    assert!(diff.contains("new_file.txt"));
    assert!(diff.len() <= 300);
    assert!(diff.contains("truncated"));

    // Archiving dirty w2 without force MUST fail and keep worker active.
    let err = runtime.archive_worker(&w2.id, false).await.unwrap_err();
    assert!(matches!(err, DaemonError::Git(_)));
    assert!(wt2.exists());
    assert_ne!(
        store.get_worker(&w2.id).unwrap().unwrap().status,
        WorkerStatus::Archived
    );

    // Focus w2, queue attention, then force-archive w2.
    runtime.switch_focus(&w2.id).await.unwrap();
    store
        .upsert_attention(&hypersession_core::AttentionItem {
            id: "att-w2".into(),
            worker_id: w2.id.clone(),
            worker_name: w2.name.clone(),
            reason: hypersession_core::AttentionReason::Completed,
            summary: "Done".into(),
            needs_from_user: None,
            created_at: "2026-12-24T00:00:00Z".into(),
            updated_at: "2026-12-24T00:00:00Z".into(),
        })
        .unwrap();

    runtime.archive_worker(&w2.id, true).await.unwrap();
    assert!(!wt2.exists());
    assert_eq!(
        store.get_worker(&w2.id).unwrap().unwrap().status,
        WorkerStatus::Archived
    );
    assert!(store.list_attention().unwrap().is_empty());
    assert_eq!(store.get_focus().unwrap(), None);
    assert!(git(&canonical_repo, &["branch", "--list", &br2]).contains(&br2));
    assert!(!canonical_repo.join("new_file.txt").exists());

    // Third worker with explicit branch on a clean worktree archives without force.
    let w3 = runtime
        .create_worker(CreateWorkerParams {
            project: "my-app".into(),
            cli: WorkerCli::Omp,
            name: Some("Clean Task".into()),
            model: None,
            prompt: None,
            use_worktree: Some(true),
            branch_name: Some("feat/clean-task".into()),
            focus: false,
        })
        .await
        .unwrap();
    let wt3 = w3.worktree_path.clone().unwrap();
    std::fs::write(wt3.join("clean_only.txt"), "branch commit\n").unwrap();
    git(&wt3, &["add", "clean_only.txt"]);
    git(&wt3, &["commit", "-m", "clean task commit"]);

    runtime.archive_worker(&w3.id, false).await.unwrap();
    assert!(!wt3.exists());
    assert_eq!(
        store.get_worker(&w3.id).unwrap().unwrap().status,
        WorkerStatus::Archived
    );
    assert!(git(&canonical_repo, &["branch", "--list", "feat/clean-task"]).contains("feat/clean-task"));
    assert!(!canonical_repo.join("clean_only.txt").exists());
}
