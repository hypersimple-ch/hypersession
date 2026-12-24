use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use hypersession_terminal::git::{
    GitError, GitMetadata, acquire_worktree_from_pool, checkout_new_branch, create_worktree,
    create_worktree_from, get_uncommitted_diff, is_worktree_dirty, list_repo_worktrees,
    next_worktree_slot_path, remove_worktree, reset_worktree_branch, resolve_base_branch,
    resolve_git_metadata, slugify_branch_name, validate_branch_name, worktree_base_name,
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

#[test]
fn resolve_git_metadata_for_main_checkout_linked_worktree_detached_and_non_git() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("demo-main");
    let wt_path = tmp.path().join("demo-1");
    let detached_wt = tmp.path().join("demo-detached");
    let plain_dir = tmp.path().join("not-a-repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&plain_dir).unwrap();
    init_real_repo(&repo);

    let canonical_repo = std::fs::canonicalize(&repo).unwrap();

    // Main checkout: worktree_path is None.
    let main_meta = resolve_git_metadata(&repo).expect("main repo metadata");
    assert_eq!(
        main_meta,
        GitMetadata {
            repo_path: canonical_repo.clone(),
            worktree_path: None,
            branch_name: Some("main".to_string()),
        }
    );

    // Subdirectory inside main checkout resolves to the same main repo root.
    let main_sub = repo.join("sub");
    std::fs::create_dir_all(&main_sub).unwrap();
    assert_eq!(resolve_git_metadata(&main_sub), Some(main_meta));

    // Linked worktree on a branch.
    create_worktree(&repo, &wt_path, "worker/slot-1").unwrap();
    let canonical_wt = std::fs::canonicalize(&wt_path).unwrap();
    let wt_meta = resolve_git_metadata(&wt_path).expect("linked worktree metadata");
    assert_eq!(
        wt_meta,
        GitMetadata {
            repo_path: canonical_repo.clone(),
            worktree_path: Some(canonical_wt.clone()),
            branch_name: Some("worker/slot-1".to_string()),
        }
    );

    // Subdirectory inside linked worktree resolves to the same main repo and worktree root.
    let wt_sub = wt_path.join("nested");
    std::fs::create_dir_all(&wt_sub).unwrap();
    assert_eq!(resolve_git_metadata(&wt_sub), Some(wt_meta));

    // Detached HEAD linked worktree reports branch_name = None.
    let wt_str = detached_wt.to_string_lossy().into_owned();
    git(&repo, &["worktree", "add", "--detach", &wt_str, "HEAD"]);
    let canonical_detached = std::fs::canonicalize(&detached_wt).unwrap();
    let detached_meta = resolve_git_metadata(&detached_wt).expect("detached worktree metadata");
    assert_eq!(
        detached_meta,
        GitMetadata {
            repo_path: canonical_repo,
            worktree_path: Some(canonical_detached),
            branch_name: None,
        }
    );

    // Non-git directory and missing path return None.
    assert_eq!(resolve_git_metadata(&plain_dir), None);
    assert_eq!(resolve_git_metadata(&tmp.path().join("does-not-exist")), None);
}

#[test]
fn worktree_slot_naming_base_branch_resolution_and_pool_acquisition() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. -main suffix stripping vs standard repo naming
    let proj_parent = tmp.path().join("hypersession");
    let main_repo = proj_parent.join("hypersession-main");
    std::fs::create_dir_all(&main_repo).unwrap();
    init_real_repo(&main_repo);
    let canonical_main = std::fs::canonicalize(&main_repo).unwrap();

    assert_eq!(worktree_base_name(&main_repo), "hypersession");
    assert_eq!(
        next_worktree_slot_path(&main_repo).unwrap(),
        std::fs::canonicalize(&proj_parent)
            .unwrap()
            .join("hypersession-1")
    );

    // Pre-create a plain directory at hypersession-1 (not a git worktree) -> should skip to 2.
    std::fs::create_dir_all(proj_parent.join("hypersession-1")).unwrap();
    assert_eq!(
        next_worktree_slot_path(&main_repo).unwrap(),
        std::fs::canonicalize(&proj_parent)
            .unwrap()
            .join("hypersession-2")
    );

    // Create linked worktree at hypersession-2, then remove its dir without pruning git metadata:
    // registered check must still skip slot 2 and choose slot 3.
    let slot2 = proj_parent.join("hypersession-2");
    create_worktree_from(&main_repo, &slot2, "worker/slot-2", Some("refs/heads/main")).unwrap();
    std::fs::remove_dir_all(&slot2).unwrap();
    assert_eq!(
        next_worktree_slot_path(&main_repo).unwrap(),
        std::fs::canonicalize(&proj_parent)
            .unwrap()
            .join("hypersession-3")
    );

    // Standard repo keeps directory name as <base>.
    let std_parent = tmp.path().join("standard");
    let std_repo = std_parent.join("my-app");
    std::fs::create_dir_all(&std_repo).unwrap();
    init_real_repo(&std_repo);
    assert_eq!(worktree_base_name(&std_repo), "my-app");
    assert_eq!(
        next_worktree_slot_path(&std_repo).unwrap(),
        std::fs::canonicalize(&std_parent)
            .unwrap()
            .join("my-app-1")
    );

    // 2. Base branch fallback: main -> master -> HEAD, plus explicit verified ref.
    assert_eq!(resolve_base_branch(&main_repo, None).unwrap(), "refs/heads/main");

    // Create a second commit on a feature branch to test explicit baseBranch.
    git(&main_repo, &["checkout", "-b", "feat/custom-base"]);
    std::fs::write(main_repo.join("feature.txt"), "from feat\n").unwrap();
    git(&main_repo, &["add", "feature.txt"]);
    git(&main_repo, &["commit", "-m", "feature commit"]);
    git(&main_repo, &["checkout", "main"]);

    assert_eq!(
        resolve_base_branch(&main_repo, Some("feat/custom-base")).unwrap(),
        "feat/custom-base"
    );
    assert!(resolve_base_branch(&main_repo, Some("does-not-exist")).is_err());

    // master-only repo
    let master_repo = tmp.path().join("master-only");
    std::fs::create_dir_all(&master_repo).unwrap();
    git(&master_repo, &["init", "-b", "master"]);
    git(&master_repo, &["config", "user.email", "test@example.com"]);
    git(&master_repo, &["config", "user.name", "Test User"]);
    std::fs::write(master_repo.join("README.md"), "master\n").unwrap();
    git(&master_repo, &["add", "README.md"]);
    git(&master_repo, &["commit", "-m", "master init"]);
    assert_eq!(
        resolve_base_branch(&master_repo, None).unwrap(),
        "refs/heads/master"
    );

    // neither main nor master -> HEAD
    let other_repo = tmp.path().join("trunk-only");
    std::fs::create_dir_all(&other_repo).unwrap();
    git(&other_repo, &["init", "-b", "trunk"]);
    git(&other_repo, &["config", "user.email", "test@example.com"]);
    git(&other_repo, &["config", "user.name", "Test User"]);
    std::fs::write(other_repo.join("README.md"), "trunk\n").unwrap();
    git(&other_repo, &["add", "README.md"]);
    git(&other_repo, &["commit", "-m", "trunk init"]);
    assert_eq!(resolve_base_branch(&other_repo, None).unwrap(), "HEAD");

    // 3. list_repo_worktrees includes main + linked + external worktrees.
    let external_dir = tmp.path().join(".paseo").join("worktrees").join("ext-1");
    std::fs::create_dir_all(external_dir.parent().unwrap()).unwrap();
    create_worktree_from(&main_repo, &external_dir, "worker/ext", Some("refs/heads/main")).unwrap();
    let canonical_ext = std::fs::canonicalize(&external_dir).unwrap();
    let listed = list_repo_worktrees(&main_repo).unwrap();
    assert!(listed.contains(&canonical_main));
    assert!(listed.contains(&canonical_ext));

    // 4. checkout_new_branch refuses dirty worktree.
    let dirty_wt = proj_parent.join("hypersession-3");
    create_worktree_from(&main_repo, &dirty_wt, "worker/slot-3", Some("refs/heads/main")).unwrap();
    std::fs::write(dirty_wt.join("dirty.txt"), "untracked\n").unwrap();
    let err = checkout_new_branch(&dirty_wt, "worker/should-fail", "refs/heads/main").unwrap_err();
    assert!(matches!(err, GitError::DirtyWorktree { .. }));
    std::fs::remove_file(dirty_wt.join("dirty.txt")).unwrap();

    // 5. Pool acquisition ignores external (.paseo) worktrees and prioritizes clean unoccupied
    //    linked sibling -> clean unoccupied main checkout -> new sibling slot.
    let canonical_slot3 = std::fs::canonicalize(&dirty_wt).unwrap();
    let acquired_1 = acquire_worktree_from_pool(
        &main_repo,
        &HashSet::new(),
        "worker/t1",
        Some("feat/custom-base"),
    )
    .unwrap();
    assert_eq!(acquired_1.worktree_path, Some(canonical_slot3.clone()));
    assert!(!acquired_1.created_new);
    assert_eq!(acquired_1.branch, "worker/t1");
    assert_eq!(acquired_1.base_ref, "feat/custom-base");
    assert!(canonical_slot3.join("feature.txt").exists());
    assert_eq!(
        git(&canonical_slot3, &["branch", "--show-current"]).trim(),
        "worker/t1"
    );

    // Occupy slot 3 -> next acquisition falls back to clean main checkout.
    let mut occupied = HashSet::new();
    occupied.insert(canonical_slot3.clone());
    let acquired_2 =
        acquire_worktree_from_pool(&main_repo, &occupied, "worker/t2", None).unwrap();
    assert_eq!(acquired_2.worktree_path, None);
    assert!(!acquired_2.created_new);
    assert_eq!(acquired_2.base_ref, "refs/heads/main");
    assert_eq!(
        git(&canonical_main, &["branch", "--show-current"]).trim(),
        "worker/t2"
    );

    // Occupy both slot 3 and main -> creates new sibling slot hypersession-4 (external .paseo ignored).
    occupied.insert(canonical_main.clone());
    let acquired_3 =
        acquire_worktree_from_pool(&main_repo, &occupied, "worker/t3", None).unwrap();
    let slot4 = std::fs::canonicalize(&proj_parent)
        .unwrap()
        .join("hypersession-4");
    assert_eq!(acquired_3.worktree_path, Some(slot4.clone()));
    assert!(acquired_3.created_new);
    assert_eq!(
        git(&slot4, &["branch", "--show-current"]).trim(),
        "worker/t3"
    );
}

