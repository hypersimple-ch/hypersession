use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

use chrono::Utc;
use hypersession_core::{AgentCli, AgentEvent, default_socket_path};
use serde::{Deserialize, Serialize};

use crate::hook::post_agent_event_sync;
use crate::proc::read_proc_stat_from;

const DEFAULT_SOCKET_TIMEOUT: Duration = Duration::from_millis(200);

static ACTIVE_CHILD_PID: AtomicI32 = AtomicI32::new(0);
static GOT_SIGTERM: AtomicBool = AtomicBool::new(false);
static GOT_SIGHUP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigterm(_sig: libc::c_int) {
    GOT_SIGTERM.store(true, Ordering::SeqCst);
    let pid = ACTIVE_CHILD_PID.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
}

extern "C" fn handle_sighup(_sig: libc::c_int) {
    GOT_SIGHUP.store(true, Ordering::SeqCst);
    let pid = ACTIVE_CHILD_PID.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe {
            libc::kill(pid, libc::SIGHUP);
        }
    }
}

struct SignalGuard {
    prev_term: libc::sigaction,
    prev_hup: libc::sigaction,
}

impl SignalGuard {
    fn install() -> Result<Self, String> {
        GOT_SIGTERM.store(false, Ordering::SeqCst);
        GOT_SIGHUP.store(false, Ordering::SeqCst);
        unsafe {
            let mut prev_term: libc::sigaction = std::mem::zeroed();
            let mut prev_hup: libc::sigaction = std::mem::zeroed();

            let mut sa_term: libc::sigaction = std::mem::zeroed();
            sa_term.sa_sigaction = handle_sigterm as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut sa_term.sa_mask);
            sa_term.sa_flags = libc::SA_RESTART;

            if libc::sigaction(libc::SIGTERM, &sa_term, &mut prev_term) != 0 {
                return Err(format!(
                    "failed to install SIGTERM handler: {}",
                    std::io::Error::last_os_error()
                ));
            }

            let mut sa_hup: libc::sigaction = std::mem::zeroed();
            sa_hup.sa_sigaction = handle_sighup as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut sa_hup.sa_mask);
            sa_hup.sa_flags = libc::SA_RESTART;

            if libc::sigaction(libc::SIGHUP, &sa_hup, &mut prev_hup) != 0 {
                let _ = libc::sigaction(libc::SIGTERM, &prev_term, std::ptr::null_mut());
                return Err(format!(
                    "failed to install SIGHUP handler: {}",
                    std::io::Error::last_os_error()
                ));
            }

            Ok(Self {
                prev_term,
                prev_hup,
            })
        }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        ACTIVE_CHILD_PID.store(0, Ordering::SeqCst);
        unsafe {
            let _ = libc::sigaction(libc::SIGTERM, &self.prev_term, std::ptr::null_mut());
            let _ = libc::sigaction(libc::SIGHUP, &self.prev_hup, std::ptr::null_mut());
        }
    }
}

/// Environment configuration for the synchronous `run-agent` wrapper.
#[derive(Debug, Clone)]
pub struct RunAgentEnv {
    pub cli: AgentCli,
    pub agents_dir: PathBuf,
    pub clean_exits_dir: PathBuf,
    pub daemon_socket: PathBuf,
    pub proc_root: PathBuf,
    pub socket_timeout: Duration,
}

