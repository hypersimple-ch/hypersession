use std::fs;
use std::path::Path;

use hypersession_core::WorkerCli;
use hypersession_terminal::{
    SkillEntry, SkillKind, SkillMatchOutcome, SkillSearchPaths, SkillSource, discover_agy_skills,
    discover_omp_skills, discover_skills, format_skill_invocation, match_skill,
    normalize_skill_key,
};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn empty_paths(root: &Path) -> SkillSearchPaths {
    SkillSearchPaths {
        agy_global_config_dir: root.join("agy-config"),
        agy_builtin_dir: root.join("agy-builtin"),
        omp_agent_dir: root.join("omp-agent"),
        omp_plugins_dir: root.join("omp-plugins"),
        omp_skillshare_dir: root.join("omp-skillshare"),
        user_home_dir: root.join("home"),
    }
}

fn make_entry(name: &str, slash: &str, kind: SkillKind) -> SkillEntry {
    SkillEntry {
        name: name.to_string(),
        slash_command: slash.to_string(),
        kind,
        source: SkillSource::Global,
        path: format!("/tmp/{name}/SKILL.md").into(),
    }
}

#[test]
fn agy_discovery_respects_precedence_frontmatter_plugins_and_commands() {
    let dir = tempfile::tempdir().unwrap();
    let paths = empty_paths(dir.path());
    let repo = dir.path().join("repo");
    let subdir = repo.join("packages").join("app");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&subdir).unwrap();

    // Project skill overrides global and builtin with the same slash command.
    write_file(
        &repo.join(".agents/skills/code-review/SKILL.md"),
        "---\nname: code-review\ndescription: project review\n---\nproject",
    );
    write_file(
        &paths.agy_global_config_dir.join("skills/code-review/SKILL.md"),
        "---\nname: code-review\ndescription: global review\n---\nglobal",
    );
    write_file(
        &paths.agy_builtin_dir.join("skills/code-review/SKILL.md"),
        "---\nname: code-review\ndescription: builtin review\n---\nbuiltin",
    );

    // Frontmatter name overrides directory name.
    write_file(
        &paths
            .agy_builtin_dir
            .join("skills/antigravity_guide/SKILL.md"),
        "---\nname: antigravity-guide\ndescription: guide\n---\nguide",
    );

    // disable-model-invocation: true MUST stay included (like grill-me).
    write_file(
        &paths.agy_global_config_dir.join("skills/grill-me/SKILL.md"),
        "---\nname: grill-me\ndescription: interview\ndisable-model-invocation: true\n---\nCall grilling",
    );

    // disable-slash-command: true MUST be excluded.
    write_file(
        &paths
            .agy_builtin_dir
            .join("skills/swarm_pane/SKILL.md"),
        "---\nname: swarm_pane\ndisable-slash-command: true\n---\nhidden",
    );

    // Enabled global plugin skill.
    write_file(
        &paths
            .agy_global_config_dir
            .join("plugins/chrome-devtools-plugin/plugin.json"),
        r#"{"name":"chrome-devtools-plugin"}"#,
    );
    write_file(
        &paths
            .agy_global_config_dir
            .join("plugins/chrome-devtools-plugin/skills/chrome-devtools/SKILL.md"),
        "---\nname: chrome-devtools\ndescription: devtools\n---\ndevtools",
    );

    // Plugin disabled via plugin.json stays excluded.
    write_file(
        &paths
            .agy_global_config_dir
            .join("plugins/disabled-plug/plugin.json"),
        r#"{"name":"disabled-plug","disabled":true}"#,
    );
    write_file(
        &paths
            .agy_global_config_dir
            .join("plugins/disabled-plug/skills/should-skip/SKILL.md"),
        "---\nname: should-skip\n---\nskip",
    );

    // Plugin disabled via plugin.json but re-enabled in config.json MUST be included.
    write_file(
        &paths
            .agy_builtin_dir
            .join("plugins/re-enabled/plugin.json"),
        r#"{"name":"re-enabled","disabled":true}"#,
    );
    write_file(
        &paths
            .agy_builtin_dir
            .join("plugins/re-enabled/skills/builtin-plug-skill/SKILL.md"),
        "---\nname: builtin-plug-skill\n---\nok",
    );
    write_file(
        &paths.agy_global_config_dir.join("config.json"),
        r#"{"plugins":{"re-enabled":{"enabled":true},"chrome-devtools-plugin":{"enabled":true}}}"#,
    );

    // Custom workflows / commands.
    write_file(
        &repo.join(".agents/workflows/deploy.md"),
        "---\ndescription: deploy app\n---\nrun deploy",
    );
    write_file(
        &paths.agy_global_config_dir.join("workflows/release.md"),
        "---\ndescription: release\n---\nrun release",
    );

    // Symlinked global skill directory.
    #[cfg(unix)]
    {
        let external = dir.path().join("external-linked-skill");
        write_file(
            &external.join("SKILL.md"),
            "---\nname: linked-skill\ndescription: symlinked\n---\nok",
        );
        fs::create_dir_all(paths.agy_global_config_dir.join("skills")).unwrap();
        std::os::unix::fs::symlink(
            &external,
            paths.agy_global_config_dir.join("skills/linked-skill"),
        )
        .unwrap();
    }

    let entries = discover_agy_skills(&subdir, &paths);
    let find = |name: &str| entries.iter().find(|e| e.name == name);

    let review = find("code-review").expect("code-review present");
    assert_eq!(review.source, SkillSource::Project);
    assert_eq!(review.slash_command, "/code-review");
    assert_eq!(review.kind, SkillKind::Skill);

    let guide = find("antigravity-guide").expect("frontmatter name override");
    assert_eq!(guide.source, SkillSource::Builtin);
    assert_eq!(guide.slash_command, "/antigravity-guide");

    assert!(find("grill-me").is_some(), "disable-model-invocation stays");
    assert!(
        find("swarm_pane").is_none(),
        "disable-slash-command excluded"
    );

    let devtools = find("chrome-devtools").expect("plugin skill present");
    assert_eq!(devtools.source, SkillSource::Plugin);
    assert_eq!(devtools.slash_command, "/chrome-devtools");

    assert!(find("should-skip").is_none(), "disabled plugin excluded");
    assert!(
        find("builtin-plug-skill").is_some(),
        "config.json re-enabled builtin plugin"
    );

    let deploy = find("deploy").expect("project workflow command");
    assert_eq!(deploy.kind, SkillKind::Command);
    assert_eq!(deploy.source, SkillSource::Project);
    assert_eq!(deploy.slash_command, "/deploy");

    let release = find("release").expect("global workflow command");
    assert_eq!(release.kind, SkillKind::Command);
    assert_eq!(release.source, SkillSource::Global);
    assert_eq!(release.slash_command, "/release");

    #[cfg(unix)]
    assert!(find("linked-skill").is_some(), "symlinked skill discovered");
}

