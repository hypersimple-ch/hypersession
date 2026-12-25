use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use hypersession_core::{
    AgentCli, AppConfig, CtlRequest, CtlResponse, DEFAULT_TUI_FOCUS_SHORTCUT, MAX_LOG_FILE_BYTES,
    RotatingLogFile, RuntimeFrontend, Store, VoiceProvider, default_chrome_socket_path,
    default_db_path, default_socket_path, legacy_dotenv_paths, log_path_for_db,
};
use hypersession_daemon::{
    DaemonRuntime, RECONCILE_INTERVAL, send_ctl_request, start_ctl_server,
};
use hypersession_orchestrator::{
    HarnessConfig, OrchestratorController, OrchestratorHarness, PromptProfile,
    UltraBriefBilingualProfile,
};
use hypersession_terminal::{
    AgentBackend, ChromeBrowserBackend, DiscoveryPaths, HookEnv, HyprlandCompositor,
    InstallOptions, KittyAgentBackend, KittyOmpTransport, RunAgentEnv, TuiFocusController,
    TuiWindowTarget, apply_tui_focus_shortcut, handle_agy_hook, install, run_agent,
    run_chrome_host_bridge,
};
use hypersession_tools::builtin_tool_registry;
use hypersession_tui::run_tui;
use hypersession_voice::{
    ElevenLabsRealtimeModel, GeminiLiveModel, OpenAiRealtimeModel, ProviderEndpointConfig,
    RealtimeModel,
};
use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info};

#[derive(Parser, Debug)]
#[command(name = "hypersession", about = "Voice-first coding-agent coordinator")]
struct Cli {
    /// Run the runtime without launching the TUI.
    #[arg(long)]
    headless: bool,

