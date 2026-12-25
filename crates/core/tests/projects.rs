use hypersession_core::projects::{
    ProjectResolveError, discover_projects, project_name, resolve_project,
    resolve_recent_project_names,
};

#[test]
fn resolve_recent_project_names_filters_missing_dedups_and_caps() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path();

    let hs_main = base.join("hypersession").join("hypersession-main");
    let gaia_lower = base.join("gaia");
    let gaia_upper = base.join("Gaia");
    let alpha = base.join("alpha");
    let beta = base.join("beta");
    for d in [&hs_main, &gaia_lower, &gaia_upper, &alpha, &beta] {
        std::fs::create_dir_all(d).unwrap();
    }
    let missing = base.join("deleted");

    let input = vec![
        missing,
        hs_main.clone(),
        gaia_lower,
        hs_main,
        gaia_upper,
        alpha,
        beta,
    ];

    assert_eq!(
        resolve_recent_project_names(&input, 0),
        Vec::<String>::new()
    );
    assert_eq!(
        resolve_recent_project_names(&input, 3),
        vec!["hypersession", "gaia", "alpha"]
    );
    assert_eq!(
        resolve_recent_project_names(&input, 10),
        vec!["hypersession", "gaia", "alpha", "beta"]
    );
}

#[test]
fn project_name_handles_sibling_main_layout_and_regular_dirs() {
    assert_eq!(
        project_name(std::path::Path::new(
            "/home/user/Codes/hypersession/hypersession-main"
        )),
        "hypersession"
    );
    assert_eq!(
        project_name(std::path::Path::new(
            "/home/user/Codes/other/hypersession-main"
        )),
        "hypersession-main"
    );
    assert_eq!(
        project_name(std::path::Path::new("/home/user/Codes/cao-voice")),
        "cao-voice"
    );
}

fn make_git_repo(path: &std::path::Path) {
    std::fs::create_dir_all(path.join(".git")).unwrap();
}

#[test]
fn discover_projects_skips_hidden_and_cache_dirs_and_sorts_by_name() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path();

    make_git_repo(&base.join("zeta-app"));
    make_git_repo(&base.join("group").join("alpha-api"));
    // Hidden dirs and dependency caches must be skipped.
    make_git_repo(&base.join(".hidden-repo"));
    make_git_repo(&base.join("node_modules").join("dep-repo"));
    make_git_repo(&base.join("target").join("build-repo"));
    make_git_repo(&base.join("dist").join("dist-repo"));
    make_git_repo(&base.join("build").join("out-repo"));
    make_git_repo(&base.join("vendor").join("vendored-repo"));
    // Non-repo directory should not appear.
    std::fs::create_dir_all(base.join("plain-dir")).unwrap();

    // Nested repo inside a git repo should not be descended into.
    make_git_repo(&base.join("zeta-app").join("nested-submodule"));

    let found = discover_projects(&[base.to_path_buf()], 3);
    let names: Vec<&str> = found.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["alpha-api", "zeta-app"]);
    assert!(found.iter().all(|p| p.is_git_repo));
}

#[test]
fn discover_projects_deduplicates_across_overlapping_roots() {
    let root = tempfile::tempdir().unwrap();
    let group = root.path().join("group");
    let repo = group.join("shared-repo");
    make_git_repo(&repo);

    let found = discover_projects(&[root.path().to_path_buf(), group], 3);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "shared-repo");
    assert_eq!(found[0].path, std::fs::canonicalize(&repo).unwrap());
}