#[test]
fn reset_worktree_branch_verifies_base_rejects_dirty_and_supports_force() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("demo");
    let wt = tmp.path().join("demo-1");
    std::fs::create_dir_all(&repo).unwrap();
    init_real_repo(&repo);

    // Create a second local base branch with a distinct file and README content.
    git(&repo, &["checkout", "-b", "feat/alt-base"]);
    std::fs::write(repo.join("README.md"), "# alt base\n").unwrap();
    std::fs::write(repo.join("alt.txt"), "from alt\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "alt base commit"]);
    git(&repo, &["checkout", "main"]);

    create_worktree_from(&repo, &wt, "worker/initial", Some("refs/heads/main")).unwrap();
    assert!(!wt.join("alt.txt").exists());

    // Missing base branch fails without changing current branch.
    let err = reset_worktree_branch(&wt, "worker/initial", "does-not-exist", false).unwrap_err();
    assert!(matches!(err, GitError::CommandFailed { .. }));
    assert_eq!(
        git(&wt, &["branch", "--show-current"]).trim(),
        "worker/initial"
    );

    // Clean reset onto feat/alt-base keeping the same branch name.
    reset_worktree_branch(&wt, "worker/initial", "feat/alt-base", false).unwrap();
    assert_eq!(
        git(&wt, &["branch", "--show-current"]).trim(),
        "worker/initial"
    );
    assert!(wt.join("alt.txt").exists());

    // Rename branch during clean reset back to main.
    reset_worktree_branch(&wt, "worker/renamed", "main", false).unwrap();
    assert_eq!(
        git(&wt, &["branch", "--show-current"]).trim(),
        "worker/renamed"
    );
    assert!(!wt.join("alt.txt").exists());

    // Dirty untracked file rejected when force == false.
    std::fs::write(wt.join("untracked.txt"), "wip\n").unwrap();
    let err = reset_worktree_branch(&wt, "worker/renamed", "feat/alt-base", false).unwrap_err();
    assert!(matches!(err, GitError::DirtyWorktree { .. }));
    assert!(!wt.join("alt.txt").exists());
    std::fs::remove_file(wt.join("untracked.txt")).unwrap();

    // Dirty unstaged modification rejected when force == false, allowed with force == true.
    std::fs::write(wt.join("README.md"), "# local dirty edit\n").unwrap();
    let err = reset_worktree_branch(&wt, "worker/renamed", "feat/alt-base", false).unwrap_err();
    assert!(matches!(err, GitError::DirtyWorktree { .. }));
    assert!(!wt.join("alt.txt").exists());

    reset_worktree_branch(&wt, "worker/forced", "feat/alt-base", true).unwrap();
    assert_eq!(
        git(&wt, &["branch", "--show-current"]).trim(),
        "worker/forced"
    );
    assert!(wt.join("alt.txt").exists());
    assert_eq!(
        std::fs::read_to_string(wt.join("README.md")).unwrap(),
        "# alt base\n"
    );
}