#[test]
fn omp_discovery_respects_precedence_disabled_providers_and_command_syntax() {
    let dir = tempfile::tempdir().unwrap();
    let paths = empty_paths(dir.path());
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();

    // Disable claude provider; keep agents enabled.
    write_file(
        &paths.omp_agent_dir.join("config.yml"),
        "theme:\n  dark: sakura\ndisabledProviders:\n  - claude\n  - opencode\n",
    );

    // Native project overrides native global.
    write_file(
        &repo.join(".omp/skills/tdd/SKILL.md"),
        "---\nname: tdd\ndescription: project tdd\n---\nok",
    );
    write_file(
        &paths.omp_agent_dir.join("skills/tdd/SKILL.md"),
        "---\nname: tdd\ndescription: global tdd\n---\nok",
    );

    // enabled: false MUST be skipped.
    write_file(
        &paths.omp_agent_dir.join("skills/disabled-skill/SKILL.md"),
        "---\nname: disabled-skill\nenabled: false\n---\nno",
    );

    // Global skill and custom file command.
    write_file(
        &paths.omp_agent_dir.join("skills/grill-me/SKILL.md"),
        "---\nname: grill-me\ndisable-model-invocation: true\n---\nok",
    );
    write_file(
        &paths.omp_agent_dir.join("commands/mergeit.md"),
        "---\ndescription: merge PR\n---\nmerge",
    );
    write_file(
        &repo.join(".omp/commands/ship.md"),
        "---\ndescription: ship it\n---\nship",
    );

    // OMP extension / plugin skill.
    write_file(
        &paths
            .omp_agent_dir
            .join("extensions/my-ext/skills/ext-skill/SKILL.md"),
        "---\nname: ext-skill\n---\nok",
    );

    // Secondary provider: agents (enabled) vs claude (disabled).
    write_file(
        &repo.join(".agents/skills/shared-agent-skill/SKILL.md"),
        "---\nname: shared-agent-skill\n---\nok",
    );
    write_file(
        &repo.join(".claude/skills/claude-only/SKILL.md"),
        "---\nname: claude-only\n---\nok",
    );

    // Managed skill.
    write_file(
        &paths
            .omp_agent_dir
            .join("managed-skills/auto-skill/SKILL.md"),
        "---\nname: auto-skill\n---\nok",
    );

    let entries = discover_omp_skills(&repo, &paths);
    let via_dispatch = discover_skills(WorkerCli::Omp, &repo, &paths);
    assert_eq!(entries, via_dispatch);

    let find = |name: &str| entries.iter().find(|e| e.name == name);

    let tdd = find("tdd").expect("tdd present");
    assert_eq!(tdd.source, SkillSource::Project);
    assert_eq!(tdd.slash_command, "/skill:tdd");
    assert_eq!(tdd.kind, SkillKind::Skill);

    assert!(find("disabled-skill").is_none());

    let grill = find("grill-me").expect("grill-me present");
    assert_eq!(grill.slash_command, "/skill:grill-me");

    let mergeit = find("mergeit").expect("mergeit command present");
    assert_eq!(mergeit.kind, SkillKind::Command);
    assert_eq!(mergeit.source, SkillSource::Global);
    assert_eq!(mergeit.slash_command, "/mergeit");

    let ship = find("ship").expect("project command present");
    assert_eq!(ship.kind, SkillKind::Command);
    assert_eq!(ship.source, SkillSource::Project);
    assert_eq!(ship.slash_command, "/ship");

    let ext = find("ext-skill").expect("extension skill present");
    assert_eq!(ext.source, SkillSource::Plugin);
    assert_eq!(ext.slash_command, "/skill:ext-skill");

    assert!(
        find("shared-agent-skill").is_some(),
        "agents provider enabled"
    );
    assert!(
        find("claude-only").is_none(),
        "claude provider disabled in config.yml"
    );

    let managed = find("auto-skill").expect("managed skill present");
    assert_eq!(managed.source, SkillSource::Builtin);
    assert_eq!(managed.slash_command, "/skill:auto-skill");
}

