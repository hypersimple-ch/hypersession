use std::path::Path;
use std::process::Command;

use hypersession_terminal::git::{
    GitError, create_worktree, get_uncommitted_diff, is_worktree_dirty, remove_worktree,
    slugify_branch_name, validate_branch_name,
};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn init_real_repo(dir: &Path) {
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test User"]);
    std::fs::write(dir.join("README.md"), "# demo\nline 2\n").unwrap();
    git(dir, &["add", "README.md"]);
    git(dir, &["commit", "-m", "init"]);
}

#[test]
fn validate_and_slugify_branch_names() {
    assert!(validate_branch_name("feat/worktree-1").is_ok());
    assert!(validate_branch_name("worker/button-polish").is_ok());

    for bad in [
        "",
        "   ",
        "-leading-dash",
        "has space",
        "has..dots",
        "bad~tilde",
        "bad^caret",
        "bad:colon",
        "ends.lock",
        "trailing/",
        "/leading",
        "double//slash",
    ] {
        assert!(
            validate_branch_name(bad).is_err(),
            "expected '{bad}' to be rejected"
        );
    }

    assert_eq!(slugify_branch_name("Button Polish!"), "button-polish");
    assert_eq!(slugify_branch_name("  Fix API / v2  "), "fix-api-v2");
    assert_eq!(slugify_branch_name("!!!"), "worker");
}

#[test]
fn worktree_lifecycle_diff_truncation_and_safe_removal() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("my-repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_real_repo(&repo);

    // Sibling worktree created cleanly with new branch.
    let wt_path = tmp.path().join("my-repo-wt-feat");
    let info = create_worktree(&repo, &wt_path, "worker/feat-a").unwrap();
    assert_eq!(info.branch, "worker/feat-a");
    assert!(wt_path.join("README.md").exists());
    assert!(!is_worktree_dirty(&wt_path).unwrap());

    let clean_diff = get_uncommitted_diff(&wt_path, 4096).unwrap();
    assert_eq!(clean_diff, "No uncommitted changes.");

    // Make tracked + untracked edits in worktree.
    let big_body = "x".repeat(6000);
    std::fs::write(wt_path.join("README.md"), format!("# modified\n{big_body}\n")).unwrap();
    std::fs::write(wt_path.join("untracked.txt"), "hello untracked\n").unwrap();
    assert!(is_worktree_dirty(&wt_path).unwrap());

    // Diff output includes status and is truncated within bounded budget.
    let truncated = get_uncommitted_diff(&wt_path, 512).unwrap();
    assert!(truncated.contains("README.md"));
    assert!(truncated.contains("untracked.txt"));
    assert!(truncated.contains("truncated"));
    assert!(truncated.len() <= 512);

    // Dirty removal refused without force.
    let err = remove_worktree(&repo, &wt_path, false).unwrap_err();
    assert!(matches!(err, GitError::DirtyWorktree { .. }));
    assert!(wt_path.exists());

    // Forced removal deletes worktree directory but preserves git branch.
    remove_worktree(&repo, &wt_path, true).unwrap();
    assert!(!wt_path.exists());
    let branches = git(&repo, &["branch", "--list", "worker/feat-a"]);
    assert!(branches.contains("worker/feat-a"));

    // Clean worktree can be removed without force, branch still preserved.
    let wt_clean = tmp.path().join("my-repo-wt-clean");
    create_worktree(&repo, &wt_clean, "worker/clean-b").unwrap();
    std::fs::write(wt_clean.join("committed.txt"), "keep me\n").unwrap();
    git(&wt_clean, &["add", "committed.txt"]);
    git(&wt_clean, &["commit", "-m", "worktree commit"]);

    remove_worktree(&repo, &wt_clean, false).unwrap();
    assert!(!wt_clean.exists());
    let branches = git(&repo, &["branch", "--list", "worker/clean-b"]);
    assert!(branches.contains("worker/clean-b"));
    // Must NOT auto-merge into main.
    assert!(!repo.join("committed.txt").exists());
}
