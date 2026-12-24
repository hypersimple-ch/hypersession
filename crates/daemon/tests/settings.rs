use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use hypersession_core::{AppConfig, Store};
use hypersession_daemon::DaemonRuntime;

fn init_real_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test User"][..],
    ] {
        let out = Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {:?} failed", args);
    }
    std::fs::write(dir.join("README.md"), "# test\n").unwrap();
    for args in [&["add", "README.md"][..], &["commit", "-m", "init"][..]] {
        let out = Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {:?} failed", args);
    }
}

#[test]
fn runtime_reads_project_roots_live_from_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let root_a = dir.path().join("root-a");
    let root_b = dir.path().join("root-b");
    init_real_repo(&root_a.join("alpha"));
    init_real_repo(&root_b.join("beta"));

    let db = dir.path().join("settings.db");
    let sock = dir.path().join("daemon.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        root_a.to_string_lossy().into_owned(),
    );
    let mut cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    store.save_settings(&cfg).unwrap();

    let runtime = DaemonRuntime::new(&cfg, store.clone());

    let initial = runtime.list_projects(None).unwrap();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].name, "alpha");

    // Update project_roots in SQLite without restarting DaemonRuntime.
    cfg.project_roots = vec![root_b.clone()];
    store.save_settings(&cfg).unwrap();

    let updated = runtime.list_projects(None).unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].name, "beta");

    // Clearing project_roots in SQLite immediately returns empty list.
    cfg.project_roots = Vec::new();
    store.save_settings(&cfg).unwrap();

    let cleared = runtime.list_projects(None).unwrap();
    assert!(cleared.is_empty());
}
