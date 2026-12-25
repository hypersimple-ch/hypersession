use std::sync::{Arc, Mutex};

use crate::compositor::{CompositorControl, HyprlandCompositor};
use crate::transport::{KittyWindowInfo, TerminalTransport, TransportError};

/// Outcome of invoking `TuiFocusController::focus_tui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTuiOutcome {
    TuiFocused,
    PreviousWindowFocused,
    TuiAlreadyFocused,
}

impl FocusTuiOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TuiFocused => "tui_focused",
            Self::PreviousWindowFocused => "previous_window_focused",
            Self::TuiAlreadyFocused => "tui_already_focused",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreviousFocusTarget {
    KittyWindow {
        socket: String,
        window_id: u64,
    },
    HyprlandWindow {
        address: String,
        kitty_target: Option<(String, u64)>,
    },
    HyprlandWorkspace {
        workspace_id: i64,
    },
}

/// Target metadata identifying the Kitty window hosting the Hypersession TUI.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TuiWindowTarget {
    pub kitty_socket: Option<String>,
    pub kitty_window_id: Option<u64>,
    pub kitty_pid: Option<u32>,
}

fn find_focused_non_tui_window<'a>(
    windows: &'a [KittyWindowInfo],
    tui_socket: &str,
    tui_window_id: u64,
) -> Option<&'a KittyWindowInfo> {
    let is_non_tui =
        |w: &&KittyWindowInfo| !(w.socket == tui_socket && w.window_id == tui_window_id);
    windows
        .iter()
        .find(|w| w.tab_focused && w.window_focused && is_non_tui(w))
        .or_else(|| windows.iter().find(|w| w.is_focused && is_non_tui(w)))
}

fn parse_kitty_pid_from_socket(socket: &str) -> Option<u32> {
    let (_, tail) = socket.rsplit_once("kitty-")?;
    let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u32>().ok()
    }
}

impl TuiWindowTarget {
    pub fn from_env() -> Self {
        let kitty_socket = std::env::var("KITTY_LISTEN_ON")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let kitty_window_id = std::env::var("KITTY_WINDOW_ID")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());
        let kitty_pid = std::env::var("KITTY_PID")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .or_else(|| kitty_socket.as_deref().and_then(parse_kitty_pid_from_socket));
        Self {
            kitty_socket,
            kitty_window_id,
            kitty_pid,
        }
    }
}

/// Manages desktop focus toggling between the Hypersession TUI Kitty window
/// and the previously focused Kitty window or compositor window/workspace.
pub struct TuiFocusController {
    transport: Arc<dyn TerminalTransport>,
    compositor: Arc<dyn CompositorControl>,
    raise_hyprland_window: bool,
    previous_focus_target: Mutex<Option<PreviousFocusTarget>>,
}

impl TuiFocusController {
    pub fn new(transport: Arc<dyn TerminalTransport>) -> Self {
        Self {
            transport,
            compositor: Arc::new(HyprlandCompositor::new()),
            raise_hyprland_window: true,
            previous_focus_target: Mutex::new(None),
        }
    }

    /// Controls whether `focus_tui` uses the compositor seam (Hyprland by default) when active.
    /// Disable in unit tests that want Kitty-only behavior.
    pub fn with_hyprland_raise(mut self, enabled: bool) -> Self {
        self.raise_hyprland_window = enabled;
        self
    }

    /// Injects a custom compositor control adapter (e.g., a fake in tests).
    pub fn with_compositor(mut self, compositor: Arc<dyn CompositorControl>) -> Self {
        self.compositor = compositor;
        self
    }

    pub fn transport(&self) -> &Arc<dyn TerminalTransport> {
        &self.transport
    }

    async fn find_focused_kitty_window_for_pid(
        &self,
        pid: u32,
        tui_socket: &str,
        tui_window_id: u64,
    ) -> Option<(String, u64)> {
        let sockets = self.transport.discover_sockets().await.ok()?;
        for sock in sockets {
            if parse_kitty_pid_from_socket(&sock) != Some(pid) {
                continue;
            }
            let Ok(windows) = self.transport.list_windows(&sock).await else {
                continue;
            };
            if let Some(win) = find_focused_non_tui_window(&windows, tui_socket, tui_window_id) {
                return Some((win.socket.clone(), win.window_id));
            }
        }
        None
    }

    async fn find_focused_kitty_window_across_sockets(
        &self,
        tui_socket: &str,
        tui_window_id: u64,
        cached_tui_windows: Option<&[KittyWindowInfo]>,
    ) -> Option<(String, u64)> {
        if let Some(wins) = cached_tui_windows
            && let Some(win) = find_focused_non_tui_window(wins, tui_socket, tui_window_id)
        {
            return Some((win.socket.clone(), win.window_id));
        }
        let sockets = self.transport.discover_sockets().await.ok()?;
        for sock in sockets {
            if sock == tui_socket && cached_tui_windows.is_some() {
                continue;
            }
            let Ok(windows) = self.transport.list_windows(&sock).await else {
                continue;
            };
            if let Some(win) = find_focused_non_tui_window(&windows, tui_socket, tui_window_id) {
                return Some((win.socket.clone(), win.window_id));
            }
        }
        None
    }

