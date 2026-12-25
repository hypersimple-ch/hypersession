use std::fs;
use std::path::Path;

use hypersession_core::AgentCli;
use hypersession_terminal::{
    ResolvedSkillInvocation, SkillEntry, SkillKind, SkillMatchOutcome, SkillSearchPaths,
    SkillSource, SlashCommandBehavior, discover_agy_skills, discover_omp_skills, discover_skills,
    format_skill_invocation, match_skill, normalize_skill_key, resolve_skill_invocation,
    should_refine_skill_prompt,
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
        aliases: Vec::new(),
        behavior: SlashCommandBehavior::AgentTurn,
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
    let via_dispatch = discover_skills(AgentCli::Omp, &repo, &paths);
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
    assert_eq!(
        format_skill_invocation(&agy_grill, Some("/grill-me our idea")),
        "/grill-me our idea"
    );
    assert_eq!(
        format_skill_invocation(&agy_grill, Some("/grill-me")),
        "/grill-me"
    );
}

#[test]
fn native_commands_aliases_inline_args_and_chaining_work_for_agy_and_omp() {
    let dir = tempfile::tempdir().unwrap();
    let paths = empty_paths(dir.path());
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();

    // Native AGY commands are discovered even when skill directories are empty.
    let agy_entries = discover_agy_skills(&repo, &paths);
    let find_agy = |name: &str| agy_entries.iter().find(|e| e.name == name);

    let btw = find_agy("btw").expect("agy /btw present");
    assert_eq!(btw.behavior, SlashCommandBehavior::SideQuestion);
    assert_eq!(btw.source, SkillSource::Builtin);
    assert!(btw.aliases.iter().any(|a| a == "by-the-way"));
    assert!(btw.aliases.iter().any(|a| a == "side-question"));

    let usage = find_agy("usage").expect("agy /usage present");
    assert_eq!(usage.behavior, SlashCommandBehavior::InstantUi);
    assert!(usage.aliases.iter().any(|a| a == "quota"));

    for cmd in ["browser", "plan", "goal", "boost", "swarm"] {
        assert_eq!(
            find_agy(cmd).unwrap_or_else(|| panic!("missing agy /{cmd}")).behavior,
            SlashCommandBehavior::AgentTurn
        );
    }
    assert_eq!(
        find_agy("compact").expect("agy /compact").behavior,
        SlashCommandBehavior::InstantOrTurnWithPrompt
    );
    let clear = find_agy("clear").expect("agy /clear");
    assert_eq!(clear.behavior, SlashCommandBehavior::InstantUi);
    assert!(clear.aliases.iter().any(|a| a == "new"));
    for cmd in ["copy", "diff", "context"] {
        assert_eq!(
            find_agy(cmd).unwrap_or_else(|| panic!("missing agy /{cmd}")).behavior,
            SlashCommandBehavior::InstantUi
        );
    }

    // Native OMP commands are discovered even when skill directories are empty.
    let omp_entries = discover_omp_skills(&repo, &paths);
    let find_omp = |name: &str| omp_entries.iter().find(|e| e.name == name);
    assert_eq!(
        find_omp("btw").expect("omp /btw").behavior,
        SlashCommandBehavior::SideQuestion
    );
    assert_eq!(
        find_omp("usage").expect("omp /usage").behavior,
        SlashCommandBehavior::InstantUi
    );
    assert_eq!(
        find_omp("diff").expect("omp /diff").behavior,
        SlashCommandBehavior::InstantUi
    );
    assert_eq!(
        find_omp("clear").expect("omp /clear").behavior,
        SlashCommandBehavior::InstantUi
    );
    assert_eq!(
        find_omp("compact").expect("omp /compact").behavior,
        SlashCommandBehavior::InstantOrTurnWithPrompt
    );
    assert_eq!(
        find_omp("plan").expect("omp /plan").behavior,
        SlashCommandBehavior::AgentTurn
    );
    assert_eq!(
        find_omp("tree").expect("omp /tree").behavior,
        SlashCommandBehavior::InstantUi
    );

    // Disk skill sharing a name with a native command is NOT duplicated and inherits aliases/behavior.
    write_file(
        &paths.agy_builtin_dir.join("skills/theme/SKILL.md"),
        "---\nname: theme\n---\nok",
    );
    write_file(
        &paths.agy_builtin_dir.join("skills/plugin/SKILL.md"),
        "---\nname: plugin\n---\nok",
    );
    write_file(
        &paths.agy_global_config_dir.join("skills/grill-me/SKILL.md"),
        "---\nname: grill-me\n---\nok",
    );
    let merged = discover_agy_skills(&repo, &paths);
    assert_eq!(merged.iter().filter(|e| e.slash_command == "/theme").count(), 1);
    assert_eq!(merged.iter().filter(|e| e.slash_command == "/plugin").count(), 1);
    assert_eq!(merged.iter().filter(|e| e.slash_command == "/grill-me").count(), 1);
    let theme = merged.iter().find(|e| e.slash_command == "/theme").unwrap();
    assert_eq!(theme.kind, SkillKind::Skill);
    assert_eq!(theme.behavior, SlashCommandBehavior::InstantOrTurnWithPrompt);
    let plugin = merged.iter().find(|e| e.slash_command == "/plugin").unwrap();
    assert_eq!(plugin.kind, SkillKind::Skill);
    assert_eq!(plugin.behavior, SlashCommandBehavior::InstantUi);
    assert!(plugin.aliases.iter().any(|a| a == "plugins"));

    // Alias matching works and primary name wins on collision.
    for (q, expected) in [
        ("by-the-way", "btw"),
        ("by the way", "btw"),
        ("quota", "usage"),
        ("undo", "rewind"),
        ("settings", "config"),
    ] {
        match match_skill(q, &merged) {
            SkillMatchOutcome::Matched { entry, exact, .. } => {
                assert!(exact, "expected exact alias match for {q}");
                assert_eq!(entry.name, expected);
            }
            other => panic!("expected Matched({expected}) for {q}, got {other:?}"),
        }
    }
    let collision = vec![
        SkillEntry {
            name: "quota".into(),
            slash_command: "/quota".into(),
            kind: SkillKind::Command,
            source: SkillSource::Project,
            path: "/tmp/quota.md".into(),
            aliases: vec![],
            behavior: SlashCommandBehavior::AgentTurn,
        },
        SkillEntry {
            name: "usage".into(),
            slash_command: "/usage".into(),
            kind: SkillKind::Command,
            source: SkillSource::Builtin,
            path: "/tmp/usage.md".into(),
            aliases: vec!["quota".into()],
            behavior: SlashCommandBehavior::InstantUi,
        },
    ];
    match match_skill("quota", &collision) {
        SkillMatchOutcome::Matched { entry, .. } => assert_eq!(entry.name, "quota"),
        other => panic!("expected primary name 'quota' to win, got {other:?}"),
    }

    // Inline args, deduplication, chaining, swarm board, and compact bare vs prompted.
    match resolve_skill_invocation("/btw where is X", None, &merged) {
        ResolvedSkillInvocation::Matched {
            skill,
            slash_command,
            dispatched_text,
            starts_turn,
            submit_with_enter,
        } => {
            assert_eq!(skill, "btw");
            assert_eq!(slash_command, "/btw");
            assert_eq!(dispatched_text, "/btw where is X");
            assert!(!starts_turn);
            assert!(submit_with_enter);
        }
        other => panic!("unexpected {other:?}"),
    }
    match resolve_skill_invocation("btw where is X", None, &merged) {
        ResolvedSkillInvocation::Matched { dispatched_text, submit_with_enter, .. } => {
            assert_eq!(dispatched_text, "/btw where is X");
            assert!(submit_with_enter);
        }
        other => panic!("unexpected {other:?}"),
    }
    match resolve_skill_invocation("by the way where is X", None, &merged) {
        ResolvedSkillInvocation::Matched { dispatched_text, submit_with_enter, .. } => {
            assert_eq!(dispatched_text, "/btw where is X");
            assert!(submit_with_enter);
        }
        other => panic!("unexpected {other:?}"),
    }
    match resolve_skill_invocation("/copy btw", None, &merged) {
        ResolvedSkillInvocation::Matched { dispatched_text, starts_turn, submit_with_enter, .. } => {
            assert_eq!(dispatched_text, "/copy btw");
            assert!(!starts_turn);
            assert!(submit_with_enter);
        }
        other => panic!("unexpected {other:?}"),
    }
    match resolve_skill_invocation("/btw", Some("/btw repeated"), &merged) {
        ResolvedSkillInvocation::Matched { dispatched_text, .. } => {
            assert_eq!(dispatched_text, "/btw repeated");
        }
        other => panic!("unexpected {other:?}"),
    }
    match resolve_skill_invocation("/plan /grill-me fix auth", None, &merged) {
        ResolvedSkillInvocation::Matched {
            slash_command,
            dispatched_text,
            starts_turn,
            submit_with_enter,
            ..
        } => {
            assert_eq!(slash_command, "/plan /grill-me");
            assert_eq!(dispatched_text, "/plan /grill-me fix auth");
            assert!(starts_turn);
            assert!(!submit_with_enter);
        }
        other => panic!("unexpected {other:?}"),
    }
    match resolve_skill_invocation("/swarm", Some("board"), &merged) {
        ResolvedSkillInvocation::Matched { starts_turn, submit_with_enter, dispatched_text, .. } => {
            assert_eq!(dispatched_text, "/swarm board");
            assert!(!starts_turn);
            assert!(submit_with_enter);
        }
        other => panic!("unexpected {other:?}"),
    }
    match resolve_skill_invocation("/swarm", Some("build feature"), &merged) {
        ResolvedSkillInvocation::Matched { starts_turn, submit_with_enter, .. } => {
            assert!(starts_turn);
            assert!(!submit_with_enter);
        }
        other => panic!("unexpected {other:?}"),
    }
    match resolve_skill_invocation("/compact", None, &merged) {
        ResolvedSkillInvocation::Matched { starts_turn, submit_with_enter, .. } => {
            assert!(!starts_turn);
            assert!(submit_with_enter);
        }
        other => panic!("unexpected {other:?}"),
    }
    match resolve_skill_invocation("/compact", Some("continue with tests"), &merged) {
        ResolvedSkillInvocation::Matched { starts_turn, submit_with_enter, .. } => {
            assert!(starts_turn);
            assert!(!submit_with_enter);
        }
        other => panic!("unexpected {other:?}"),
    }

    // Multi-word fuzzy queries without exact prefix do NOT falsely split.
    let fuzzy_entries = vec![
        make_entry("code-review", "/code-review", SkillKind::Skill),
        make_entry("codebase-design", "/codebase-design", SkillKind::Skill),
        make_entry(
            "improve-codebase-architecture",
            "/improve-codebase-architecture",
            SkillKind::Skill,
        ),
    ];
    match resolve_skill_invocation("codebase architecture review", None, &fuzzy_entries) {
        ResolvedSkillInvocation::NotFound { suggestions } => {
            assert!(!suggestions.is_empty());
        }
        other => panic!("expected NotFound with suggestions, got {other:?}"),
    }

    // should_refine_skill_prompt checks.
    assert!(should_refine_skill_prompt("/btw", "where is X"));
    assert!(should_refine_skill_prompt("/plan", "refactor auth"));
    assert!(should_refine_skill_prompt("/browser", "check localhost"));
    assert!(should_refine_skill_prompt("/compact", "keep schema findings"));
    assert!(should_refine_skill_prompt("grill-me", "design API"));
    assert!(should_refine_skill_prompt("merge", "now"));
    assert!(!should_refine_skill_prompt("/copy", "btw"));
    assert!(!should_refine_skill_prompt("/thinking", "off"));
    assert!(!should_refine_skill_prompt("/skills", "reload"));
    assert!(!should_refine_skill_prompt("/swarm", "board"));
    assert!(!should_refine_skill_prompt("/usage", "now"));
}