#[test]
fn resolve_project_supports_absolute_path_exact_prefix_substring_and_ambiguity() {
    let root = tempfile::tempdir().unwrap();
    let api_core = root.path().join("api-core");
    let api_web = root.path().join("api-web");
    let billing = root.path().join("billing-service");
    let outside = root.path().join("outside-repo");
    for p in [&api_core, &api_web, &billing, &outside] {
        make_git_repo(p);
    }

    let projects = discover_projects(&[api_core.clone(), api_web.clone(), billing.clone()], 2);

    // Exact name (case-insensitive)
    let hit = resolve_project("API-CORE", &projects).unwrap();
    assert_eq!(hit.name, "api-core");

    // Prefix match (unambiguous)
    let hit = resolve_project("bill", &projects).unwrap();
    assert_eq!(hit.name, "billing-service");

    // Substring match (unambiguous)
    let hit = resolve_project("serv", &projects).unwrap();
    assert_eq!(hit.name, "billing-service");

    // Absolute path inside discovered list
    let hit = resolve_project(api_web.to_str().unwrap(), &projects).unwrap();
    assert_eq!(hit.name, "api-web");

    // Absolute path outside discovered list that exists on disk
    let hit = resolve_project(outside.to_str().unwrap(), &projects).unwrap();
    assert_eq!(hit.name, "outside-repo");
    assert!(hit.is_git_repo);

    // Ambiguous prefix returns candidates
    let err = resolve_project("api", &projects).unwrap_err();
    match err {
        ProjectResolveError::Ambiguous { candidates, .. } => {
            assert_eq!(candidates, vec!["api-core", "api-web"]);
        }
        other => panic!("expected Ambiguous, got {other:?}"),
    }

    // Empty / missing queries return errors
    assert!(matches!(
        resolve_project("   ", &projects),
        Err(ProjectResolveError::EmptyQuery)
    ));
    assert!(matches!(
        resolve_project("nonexistent-xyz", &projects),
        Err(ProjectResolveError::NotFound { .. })
    ));
}

#[test]
fn discover_projects_excludes_linked_worktrees_with_git_file() {
    let root = tempfile::tempdir().unwrap();
    let main_repo = root.path().join("alpha");
    let linked_wt = root.path().join("alpha-1");
    let nested_in_wt = linked_wt.join("fake-nested-repo");

    make_git_repo(&main_repo);
    std::fs::create_dir_all(&linked_wt).unwrap();
    std::fs::write(
        linked_wt.join(".git"),
        format!("gitdir: {}/.git/worktrees/alpha-1\n", main_repo.display()),
    )
    .unwrap();
    // Should not descend into linked worktree either.
    make_git_repo(&nested_in_wt);

    let found = discover_projects(&[root.path().to_path_buf()], 3);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "alpha");
    assert_eq!(found[0].path, std::fs::canonicalize(&main_repo).unwrap());
}

#[test]
fn discover_projects_uses_logical_name_for_project_main_layout() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("hypersession");
    let main_repo = parent.join("hypersession-main");
    let sibling_wt = parent.join("hypersession-1");

    make_git_repo(&main_repo);
    std::fs::create_dir_all(&sibling_wt).unwrap();
    std::fs::write(
        sibling_wt.join(".git"),
        format!(
            "gitdir: {}/.git/worktrees/hypersession-1\n",
            main_repo.display()
        ),
    )
    .unwrap();

    // Non-matching parent dir should keep the repo directory name.
    let other_parent = root.path().join("workspace");
    let other_main = other_parent.join("tool-main");
    make_git_repo(&other_main);

    let found = discover_projects(&[root.path().to_path_buf()], 3);
    assert_eq!(found.len(), 2);

    let hs = found.iter().find(|p| p.name == "hypersession").unwrap();
    assert_eq!(hs.path, std::fs::canonicalize(&main_repo).unwrap());
    assert!(hs.is_git_repo);

    let other = found.iter().find(|p| p.name == "tool-main").unwrap();
    assert_eq!(other.path, std::fs::canonicalize(&other_main).unwrap());

    // resolve_project matches logical name cleanly.
    let resolved = resolve_project("hypersession", &found).unwrap();
    assert_eq!(resolved.name, "hypersession");
    assert_eq!(resolved.path, std::fs::canonicalize(&main_repo).unwrap());
}