#[test]
fn fuzzy_matching_and_invocation_formatting_handle_spoken_queries() {
    assert_eq!(normalize_skill_key("Grill Me"), "grillme");
    assert_eq!(normalize_skill_key("/grill-me"), "grillme");
    assert_eq!(normalize_skill_key("/skill:grill_me"), "grillme");

    let entries = vec![
        make_entry("grill-me", "/grill-me", SkillKind::Skill),
        make_entry("grilling", "/grilling", SkillKind::Skill),
        make_entry("code-review", "/code-review", SkillKind::Skill),
        make_entry("mergeit", "/mergeit", SkillKind::Command),
    ];

    // Exact normalized matches (even with spaces/case/prefixes).
    for q in ["Grill Me", "grillme", "/grill-me", "skill:grill_me"] {
        match match_skill(q, &entries) {
            SkillMatchOutcome::Matched { entry, exact, .. } => {
                assert!(exact, "expected exact match for {q}");
                assert_eq!(entry.name, "grill-me");
            }
            other => panic!("expected Matched(grill-me) for {q}, got {other:?}"),
        }
    }

    // High-confidence unique typo.
    match match_skill("code-reveiw", &entries) {
        SkillMatchOutcome::Matched { entry, exact, .. } => {
            assert!(!exact);
            assert_eq!(entry.name, "code-review");
        }
        other => panic!("expected fuzzy Matched(code-review), got {other:?}"),
    }

    // Ambiguous query returns close suggestions without auto-dispatching.
    match match_skill("grill", &entries) {
        SkillMatchOutcome::Ambiguous { suggestions } => {
            let names: Vec<&str> = suggestions.iter().map(|s| s.name.as_str()).collect();
            assert!(names.contains(&"grill-me"));
            assert!(names.contains(&"grilling"));
        }
        other => panic!("expected Ambiguous for 'grill', got {other:?}"),
    }

    // Moderate STT typo surfaces grill-me first without mis-dispatching to grilling.
    match match_skill("gril mi", &entries) {
        SkillMatchOutcome::Matched { entry, .. } => {
            assert_eq!(entry.name, "grill-me");
        }
        SkillMatchOutcome::Ambiguous { suggestions } | SkillMatchOutcome::NotFound { suggestions } => {
            assert_eq!(suggestions[0].name, "grill-me");
        }
    }

    // Completely unknown query returns NotFound with empty suggestions.
    match match_skill("zzzz-nonexistent", &entries) {
        SkillMatchOutcome::NotFound { suggestions } => assert!(suggestions.is_empty()),
        other => panic!("expected empty NotFound, got {other:?}"),
    }

    // Formatting invocations with and without prompt.
    let agy_grill = make_entry("grill-me", "/grill-me", SkillKind::Skill);
    assert_eq!(
        format_skill_invocation(&agy_grill, Some("our idea")),
        "/grill-me our idea"
    );
    assert_eq!(format_skill_invocation(&agy_grill, Some("   ")), "/grill-me");
    assert_eq!(format_skill_invocation(&agy_grill, None), "/grill-me");
}