    /// Focuses the Kitty tab/window hosting the Hypersession TUI (and raises the OS window
    /// on supported compositors like Hyprland), or toggles back to the remembered previous
    /// window when the TUI is already focused.
    pub async fn focus_tui(
        &self,
        target: &TuiWindowTarget,
        process_pid: u32,
    ) -> Result<FocusTuiOutcome, TransportError> {
        let (socket, window_id, cached_windows) = match (&target.kitty_socket, target.kitty_window_id)
        {
            (Some(sock), Some(wid)) => {
                let wins = self.transport.list_windows(sock).await.ok();
                (sock.clone(), wid, wins)
            }
            _ => {
                let sockets = self.transport.discover_sockets().await?;
                let mut found: Option<(String, u64, Vec<KittyWindowInfo>)> = None;
                for sock in &sockets {
                    let Ok(windows) = self.transport.list_windows(sock).await else {
                        continue;
                    };
                    if let Some(wid) = target.kitty_window_id
                        && let Some(win) = windows.iter().find(|w| w.window_id == wid)
                    {
                        found = Some((win.socket.clone(), win.window_id, windows));
                        break;
                    }
                    if let Some(win) = windows.iter().find(|w| w.contains_pid(process_pid)) {
                        found = Some((win.socket.clone(), win.window_id, windows));
                        break;
                    }
                }
                let (sock, wid, wins) = found.ok_or_else(|| {
                    TransportError::SocketUnavailable(
                        "hypersession TUI Kitty window not found".to_string(),
                    )
                })?;
                (sock, wid, Some(wins))
            }
        };

        let kitty_pid = target
            .kitty_pid
            .or_else(|| parse_kitty_pid_from_socket(&socket));
        let use_compositor = self.raise_hyprland_window && self.compositor.is_active();
        let active_window = if use_compositor {
            self.compositor.active_window().await.ok().flatten()
        } else {
            None
        };

        let kitty_tui_is_focused = cached_windows
            .as_ref()
            .and_then(|wins| wins.iter().find(|w| w.window_id == window_id))
            .is_some_and(|w| w.is_focused);

        let tui_is_focused = if use_compositor {
            let os_window_focused = match (&active_window, kitty_pid) {
                (Some(win), Some(kpid)) => win.pid == kpid,
                _ => false,
            };
            kitty_tui_is_focused && os_window_focused
        } else {
            kitty_tui_is_focused
        };

        if tui_is_focused {
            let prev = self
                .previous_focus_target
                .lock()
                .expect("previous_focus_target mutex poisoned")
                .take();
            let Some(prev) = prev else {
                return Ok(FocusTuiOutcome::TuiAlreadyFocused);
            };
            return match prev {
                PreviousFocusTarget::KittyWindow { socket, window_id } => {
                    match self.transport.focus_window(&socket, window_id).await {
                        Ok(()) => Ok(FocusTuiOutcome::PreviousWindowFocused),
                        Err(_) => Ok(FocusTuiOutcome::TuiAlreadyFocused),
                    }
                }
                PreviousFocusTarget::HyprlandWindow {
                    address,
                    kitty_target,
                } => {
                    if !use_compositor {
                        return if let Some((ksock, kwid)) = kitty_target {
                            match self.transport.focus_window(&ksock, kwid).await {
                                Ok(()) => Ok(FocusTuiOutcome::PreviousWindowFocused),
                                Err(_) => Ok(FocusTuiOutcome::TuiAlreadyFocused),
                            }
                        } else {
                            Ok(FocusTuiOutcome::TuiAlreadyFocused)
                        };
                    }
                    if self.compositor.focus_window_by_address(&address).await.is_err() {
                        return Ok(FocusTuiOutcome::TuiAlreadyFocused);
                    }
                    if let Some((ksock, kwid)) = kitty_target {
                        let _ = self.transport.focus_window(&ksock, kwid).await;
                    }
                    Ok(FocusTuiOutcome::PreviousWindowFocused)
                }
                PreviousFocusTarget::HyprlandWorkspace { workspace_id } => {
                    if !use_compositor {
                        return Ok(FocusTuiOutcome::TuiAlreadyFocused);
                    }
                    match self.compositor.switch_workspace(workspace_id).await {
                        Ok(()) => Ok(FocusTuiOutcome::PreviousWindowFocused),
                        Err(_) => Ok(FocusTuiOutcome::TuiAlreadyFocused),
                    }
                }
            };
        }

        let previous = if use_compositor {
            match active_window {
                Some(win) if kitty_pid == Some(win.pid) => cached_windows.as_ref().and_then(|wins| {
                    find_focused_non_tui_window(wins, &socket, window_id).map(|w| {
                        PreviousFocusTarget::KittyWindow {
                            socket: w.socket.clone(),
                            window_id: w.window_id,
                        }
                    })
                }),
                Some(win) => {
                    let kitty_target = self
                        .find_focused_kitty_window_for_pid(win.pid, &socket, window_id)
                        .await;
                    Some(PreviousFocusTarget::HyprlandWindow {
                        address: win.address,
                        kitty_target,
                    })
                }
                None => self
                    .compositor
                    .active_workspace()
                    .await
                    .ok()
                    .flatten()
                    .map(|ws| PreviousFocusTarget::HyprlandWorkspace {
                        workspace_id: ws.id,
                    }),
            }
        } else {
            self.find_focused_kitty_window_across_sockets(
                &socket,
                window_id,
                cached_windows.as_deref(),
            )
            .await
            .map(|(sock, wid)| PreviousFocusTarget::KittyWindow {
                socket: sock,
                window_id: wid,
            })
        };

        self.transport.focus_window(&socket, window_id).await?;

        if use_compositor && let Some(kpid) = kitty_pid {
            let _ = self.compositor.focus_window_by_pid(kpid).await;
        }

        *self
            .previous_focus_target
            .lock()
            .expect("previous_focus_target mutex poisoned") = previous;

        Ok(FocusTuiOutcome::TuiFocused)
    }

    /// Clears any remembered previous focus target (e.g., when the TUI loses focus).
    pub fn clear_previous_focus_target(&self) {
        *self
            .previous_focus_target
            .lock()
            .expect("previous_focus_target mutex poisoned") = None;
    }
}
