use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use crossterm::event::{Event, EventStream};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use hypersession_cli::tui::{
    KeyAction, SettingsKeyOutcome, SettingsState, SpawnForm, TuiState, handle_key_event,
    handle_settings_key_event, handle_spawn_key_event, render_snapshot_with_state,
};
use hypersession_core::{
    AppConfig, CtlRequest, CtlResponse, Store, VoiceProvider, default_db_path, default_socket_path,
    legacy_dotenv_paths,
};
use hypersession_daemon::{
    CreateWorkerParams, DaemonRuntime, RECONCILE_INTERVAL, VoiceBridge, VoiceBridgeConfig,
    send_ctl_request, start_ctl_server,
};
use hypersession_terminal::{HookEnv, InstallOptions, handle_agy_hook, install};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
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

    let socket_path = cli.socket.unwrap_or_else(|| {
        default_socket_path(std::env::var("XDG_RUNTIME_DIR").ok().as_deref())
    });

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
        Some(Commands::Install) => {
            let opts = InstallOptions::default_options(None)
                .map_err(|err| anyhow::anyhow!(err))?;
            let report = install(&opts).map_err(|err| anyhow::anyhow!(err))?;
            println!("Updated agy hooks: {}", report.hooks_path.display());
            println!("Installed omp extension: {}", report.omp_extension_path.display());
            println!("\n{}", report.kitty_snippets);
            println!("\n{}", report.compositor_snippets);
            Ok(())
        }
        None => {
            let db_path = cli.db.unwrap_or_else(|| {
                default_db_path(
                    std::env::var("XDG_STATE_HOME").ok().as_deref(),
                    std::env::var("HOME").ok().as_deref(),
                )
            });
            run_daemon(db_path, socket_path, cli.headless).await
        }
    }
}

async fn run_daemon(db_path: PathBuf, socket_path: PathBuf, headless: bool) -> Result<()> {
    let store = Arc::new(
        Store::open(&db_path)
            .with_context(|| format!("failed to open SQLite DB at {}", db_path.display()))?,
    );
    let process_env: std::collections::HashMap<String, String> = std::env::vars().collect();
    let config = AppConfig::bootstrap_from_store(
        &store,
        db_path,
        socket_path,
        &legacy_dotenv_paths(),
        &process_env,
    )
    .context("failed to bootstrap configuration from SQLite")?;
    let runtime = Arc::new(DaemonRuntime::new(&config, store));
    let voice_bridge = VoiceBridge::new(runtime.clone(), VoiceBridgeConfig::from_app_config(&config))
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
        run_tui(runtime.clone(), config.clone()).await
    };

    server.shutdown().await;
    voice_bridge.shutdown().await;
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