#[test]
fn acquire_worktree_from_pool_supports_existing_branches_including_main() {
    let tmp = tempfile::tempdir().unwrap();
    let proj_parent = tmp.path().join("demo");
    let main_repo = proj_parent.join("demo-main");
    std::fs::create_dir_all(&main_repo).unwrap();
    init_real_repo(&main_repo);
    let canonical_main = std::fs::canonicalize(&main_repo).unwrap();
    let canonical_parent = std::fs::canonicalize(&proj_parent).unwrap();

    // Create a clean unoccupied sibling worktree while main stays checked out in main_repo.
    let wt1 = proj_parent.join("demo-1");
    create_worktree_from(&main_repo, &wt1, "worker/slot-1", Some("refs/heads/main")).unwrap();
    let canonical_wt1 = std::fs::canonicalize(&wt1).unwrap();

    // 1. main is checked out in clean unoccupied main_repo, clean sibling exists:
    //    must reuse main_repo instead of trying to check out main in demo-1.
    let acq_main =
        acquire_worktree_from_pool(&main_repo, &HashSet::new(), "main", None).unwrap();
    assert_eq!(acq_main.worktree_path, None);
    assert!(!acq_main.created_new);
    assert_eq!(acq_main.branch, "main");
    assert_eq!(acq_main.base_ref, "refs/heads/main");
    assert_eq!(
        git(&canonical_main, &["branch", "--show-current"]).trim(),
        "main"
    );

    // 2. main checked out in an occupied worktree returns BranchAlreadyCheckedOut.
    let mut occupied = HashSet::new();
    occupied.insert(canonical_main.clone());
    let err = acquire_worktree_from_pool(&main_repo, &occupied, "main", None).unwrap_err();
    assert!(matches!(err, GitError::BranchAlreadyCheckedOut { .. }));

    // 3. main checked out in an unoccupied dirty worktree returns DirtyWorktree.
    std::fs::write(canonical_main.join("dirty.txt"), "wip\n").unwrap();
    let err = acquire_worktree_from_pool(&main_repo, &HashSet::new(), "main", None).unwrap_err();
    assert!(matches!(err, GitError::DirtyWorktree { .. }));
    std::fs::remove_file(canonical_main.join("dirty.txt")).unwrap();

    // 4. Move main_repo off main so main is NOT checked out anywhere.
    //    With a clean unoccupied sibling (demo-1), main should be checked out in demo-1.
    git(&canonical_main, &["checkout", "-b", "worker/away"]);
    let acq_sibling =
        acquire_worktree_from_pool(&main_repo, &HashSet::new(), "main", None).unwrap();
    assert_eq!(acq_sibling.worktree_path, Some(canonical_wt1.clone()));
    assert!(!acq_sibling.created_new);
    assert_eq!(
        git(&canonical_wt1, &["branch", "--show-current"]).trim(),
        "main"
    );

    // 5. Move demo-1 off main as well, occupy both demo-1 and main_repo:
    //    must create a new sibling slot (demo-2) checking out existing main without -b.
    git(&canonical_wt1, &["checkout", "worker/slot-1"]);
    let mut all_occupied = HashSet::new();
    all_occupied.insert(canonical_main.clone());
    all_occupied.insert(canonical_wt1.clone());
    let acq_new_slot =
        acquire_worktree_from_pool(&main_repo, &all_occupied, "main", None).unwrap();
    let expected_slot2 = canonical_parent.join("demo-2");
    assert_eq!(acq_new_slot.worktree_path, Some(expected_slot2.clone()));
    assert!(acq_new_slot.created_new);
    assert_eq!(acq_new_slot.branch, "main");
    assert_eq!(
        git(&expected_slot2, &["branch", "--show-current"]).trim(),
        "main"
    );

    // Also verify with explicit_base_branch = Some("main").
    remove_worktree(&canonical_main, &expected_slot2, false).unwrap();
    let acq_new_slot_explicit =
        acquire_worktree_from_pool(&main_repo, &all_occupied, "main", Some("main")).unwrap();
    assert_eq!(acq_new_slot_explicit.worktree_path, Some(expected_slot2.clone()));
    assert!(acq_new_slot_explicit.created_new);
    assert_eq!(acq_new_slot_explicit.branch, "main");
    assert_eq!(
        git(&expected_slot2, &["branch", "--show-current"]).trim(),
        "main"
    );

    // 6. Existing non-main branch ahead of main with explicit_base_branch = None
    //    preserves its commits instead of resetting to main.
    git(&canonical_wt1, &["checkout", "-b", "feat/existing", "main"]);
    std::fs::write(canonical_wt1.join("existing.txt"), "keep\n").unwrap();
    git(&canonical_wt1, &["add", "existing.txt"]);
    git(&canonical_wt1, &["commit", "-m", "existing commit"]);
    git(&canonical_wt1, &["checkout", "worker/slot-1"]);

    let acq_existing =
        acquire_worktree_from_pool(&main_repo, &HashSet::new(), "feat/existing", None).unwrap();
    assert_eq!(acq_existing.worktree_path, Some(canonical_wt1.clone()));
    assert!(!acq_existing.created_new);
    assert_eq!(acq_existing.base_ref, "refs/heads/feat/existing");
    assert!(canonical_wt1.join("existing.txt").exists());
}