    /// Override Unix control socket path.
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    /// Override SQLite database path.
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Send a control command to the running hypersession instance.
    Ctl {
        #[arg(value_enum)]
        action: CtlAction,

        /// Optional Agent ID or name for `restore`.
        agent: Option<String>,

        /// Optional provider override for `switch-provider`.
        #[arg(long, value_enum)]
        provider: Option<ProviderArg>,

        /// Restore all Interrupted Agents (for `restore`).
        #[arg(long)]
        all: bool,

        /// Reopen in Idle without continuing the interrupted turn (for `restore`).
        #[arg(long)]
        no_continue_turn: bool,

        /// Optional explicit prompt when restoring a turn (for `restore`).
        #[arg(long)]
        prompt: Option<String>,

        /// Do not shift logical or visual Focus to the restored Agent (for `restore`).
        #[arg(long)]
        no_focus: bool,
    },
    /// Receive CLI hook events synchronously without heavy runtime initialization.
    Hook {
        /// Hook source CLI (e.g. agy).
        source: String,
    },
    /// Run a CLI agent synchronously without Tokio, tracking voluntary vs unexpected exits.
    RunAgent {
        /// Agent CLI being wrapped.
        #[arg(long, value_enum)]
        cli: RunAgentCliArg,

        /// Command and arguments to execute.
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Install Hypersession hooks and extensions, and print hotkey snippets.
    Install,
    /// Bridge Chrome Native Messaging stdio to the daemon's Unix socket.
    ChromeHost {
        /// Override Chrome bridge Unix socket path.
        #[arg(long)]
        chrome_socket: Option<PathBuf>,
    },
}

#[derive(ValueEnum, Clone, Copy, Debug)]
enum RunAgentCliArg {
    Agy,
    Omp,
}

impl From<RunAgentCliArg> for AgentCli {
    fn from(value: RunAgentCliArg) -> Self {
        match value {
            RunAgentCliArg::Agy => AgentCli::Agy,
            RunAgentCliArg::Omp => AgentCli::Omp,
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug)]
enum CtlAction {
    Status,
    Mute,
    Unmute,
    ToggleMute,
    PttDown,
    PttUp,
    PttToggle,
    ToggleVoice,
    TogglePause,
    SwitchProvider,
    FocusTui,
    ListStopped,
    Restore,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
enum ProviderArg {
    Elevenlabs,
    Openai,
    Gemini,
}

impl From<ProviderArg> for VoiceProvider {
    fn from(value: ProviderArg) -> Self {
        match value {
            ProviderArg::Elevenlabs => VoiceProvider::Elevenlabs,
            ProviderArg::Openai => VoiceProvider::Openai,
            ProviderArg::Gemini => VoiceProvider::Gemini,
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Fast synchronous hook path: never initialize Tokio, tracing, or AppConfig.
    if let Some(Commands::Hook { source }) = &cli.command {
        if source == "agy" {
            let mut stdin_buf = String::new();
            let _ = io::Read::read_to_string(&mut io::stdin(), &mut stdin_buf);
            let mut env = HookEnv::from_process();
            if let Some(socket) = cli.socket {
                env.daemon_socket = socket;
            }
            let out = handle_agy_hook(&stdin_buf, &env);
            println!("{out}");
            return Ok(());
        }
        println!("{{}}");
        return Ok(());
    }

    // Fast synchronous wrapper path: never initialize Tokio, tracing, or AppConfig.
    if let Some(Commands::RunAgent { cli: agent_cli, cmd }) = cli.command {
        let mut env = RunAgentEnv::from_process(agent_cli.into());
        if let Some(socket) = cli.socket {
            env.daemon_socket = socket;
        }
        let code = run_agent(&cmd, &env).map_err(|err| anyhow::anyhow!(err))?;
        std::process::exit(code);
    }

    // Lightweight Native Messaging bridge: current-thread Tokio runtime, no stdout tracing.
    if let Some(Commands::ChromeHost { chrome_socket }) = cli.command {
        let socket_path = chrome_socket
            .or_else(|| {
                std::env::var_os("HYPERSESSION_CHROME_SOCKET")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| {
                default_chrome_socket_path(std::env::var("XDG_RUNTIME_DIR").ok().as_deref())
            });
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .context("failed to start chrome-host runtime")?;
        return rt
            .block_on(run_chrome_host_bridge(
                &socket_path,
                tokio::io::stdin(),
                tokio::io::stdout(),
            ))
            .context("chrome-host bridge failed");
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to start async runtime")?;
    rt.block_on(async_main(cli))
}

fn default_env_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"))
}

fn init_tui_file_logging(log_path: &Path, env_filter: tracing_subscriber::EnvFilter) {
    let Ok(writer) = RotatingLogFile::open(log_path, MAX_LOG_FILE_BYTES) else {
        return;
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_ansi(false)
        .with_writer(Mutex::new(writer))
        .try_init();
}

async fn async_main(cli: Cli) -> Result<()> {
    if cli.headless || cli.command.is_some() {
        tracing_subscriber::fmt()
            .with_env_filter(default_env_filter())
            .with_writer(io::stderr)
            .init();
    }

    let socket_path = cli.socket.unwrap_or_else(|| {
        default_socket_path(std::env::var("XDG_RUNTIME_DIR").ok().as_deref())
    });

    match cli.command {
        Some(Commands::Ctl {
            action,
            agent,
            provider,
            all,
            no_continue_turn,
            prompt,
            no_focus,
        }) => {
            let req = match action {
                CtlAction::Status => CtlRequest::Status,
                CtlAction::Mute => CtlRequest::Mute,
                CtlAction::Unmute => CtlRequest::Unmute,
                CtlAction::ToggleMute => CtlRequest::ToggleMute,
                CtlAction::PttDown => CtlRequest::PttDown,
                CtlAction::PttUp => CtlRequest::PttUp,
                CtlAction::PttToggle => CtlRequest::PttToggle,
                CtlAction::ToggleVoice => CtlRequest::ToggleVoice,
                CtlAction::TogglePause => CtlRequest::TogglePause,
                CtlAction::SwitchProvider => CtlRequest::SwitchProvider {
                    provider: provider.map(Into::into),
                },
                CtlAction::FocusTui => CtlRequest::FocusTui,
                CtlAction::ListStopped => CtlRequest::ListStopped,
                CtlAction::Restore => CtlRequest::Restore {
                    agent,
                    all,
                    resume_turn: no_continue_turn.then_some(false),
                    prompt,
                    focus: no_focus.then_some(false),
                },
            };
            let resp = send_ctl_request(&socket_path, &req)
                .await
                .with_context(|| format!("failed to contact {}", socket_path.display()))?;
            println!("{}", serde_json::to_string(&resp)?);
            if let CtlResponse::Err { error } = resp {
                bail!(error);
            }
            Ok(())
        }
        Some(Commands::Hook { .. }) => unreachable!("handled synchronously in main"),
        Some(Commands::RunAgent { .. }) => unreachable!("handled synchronously in main"),
        Some(Commands::ChromeHost { .. }) => unreachable!("handled in lightweight runtime in main"),
        Some(Commands::Install) => {
            let db_path = cli.db.unwrap_or_else(|| {
                default_db_path(
                    std::env::var("XDG_STATE_HOME").ok().as_deref(),
                    std::env::var("HOME").ok().as_deref(),
                )
            });
            let shortcut = Store::open(&db_path)
                .ok()
                .and_then(|store| store.load_settings(&db_path, &socket_path).ok().flatten())
                .map(|cfg| cfg.tui_focus_shortcut)
                .unwrap_or_else(|| DEFAULT_TUI_FOCUS_SHORTCUT.to_string());
            let mut opts =
                InstallOptions::default_options(None).map_err(|err| anyhow::anyhow!(err))?;
            opts.tui_focus_shortcut = shortcut;
            let report = install(&opts).map_err(|err| anyhow::anyhow!(err))?;
            println!("Updated agy hooks: {}", report.hooks_path.display());
            println!(
                "Installed omp extension: {}",
                report.omp_extension_path.display()
            );
            if let Some(kitty_conf) = &report.kitty_conf_path {
                println!("Installed Kitty config: {}", kitty_conf.display());
            }
            if let Some(hypr_lua) = &report.hypr_keybinds_path {
                println!("Updated Hyprland keybinds: {}", hypr_lua.display());
            }
            if let Some(ext_dir) = &report.chrome_extension_dir {
                println!("Installed Chrome extension: {}", ext_dir.display());
            }
            if let Some(script_path) = &report.chrome_native_host_script_path {
                println!(
                    "Installed Chrome native host wrapper: {}",
                    script_path.display()
                );
            }
            if let Some(host_manifest) = &report.chrome_native_host_manifest_path {
                println!(
                    "Installed Chrome native host manifest: {}",
                    host_manifest.display()
                );
            }
            if let (Some(ext_dir), Some(ext_id)) =
                (&report.chrome_extension_dir, &report.chrome_extension_id)
            {
                println!(
                    "\nChrome extension setup (one time):\n  1. Open chrome://extensions in Chrome.\n  2. Enable Developer mode.\n  3. Click \"Load unpacked\" and select: {}\n  Expected extension ID: {ext_id}",
                    ext_dir.display()
                );
            }
            println!("\n{}", report.kitty_snippets);
            println!("\n{}", report.compositor_snippets);
            println!("\n{}", report.shell_wrapper_snippet);
            Ok(())
        }
        None => {
            let db_path = cli.db.unwrap_or_else(|| {
                default_db_path(
                    std::env::var("XDG_STATE_HOME").ok().as_deref(),
                    std::env::var("HOME").ok().as_deref(),
                )
            });
            if !cli.headless {
                let log_path = log_path_for_db(&db_path);
                init_tui_file_logging(&log_path, default_env_filter());
            }
            run_daemon(db_path, socket_path, cli.headless).await
        }
    }
}

fn build_realtime_models(config: &AppConfig) -> HashMap<VoiceProvider, Arc<dyn RealtimeModel>> {
    let mut models: HashMap<VoiceProvider, Arc<dyn RealtimeModel>> = HashMap::new();
    models.insert(
        VoiceProvider::Elevenlabs,
        Arc::new(ElevenLabsRealtimeModel::new(
            ProviderEndpointConfig::from_app_config(config, VoiceProvider::Elevenlabs),
        )),
    );
    models.insert(
        VoiceProvider::Openai,
        Arc::new(OpenAiRealtimeModel::new(
            ProviderEndpointConfig::from_app_config(config, VoiceProvider::Openai),
        )),
    );
    models.insert(
        VoiceProvider::Gemini,
        Arc::new(GeminiLiveModel::new(
            ProviderEndpointConfig::from_app_config(config, VoiceProvider::Gemini),
        )),
    );
    models
}

async fn run_daemon(db_path: PathBuf, socket_path: PathBuf, headless: bool) -> Result<()> {
    let store = Arc::new(
        Store::open(&db_path)
            .with_context(|| format!("failed to open SQLite DB at {}", db_path.display()))?,
    );
    let process_env: HashMap<String, String> = std::env::vars().collect();
    let config = AppConfig::bootstrap_from_store(
        &store,
        db_path,
        socket_path,
        &legacy_dotenv_paths(),
        &process_env,
    )
    .context("failed to bootstrap configuration from SQLite")?;
    let transport = Arc::new(KittyOmpTransport::new());
    let backend: Arc<dyn AgentBackend> = Arc::new(KittyAgentBackend::new(
        transport.clone(),
        DiscoveryPaths::default_paths(),
    ));
    let runtime = Arc::new(DaemonRuntime::with_backend(&config, store, backend));
    let browser = Arc::new(ChromeBrowserBackend::new(
        Arc::new(HyprlandCompositor::new()),
        config.chrome_bin.clone(),
    ));
    let chrome_bridge = browser
        .start_bridge(config.chrome_socket_path.clone())
        .await
        .with_context(|| {
            format!(
                "failed to bind Chrome bridge socket at {}",
                config.chrome_socket_path.display()
            )
        })?;
    runtime.set_browser_backend(browser);
    if !headless {
        runtime.set_tui_window(Some(TuiWindowTarget::from_env()));
        runtime.set_tui_focus_controller(Some(Arc::new(TuiFocusController::new(transport))));
        runtime.set_shortcut_sync(Arc::new(|shortcut| {
            apply_tui_focus_shortcut(shortcut, None)
                .map(|_| ())
                .map_err(|err| err.to_string())
        }));
    }
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let models = build_realtime_models(&config);
    let profile: Arc<dyn PromptProfile> = Arc::new(UltraBriefBilingualProfile);
    let harness_cfg = HarnessConfig {
        initial_provider: config.voice_provider,
        idle_sleep_ms: config.voice_idle_sleep_ms,
        idle_check_interval: Duration::from_millis(500),
        auto_connect: false,
        enable_audio_io: true,
    };
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry.clone(),
        models,
        profile,
        harness_cfg,
    )
    .spawn();
    let reconcile = runtime.spawn_reconcile_loop(RECONCILE_INTERVAL);
    let server = start_ctl_server(config.socket_path.clone(), runtime.clone())
        .await
        .map_err(|err| anyhow::anyhow!(err))?;

    info!(
        socket = %config.socket_path.display(),
        chrome_socket = %config.chrome_socket_path.display(),
        db = %config.db_path.display(),
        provider = config.voice_provider.as_str(),
        headless,
        "hypersession runtime started"
    );

    let res = if headless {
        run_headless().await
    } else {
        let frontend: Arc<dyn RuntimeFrontend> = Arc::new(OrchestratorController::with_paths(
            runtime.clone(),
            registry,
            config.db_path.clone(),
            config.socket_path.clone(),
        ));
        run_tui(frontend).await.map_err(Into::into)
    };

    chrome_bridge.shutdown().await;
    server.shutdown().await;
    harness.shutdown().await;
    reconcile.shutdown().await;
    if let Err(err) = &res {
        error!(%err, "hypersession exited with error");
    }
    res
}

async fn run_headless() -> Result<()> {
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = sigint.recv() => {
            info!("received SIGINT, shutting down");
        }
        _ = sigterm.recv() => {
            info!("received SIGTERM, shutting down");
        }
    }
    Ok(())
}