impl RunAgentEnv {
    pub fn from_process(cli: AgentCli) -> Self {
        let state_base = std::env::var("XDG_STATE_HOME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".local").join("state")))
            .unwrap_or_else(|| PathBuf::from("/tmp"));

        let daemon_socket = std::env::var("HYPERSESSION_SOCKET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let xdg = std::env::var("XDG_RUNTIME_DIR").ok();
                default_socket_path(xdg.as_deref())
            });

        let hs_dir = state_base.join("hypersession");
        Self {
            cli,
            agents_dir: hs_dir.join("agents"),
            clean_exits_dir: hs_dir.join("clean-exits"),
            daemon_socket,
            proc_root: PathBuf::from("/proc"),
            socket_timeout: DEFAULT_SOCKET_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanExitMarker {
    pub cli: AgentCli,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proc_start_time: Option<u64>,
    pub exited_at: String,
}

/// Computes the clean exit marker path keyed by `(cli, pid, proc_start_time)`.
pub fn clean_exit_marker_path(
    clean_exits_dir: &Path,
    cli: AgentCli,
    pid: u32,
    proc_start_time: Option<u64>,
) -> PathBuf {
    let st = proc_start_time
        .map(|t| t.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    clean_exits_dir.join(format!("{}-{pid}-{st}.json", cli.as_str()))
}

/// Atomically writes an on-disk clean exit marker for a voluntarily exited Agent.
pub fn write_clean_exit_marker(
    clean_exits_dir: &Path,
    cli: AgentCli,
    pid: u32,
    proc_start_time: Option<u64>,
) -> std::io::Result<PathBuf> {
    fs::create_dir_all(clean_exits_dir)?;
    let target = clean_exit_marker_path(clean_exits_dir, cli, pid, proc_start_time);
    let tmp = target.with_extension(format!("{}.{}.tmp", std::process::id(), Utc::now().timestamp_nanos_opt().unwrap_or(0)));
    let marker = CleanExitMarker {
        cli,
        pid,
        proc_start_time,
        exited_at: Utc::now().to_rfc3339(),
    };
    let mut encoded = serde_json::to_vec_pretty(&marker)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    encoded.push(b'\n');
    fs::write(&tmp, encoded)?;
    fs::rename(&tmp, &target)?;
    Ok(target)
}

/// Checks for a matching clean exit marker for `(cli, pid, proc_start_time)` and removes it.
///
/// When `proc_start_time` is `Some(st)`, only an exact `<cli>-<pid>-<st>.json` marker matches
/// (protecting against PID reuse). When `proc_start_time` is `None`, matches
/// `<cli>-<pid>-unknown.json` or any `<cli>-<pid>-*.json` marker for that CLI and PID.
pub fn consume_clean_exit_marker(
    clean_exits_dir: &Path,
    cli: AgentCli,
    pid: u32,
    proc_start_time: Option<u64>,
) -> bool {
    if let Some(st) = proc_start_time {
        let exact = clean_exit_marker_path(clean_exits_dir, cli, pid, Some(st));
        if exact.is_file() {
            let _ = fs::remove_file(&exact);
            return true;
        }
        return false;
    }

    let unknown = clean_exit_marker_path(clean_exits_dir, cli, pid, None);
    if unknown.is_file() {
        let _ = fs::remove_file(&unknown);
        return true;
    }

    let prefix = format!("{}-{pid}-", cli.as_str());
    let Ok(entries) = fs::read_dir(clean_exits_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with(&prefix) && name.ends_with(".json") && path.is_file() {
            let _ = fs::remove_file(&path);
            return true;
        }
    }
    false
}

/// Runs a CLI agent synchronously without Tokio, forwarding SIGTERM and SIGHUP,
/// reporting clean/unclean shutdown to the daemon, and persisting a clean exit marker
/// when the daemon socket is unreachable on a clean exit.
pub fn run_agent(cmd: &[String], env: &RunAgentEnv) -> Result<i32, String> {
    if cmd.is_empty() {
        return Err("missing command to execute".to_string());
    }

    let _sig_guard = SignalGuard::install()?;

    let mut child = Command::new(&cmd[0])
        .args(&cmd[1..])
        .spawn()
        .map_err(|err| format!("failed to spawn '{}': {err}", cmd[0]))?;

    let child_pid = child.id();
    ACTIVE_CHILD_PID.store(child_pid as i32, Ordering::SeqCst);

    // Close the window between spawn() and storing ACTIVE_CHILD_PID.
    if GOT_SIGTERM.load(Ordering::SeqCst) {
        unsafe {
            libc::kill(child_pid as i32, libc::SIGTERM);
        }
    }
    if GOT_SIGHUP.load(Ordering::SeqCst) {
        unsafe {
            libc::kill(child_pid as i32, libc::SIGHUP);
        }
    }

    let proc_start_time = read_proc_stat_from(&env.proc_root, child_pid).map(|s| s.start_time);

    let status = child
        .wait()
        .map_err(|err| format!("failed to wait for child {child_pid}: {err}"))?;
    ACTIVE_CHILD_PID.store(0, Ordering::SeqCst);

    let got_sigterm = GOT_SIGTERM.load(Ordering::SeqCst);
    let got_sighup = GOT_SIGHUP.load(Ordering::SeqCst);
    let clean = status.code() == Some(0) && !got_sigterm && !got_sighup;

    if clean {
        let descriptor = env.agents_dir.join(format!("{child_pid}.json"));
        let _ = fs::remove_file(descriptor);

        let delivered = post_agent_event_sync(
            &env.daemon_socket,
            &AgentEvent::Shutdown {
                cli: env.cli,
                pid: child_pid,
                clean: true,
            },
            env.socket_timeout,
        );
        if !delivered {
            let _ = write_clean_exit_marker(
                &env.clean_exits_dir,
                env.cli,
                child_pid,
                proc_start_time,
            );
        }
    } else {
        let _ = post_agent_event_sync(
            &env.daemon_socket,
            &AgentEvent::Shutdown {
                cli: env.cli,
                pid: child_pid,
                clean: false,
            },
            env.socket_timeout,
        );
    }

    let exit_code = if let Some(code) = status.code() {
        if code == 0 && got_sigterm {
            128 + libc::SIGTERM
        } else if code == 0 && got_sighup {
            128 + libc::SIGHUP
        } else {
            code
        }
    } else if let Some(sig) = status.signal() {
        128 + sig
    } else {
        1
    };

    Ok(exit_code)
}
