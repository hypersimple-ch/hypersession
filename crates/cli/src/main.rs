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
use hypersession_cli::tui::{KeyAction, handle_key_event, render_snapshot};
use hypersession_core::{AppConfig, CtlRequest, CtlResponse, Store, VoiceProvider};
use hypersession_daemon::{DaemonRuntime, send_ctl_request, start_ctl_server};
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
    /// Receive CLI hook events (wired in issue #5).
    Hook {
        /// Hook source CLI (e.g. agy).
        source: String,
    },
    /// Install Hypersession hooks and extensions (wired in issue #5/#6).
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
}

impl From<ProviderArg> for VoiceProvider {
    fn from(value: ProviderArg) -> Self {
        match value {
            ProviderArg::Elevenlabs => VoiceProvider::Elevenlabs,
            ProviderArg::Openai => VoiceProvider::Openai,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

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
        Some(Commands::Hook { source }) => {
            bail!("`hypersession hook {source}` is not implemented yet (scheduled for issue #5)");
        }
        Some(Commands::Install) => {
            bail!("`hypersession install` is not implemented yet (scheduled for issues #5/#6)");
        }
        None => run_daemon(config, cli.headless).await,
    }
}

async fn run_daemon(config: AppConfig, headless: bool) -> Result<()> {
    let store = Arc::new(
        Store::open(&config.db_path)
            .with_context(|| format!("failed to open SQLite DB at {}", config.db_path.display()))?,
    );
    let runtime = Arc::new(DaemonRuntime::new(&config, store));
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
        run_tui(runtime.clone()).await
    };

    server.shutdown().await;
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

async fn run_tui(runtime: Arc<DaemonRuntime>) -> Result<()> {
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

    let res: Result<()> = async {
        loop {
            let snapshot = runtime.snapshot();
            terminal.draw(|frame| render_snapshot(frame, &snapshot))?;

            tokio::select! {
                _ = sigint.recv() => break,
                _ = sigterm.recv() => break,
                _ = tick.tick() => {}
                _ = rev_rx.changed() => {}
                maybe_ev = events.next() => {
                    match maybe_ev {
                        Some(Ok(Event::Key(key))) => match handle_key_event(key) {
                            KeyAction::Quit => break,
                            KeyAction::Ctl(req) => {
                                runtime.handle_request(req);
                            }
                            KeyAction::None => {}
                        },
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
