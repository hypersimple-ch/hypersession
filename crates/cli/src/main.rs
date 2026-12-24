use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use hypersession_core::{
    AppConfig, CtlRequest, CtlResponse, RuntimeFrontend, Store, VoiceProvider,
};
use hypersession_daemon::{
    DaemonRuntime, RECONCILE_INTERVAL, send_ctl_request, start_ctl_server,
};
use hypersession_orchestrator::{
    HarnessConfig, OrchestratorController, OrchestratorHarness, PromptProfile,
    UltraBriefBilingualProfile,
};
use hypersession_terminal::{
    DiscoveryPaths, HookEnv, InstallOptions, KittyOmpTransport, KittyWorkerBackend, WorkerBackend,
    handle_agy_hook, install,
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

        /// Optional provider override for `switch-provider`.
        #[arg(long, value_enum)]
        provider: Option<ProviderArg>,
    },
    /// Receive CLI hook events synchronously without heavy runtime initialization.
    Hook {
        /// Hook source CLI (e.g. agy).
        source: String,
    },
    /// Install Hypersession hooks and extensions, and print hotkey snippets.
    Install,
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
    SwitchProvider,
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

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to start async runtime")?;
    rt.block_on(async_main(cli))
}

async fn async_main(cli: Cli) -> Result<()> {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    if cli.headless || cli.command.is_some() {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_writer(io::stderr)
            .init();
    }

    let mut config = AppConfig::load().context("failed to load configuration")?;
    if let Some(socket) = cli.socket {
        config.socket_path = socket;
    }
    if let Some(db) = cli.db {
        config.db_path = db;
    }

    match cli.command {
        Some(Commands::Ctl { action, provider }) => {
            let req = match action {
                CtlAction::Status => CtlRequest::Status,
                CtlAction::Mute => CtlRequest::Mute,
                CtlAction::Unmute => CtlRequest::Unmute,
                CtlAction::ToggleMute => CtlRequest::ToggleMute,
                CtlAction::PttDown => CtlRequest::PttDown,
                CtlAction::PttUp => CtlRequest::PttUp,
                CtlAction::PttToggle => CtlRequest::PttToggle,
                CtlAction::ToggleVoice => CtlRequest::ToggleVoice,
                CtlAction::SwitchProvider => CtlRequest::SwitchProvider {
                    provider: provider.map(Into::into),
                },
            };
            let resp = send_ctl_request(&config.socket_path, &req)
                .await
                .with_context(|| format!("failed to contact {}", config.socket_path.display()))?;
            println!("{}", serde_json::to_string(&resp)?);
            if let CtlResponse::Err { error } = resp {
                bail!(error);
            }
            Ok(())
        }
        Some(Commands::Hook { .. }) => unreachable!("handled synchronously in main"),
        Some(Commands::Install) => {
            let opts =
                InstallOptions::default_options(None).map_err(|err| anyhow::anyhow!(err))?;
            let report = install(&opts).map_err(|err| anyhow::anyhow!(err))?;
            println!("Updated agy hooks: {}", report.hooks_path.display());
            println!(
                "Installed omp extension: {}",
                report.omp_extension_path.display()
            );
            println!("\n{}", report.kitty_snippets);
            println!("\n{}", report.compositor_snippets);
            Ok(())
        }
        None => run_daemon(config, cli.headless).await,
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

async fn run_daemon(config: AppConfig, headless: bool) -> Result<()> {
    let store = Arc::new(
        Store::open(&config.db_path)
            .with_context(|| format!("failed to open SQLite DB at {}", config.db_path.display()))?,
    );
    let backend: Arc<dyn WorkerBackend> = Arc::new(KittyWorkerBackend::new(
        Arc::new(KittyOmpTransport::new()),
        DiscoveryPaths::default_paths(),
    ));
    let runtime = Arc::new(DaemonRuntime::with_backend(&config, store, backend));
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
        db = %config.db_path.display(),
        provider = config.voice_provider.as_str(),
        headless,
        "hypersession runtime started"
    );

    let res = if headless {
        run_headless().await
    } else {
        let frontend: Arc<dyn RuntimeFrontend> =
            Arc::new(OrchestratorController::new(runtime.clone(), registry));
        run_tui(frontend).await.map_err(Into::into)
    };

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