async fn run_tui(runtime: Arc<DaemonRuntime>, startup_config: AppConfig) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut rev_rx = runtime.subscribe();
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut tui_state = TuiState::default();

    let res: Result<()> = async {
        loop {
            let snapshot = runtime.snapshot();
            tui_state.clamp(snapshot.workers.len());
            terminal.draw(|frame| render_snapshot_with_state(frame, &snapshot, &tui_state))?;

            tokio::select! {
                _ = sigint.recv() => break,
                _ = sigterm.recv() => break,
                _ = tick.tick() => {}
                _ = rev_rx.changed() => {}
                maybe_ev = events.next() => {
                    match maybe_ev {
                        Some(Ok(Event::Key(key))) => {
                            if let Some(settings) = tui_state.settings.as_mut() {
                                match handle_settings_key_event(settings, key) {
                                    SettingsKeyOutcome::Continue => {}
                                    SettingsKeyOutcome::Cancel => {
                                        tui_state.settings = None;
                                        tui_state.status_notice = None;
                                    }
                                    SettingsKeyOutcome::Save(new_cfg, notice) => {
                                        match runtime.store().save_settings(&new_cfg) {
                                            Ok(()) => {
                                                tui_state.settings = None;
                                                tui_state.status_notice = Some(notice);
                                            }
                                            Err(err) => {
                                                error!(%err, "failed to save settings to SQLite");
                                                settings.error =
                                                    Some(format!("Save error: {err}"));
                                            }
                                        }
                                    }
                                }
                                continue;
                            }

                            if let Some(form) = tui_state.spawn_form.as_mut() {
                                match handle_spawn_key_event(form, key) {
                                    hypersession_cli::tui::SpawnKeyOutcome::Continue => {}
                                    hypersession_cli::tui::SpawnKeyOutcome::Cancel => {
                                        tui_state.spawn_form = None;
                                        tui_state.status_notice = None;
                                    }
                                    hypersession_cli::tui::SpawnKeyOutcome::Submit(submitted) => {
                                        tui_state.spawn_form = None;
                                        let project = submitted.project.trim().to_string();
                                        if project.is_empty() {
                                            tui_state.status_notice =
                                                Some("Spawn cancelled: empty project".to_string());
                                        } else {
                                            let prompt = if submitted.prompt.trim().is_empty() {
                                                None
                                            } else {
                                                Some(submitted.prompt.trim().to_string())
                                            };
                                            let params = CreateWorkerParams {
                                                project,
                                                cli: Some(submitted.cli),
                                                prompt,
                                                ..Default::default()
                                            };
                                            match runtime.create_worker(params).await {
                                                Ok(w) => {
                                                    tui_state.status_notice =
                                                        Some(format!("Spawned {}", w.name));
                                                }
                                                Err(err) => {
                                                    error!(%err, "failed to spawn worker from TUI");
                                                    tui_state.status_notice =
                                                        Some(format!("Spawn error: {err}"));
                                                }
                                            }
                                        }
                                    }
                                }
                                continue;
                            }

                            tui_state.status_notice = None;
                            match handle_key_event(key) {
                                KeyAction::Quit => break,
                                KeyAction::SelectPrevWorker => {
                                    tui_state.move_up(snapshot.workers.len());
                                }
                                KeyAction::SelectNextWorker => {
                                    tui_state.move_down(snapshot.workers.len());
                                }
                                KeyAction::FocusSelectedWorker => {
                                    if let Some(worker_id) = tui_state.selected_worker_id(&snapshot)
                                        && let Err(err) = runtime.switch_focus(worker_id).await
                                    {
                                        error!(%err, worker_id, "failed to switch focus from TUI");
                                        tui_state.status_notice =
                                            Some(format!("Focus error: {err}"));
                                    }
                                }
                                KeyAction::OpenSpawnPrompt => {
                                    tui_state.spawn_form = Some(SpawnForm::default());
                                }
                                KeyAction::OpenSettings => {
                                    let current = runtime
                                        .store()
                                        .load_settings(
                                            &startup_config.db_path,
                                            &startup_config.socket_path,
                                        )
                                        .ok()
                                        .flatten()
                                        .unwrap_or_else(|| startup_config.clone());
                                    tui_state.settings = Some(SettingsState::new(current));
                                }
                                KeyAction::AcknowledgeAttention => {
                                    let target_id = tui_state
                                        .selected_worker_id(&snapshot)
                                        .filter(|id| {
                                            snapshot.attention.iter().any(|a| a.worker_id == *id)
                                        })
                                        .or_else(|| {
                                            snapshot
                                                .attention
                                                .first()
                                                .map(|a| a.worker_id.as_str())
                                        });
                                    if let Some(wid) = target_id {
                                        if let Err(err) = runtime.acknowledge_attention(wid) {
                                            error!(%err, worker_id = wid, "failed to acknowledge attention");
                                            tui_state.status_notice =
                                                Some(format!("Ack error: {err}"));
                                        } else {
                                            tui_state.status_notice =
                                                Some(format!("Acknowledged {wid}"));
                                        }
                                    }
                                }
                                KeyAction::ScrollLogUp => {
                                    let rows = terminal
                                        .size()
                                        .map(|s| {
                                            ((s.height.saturating_sub(4) as usize * 66) / 100)
                                                .saturating_sub(2)
                                                .max(4)
                                        })
                                        .unwrap_or(16);
                                    let total = snapshot.messages.len()
                                        + snapshot.streaming_messages.len();
                                    tui_state.scroll_log_up(total, rows);
                                }
                                KeyAction::ScrollLogDown => {
                                    let rows = terminal
                                        .size()
                                        .map(|s| {
                                            ((s.height.saturating_sub(4) as usize * 66) / 100)
                                                .saturating_sub(2)
                                                .max(4)
                                        })
                                        .unwrap_or(16);
                                    let total = snapshot.messages.len()
                                        + snapshot.streaming_messages.len();
                                    tui_state.scroll_log_down(total, rows);
                                }
                                KeyAction::PttSpace => {
                                    if snapshot.status.muted || snapshot.status.ptt_active {
                                        runtime.handle_request(CtlRequest::PttToggle);
                                    }
                                }
                                KeyAction::Ctl(req) => {
                                    runtime.handle_request(req);
                                }
                                KeyAction::None => {}
                            }
                        }
                        Some(Ok(_)) => {}
                        Some(Err(err)) => return Err(err.into()),
                        None => break,
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
    res
}
