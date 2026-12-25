use std::path::Path;
use std::sync::{Arc, Mutex};

use hypersession_terminal::{
    ActiveWindow, ActiveWorkspace, CompositorControl, CompositorError, FocusTuiOutcome,
    KittyForegroundProcess, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse, TerminalTransport,
    TransportError, TuiFocusController, TuiWindowTarget,
};

struct FakeMultiSocketTransport {
    sockets: Vec<String>,
    windows: Mutex<Vec<KittyWindowInfo>>,
    focus_calls: Mutex<Vec<(String, u64)>>,
}

impl FakeMultiSocketTransport {
    fn new(sockets: Vec<&str>, windows: Vec<KittyWindowInfo>) -> Self {
        Self {
            sockets: sockets.into_iter().map(str::to_string).collect(),
            windows: Mutex::new(windows),
            focus_calls: Mutex::new(Vec::new()),
        }
    }

    fn focused_window_id(&self) -> Option<u64> {
        self.windows
            .lock()
            .unwrap()
            .iter()
            .find(|w| w.is_focused)
            .map(|w| w.window_id)
    }

    fn set_focused_window(&self, window_id: Option<u64>) {
        let mut wins = self.windows.lock().unwrap();
        for w in wins.iter_mut() {
            let focused = window_id == Some(w.window_id);
            w.is_focused = focused;
            w.window_focused = focused;
            w.tab_focused = focused;
        }
    }

    fn remove_window(&self, window_id: u64) {
        self.windows.lock().unwrap().retain(|w| w.window_id != window_id);
    }

    fn take_focus_calls(&self) -> Vec<(String, u64)> {
        std::mem::take(&mut *self.focus_calls.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl TerminalTransport for FakeMultiSocketTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        Ok(self.sockets.clone())
    }

    async fn list_windows(&self, socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
        if !self.sockets.iter().any(|s| s == socket) {
            return Err(TransportError::SocketUnavailable(format!(
                "unknown socket: {socket}"
            )));
        }
        Ok(self
            .windows
            .lock()
            .unwrap()
            .iter()
            .filter(|w| w.socket == socket)
            .cloned()
            .collect())
    }

    async fn focus_window(&self, socket: &str, window_id: u64) -> Result<(), TransportError> {
        let mut wins = self.windows.lock().unwrap();
        let Some(target_tab) = wins
            .iter()
            .find(|w| w.socket == socket && w.window_id == window_id)
            .map(|w| w.tab_id)
        else {
            return Err(TransportError::SocketUnavailable(format!(
                "window {window_id} closed on {socket}"
            )));
        };
        for w in wins.iter_mut() {
            if w.socket == socket {
                let is_target = w.window_id == window_id;
                w.os_window_focused = true;
                w.tab_focused = target_tab == w.tab_id;
                w.window_focused = is_target;
                w.is_focused = is_target;
            }
        }
        self.focus_calls
            .lock()
            .unwrap()
            .push((socket.to_string(), window_id));
        Ok(())
    }

    async fn close_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> {
        unimplemented!()
    }

    async fn get_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _lines: usize,
    ) -> Result<String, TransportError> {
        unimplemented!()
    }

    async fn send_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _text: &str,
        _bracketed_paste: bool,
    ) -> Result<(), TransportError> {
        unimplemented!()
    }

    async fn send_key(
        &self,
        _socket: &str,
        _window_id: u64,
        _keys: &[&str],
    ) -> Result<(), TransportError> {
        unimplemented!()
    }

    async fn launch_tab(
        &self,
        _socket: &str,
        _cwd: &Path,
        _title: Option<&str>,
        _cmd: &[String],
    ) -> Result<u64, TransportError> {
        unimplemented!()
    }

    async fn omp_ipc_request(
        &self,
        _pid: u32,
        _request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        unimplemented!()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FakeCompositorCall {
    FocusByPid(u32),
    FocusByAddress(String),
    SwitchWorkspace(i64),
}

struct FakeCompositorControl {
    active: bool,
    windows: Mutex<Vec<ActiveWindow>>,
    active_address: Mutex<Option<String>>,
    active_workspace: Mutex<Option<ActiveWorkspace>>,
    calls: Mutex<Vec<FakeCompositorCall>>,
}

impl FakeCompositorControl {
    fn new(
        active: bool,
        windows: Vec<ActiveWindow>,
        active_address: Option<&str>,
        active_workspace: Option<ActiveWorkspace>,
    ) -> Self {
        Self {
            active,
            windows: Mutex::new(windows),
            active_address: Mutex::new(active_address.map(str::to_string)),
            active_workspace: Mutex::new(active_workspace),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn take_calls(&self) -> Vec<FakeCompositorCall> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    fn active_window_address(&self) -> Option<String> {
        self.active_address.lock().unwrap().clone()
    }

    fn active_workspace_id(&self) -> Option<i64> {
        self.active_workspace.lock().unwrap().as_ref().map(|w| w.id)
    }

    fn remove_window(&self, address: &str) {
        self.windows.lock().unwrap().retain(|w| w.address != address);
        let mut active = self.active_address.lock().unwrap();
        if active.as_deref() == Some(address) {
            *active = None;
        }
    }
}

#[async_trait::async_trait]
impl CompositorControl for FakeCompositorControl {
    fn is_active(&self) -> bool {
        self.active
    }

    async fn active_window(&self) -> Result<Option<ActiveWindow>, CompositorError> {
        let addr = self.active_address.lock().unwrap().clone();
        let Some(addr) = addr else {
            return Ok(None);
        };
        Ok(self
            .windows
            .lock()
            .unwrap()
            .iter()
            .find(|w| w.address == addr)
            .cloned())
    }

    async fn active_workspace(&self) -> Result<Option<ActiveWorkspace>, CompositorError> {
        Ok(self.active_workspace.lock().unwrap().clone())
    }

    async fn focus_window_by_pid(&self, pid: u32) -> Result<(), CompositorError> {
        self.calls
            .lock()
            .unwrap()
            .push(FakeCompositorCall::FocusByPid(pid));
        let found = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .find(|w| w.pid == pid)
            .cloned()
            .ok_or_else(|| CompositorError::WindowNotFound(format!("pid:{pid}")))?;
        *self.active_address.lock().unwrap() = Some(found.address);
        if let Some(ws_id) = found.workspace_id {
            *self.active_workspace.lock().unwrap() = Some(ActiveWorkspace {
                id: ws_id,
                name: ws_id.to_string(),
            });
        }
        Ok(())
    }

    async fn focus_window_by_address(&self, address: &str) -> Result<(), CompositorError> {
        self.calls
            .lock()
            .unwrap()
            .push(FakeCompositorCall::FocusByAddress(address.to_string()));
        let found = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .find(|w| w.address == address)
            .cloned()
            .ok_or_else(|| CompositorError::WindowNotFound(format!("address:{address}")))?;
        *self.active_address.lock().unwrap() = Some(found.address);
        if let Some(ws_id) = found.workspace_id {
            *self.active_workspace.lock().unwrap() = Some(ActiveWorkspace {
                id: ws_id,
                name: ws_id.to_string(),
            });
        }
        Ok(())
    }

    async fn switch_workspace(&self, workspace_id: i64) -> Result<(), CompositorError> {
        self.calls
            .lock()
            .unwrap()
            .push(FakeCompositorCall::SwitchWorkspace(workspace_id));
        *self.active_address.lock().unwrap() = None;
        *self.active_workspace.lock().unwrap() = Some(ActiveWorkspace {
            id: workspace_id,
            name: workspace_id.to_string(),
        });
        Ok(())
    }

    async fn is_special_workspace_visible(&self, _name: &str) -> Result<bool, CompositorError> {
        Ok(false)
    }

    async fn show_special_workspace(&self, _name: &str) -> Result<bool, CompositorError> {
        Ok(false)
    }

    async fn hide_special_workspace(&self, _name: &str) -> Result<bool, CompositorError> {
        Ok(false)
    }

    async fn list_clients(
        &self,
    ) -> Result<Vec<hypersession_terminal::CompositorClient>, CompositorError> {
        Ok(Vec::new())
    }

    async fn exec_in_workspace(
        &self,
        _workspace: &str,
        _command: &str,
    ) -> Result<(), CompositorError> {
        Ok(())
    }
}

fn kitty_window(socket: &str, tab_id: u64, window_id: u64, focused: bool) -> KittyWindowInfo {
    KittyWindowInfo {
        socket: socket.to_string(),
        os_window_id: 1,
        tab_id,
        window_id,
        pid: 1000 + window_id as u32,
        cwd: None,
        title: Some(format!("win-{window_id}")),
        cmdline: vec!["bash".to_string()],
        foreground_processes: Vec::new(),
        is_focused: focused,
        os_window_focused: true,
        tab_focused: focused,
        window_focused: focused,
    }
}

#[tokio::test]
async fn focus_tui_uses_direct_target_or_discovers_by_pid_and_errors_when_missing() {
    let mut win = kitty_window("unix:/tmp/kitty-999", 18, 38, false);
    win.pid = 4242;
    win.title = Some("hypersession".to_string());
    win.cmdline = vec!["hypersession".to_string()];
    win.foreground_processes = vec![KittyForegroundProcess {
        pid: 5555,
        cmdline: vec!["hypersession".to_string()],
        cwd: None,
    }];
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec!["unix:/tmp/kitty-999"],
        vec![win],
    ));
    let controller = TuiFocusController::new(transport.clone()).with_hyprland_raise(false);

    // 1. Direct target with socket + window_id.
    controller
        .focus_tui(
            &TuiWindowTarget {
                kitty_socket: Some("unix:/tmp/kitty-999".to_string()),
                kitty_window_id: Some(38),
                kitty_pid: Some(999),
            },
            0,
        )
        .await
        .unwrap();
    assert_eq!(
        transport.take_focus_calls(),
        vec![("unix:/tmp/kitty-999".to_string(), 38)]
    );

    // 2. Fallback discovery by foreground PID (reset focus so it navigates again).
    transport.set_focused_window(None);
    controller
        .focus_tui(&TuiWindowTarget::default(), 5555)
        .await
        .unwrap();
    assert_eq!(
        transport.take_focus_calls(),
        vec![("unix:/tmp/kitty-999".to_string(), 38)]
    );

    // 3. Error when no matching window exists.
    let err = controller
        .focus_tui(&TuiWindowTarget::default(), 99999)
        .await
        .unwrap_err();
    assert!(matches!(err, TransportError::SocketUnavailable(_)));
}

#[tokio::test]
async fn focus_tui_toggles_between_external_kitty_window_and_tui() {
    let kitty_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![kitty_sock],
        vec![
            kitty_window(kitty_sock, 1, 10, false), // TUI
            kitty_window(kitty_sock, 2, 20, true),  // Other tab (currently active)
            kitty_window(kitty_sock, 2, 21, false), // Split pane in other tab
        ],
    ));
    let controller = TuiFocusController::new(transport.clone()).with_hyprland_raise(false);
    let target = TuiWindowTarget {
        kitty_socket: Some(kitty_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    };

    // 1. From external tab (window 20) -> focuses TUI (window 10)
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );
    assert_eq!(transport.focused_window_id(), Some(10));
    assert_eq!(
        transport.take_focus_calls(),
        vec![(kitty_sock.to_string(), 10)]
    );

    // 2. From TUI with remembered target -> restores window 20
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::PreviousWindowFocused
    );
    assert_eq!(transport.focused_window_id(), Some(20));
    assert_eq!(
        transport.take_focus_calls(),
        vec![(kitty_sock.to_string(), 20)]
    );

    // 3. Consecutive presses alternate cleanly (including switching to a split pane 21)
    transport.set_focused_window(Some(21));
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );
    assert_eq!(transport.focused_window_id(), Some(10));

    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::PreviousWindowFocused
    );
    assert_eq!(transport.focused_window_id(), Some(21));

    // 4. Already in TUI with no remembered target -> no-op tui_already_focused
    transport.set_focused_window(Some(10));
    let _ = transport.take_focus_calls();
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiAlreadyFocused
    );
    assert!(transport.take_focus_calls().is_empty());

    // 5. Remembered previous window closed -> stays on TUI cleanly, clears stale target
    transport.set_focused_window(Some(21));
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );
    transport.remove_window(21);
    let _ = transport.take_focus_calls();
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiAlreadyFocused
    );
    assert_eq!(transport.focused_window_id(), Some(10));

    // Stale target was cleared, so a subsequent press does not retry the closed window.
    let _ = transport.take_focus_calls();
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiAlreadyFocused
    );
    assert!(transport.take_focus_calls().is_empty());
}

#[tokio::test]
async fn focus_tui_hyprland_toggles_non_kitty_window_across_workspaces() {
    let tui_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock],
        vec![kitty_window(tui_sock, 1, 10, false)],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(
        true,
        vec![
            ActiveWindow {
                address: "0xtui".to_string(),
                pid: 4242,
                class: "kitty".to_string(),
                workspace_id: Some(1),
            },
            ActiveWindow {
                address: "0xfirefox".to_string(),
                pid: 9001,
                class: "firefox".to_string(),
                workspace_id: Some(3),
            },
        ],
        Some("0xfirefox"),
        Some(ActiveWorkspace {
            id: 3,
            name: "3".to_string(),
        }),
    ));
    let controller =
        TuiFocusController::new(transport.clone()).with_compositor(compositor.clone());
    let target = TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    };

    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );
    assert_eq!(compositor.active_window_address().as_deref(), Some("0xtui"));
    assert_eq!(
        compositor.take_calls(),
        vec![FakeCompositorCall::FocusByPid(4242)]
    );
    assert_eq!(
        transport.take_focus_calls(),
        vec![(tui_sock.to_string(), 10)]
    );

    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::PreviousWindowFocused
    );
    assert_eq!(
        compositor.active_window_address().as_deref(),
        Some("0xfirefox")
    );
    assert_eq!(compositor.active_workspace_id(), Some(3));
    assert_eq!(
        compositor.take_calls(),
        vec![FakeCompositorCall::FocusByAddress("0xfirefox".to_string())]
    );
}

#[tokio::test]
async fn focus_tui_hyprland_toggles_separate_kitty_os_window_and_pane() {
    let tui_sock = "unix:/tmp/kitty-4242";
    let other_sock = "unix:/tmp/kitty-5555";
    let mut other_pane = kitty_window(other_sock, 2, 52, false);
    other_pane.os_window_id = 2;
    other_pane.os_window_focused = true;
    other_pane.tab_focused = true;
    other_pane.window_focused = true;
    other_pane.is_focused = true;
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock, other_sock],
        vec![
            kitty_window(tui_sock, 1, 10, false),
            kitty_window(other_sock, 2, 51, false),
            other_pane,
        ],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(
        true,
        vec![
            ActiveWindow {
                address: "0xtui".to_string(),
                pid: 4242,
                class: "kitty".to_string(),
                workspace_id: Some(1),
            },
            ActiveWindow {
                address: "0xkit2".to_string(),
                pid: 5555,
                class: "kitty".to_string(),
                workspace_id: Some(2),
            },
        ],
        Some("0xkit2"),
        Some(ActiveWorkspace {
            id: 2,
            name: "2".to_string(),
        }),
    ));
    let controller =
        TuiFocusController::new(transport.clone()).with_compositor(compositor.clone());
    let target = TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    };

    // Jump to TUI from separate Kitty OS window (0xkit2, pane 52).
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );
    assert_eq!(
        compositor.take_calls(),
        vec![FakeCompositorCall::FocusByPid(4242)]
    );
    assert_eq!(
        transport.take_focus_calls(),
        vec![(tui_sock.to_string(), 10)]
    );

    // Toggle back restores both Hyprland OS window and exact Kitty pane.
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::PreviousWindowFocused
    );
    assert_eq!(
        compositor.take_calls(),
        vec![FakeCompositorCall::FocusByAddress("0xkit2".to_string())]
    );
    assert_eq!(
        transport.take_focus_calls(),
        vec![(other_sock.to_string(), 52)]
    );
}

#[tokio::test]
async fn focus_tui_hyprland_toggles_empty_workspace() {
    let tui_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock],
        vec![kitty_window(tui_sock, 1, 10, false)],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(
        true,
        vec![ActiveWindow {
            address: "0xtui".to_string(),
            pid: 4242,
            class: "kitty".to_string(),
            workspace_id: Some(1),
        }],
        None,
        Some(ActiveWorkspace {
            id: 7,
            name: "7".to_string(),
        }),
    ));
    let controller =
        TuiFocusController::new(transport.clone()).with_compositor(compositor.clone());
    let target = TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    };

    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );
    assert_eq!(
        compositor.take_calls(),
        vec![FakeCompositorCall::FocusByPid(4242)]
    );

    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::PreviousWindowFocused
    );
    assert_eq!(compositor.active_workspace_id(), Some(7));
    assert_eq!(
        compositor.take_calls(),
        vec![FakeCompositorCall::SwitchWorkspace(7)]
    );
}

#[tokio::test]
async fn focus_tui_hyprland_background_kitty_raises_tui_and_remembers_active_window() {
    let tui_sock = "unix:/tmp/kitty-4242";
    // TUI tab reports is_focused=true inside Kitty, even though another Hyprland window has OS focus.
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock],
        vec![kitty_window(tui_sock, 1, 10, true)],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(
        true,
        vec![
            ActiveWindow {
                address: "0xtui".to_string(),
                pid: 4242,
                class: "kitty".to_string(),
                workspace_id: Some(1),
            },
            ActiveWindow {
                address: "0xeditor".to_string(),
                pid: 8888,
                class: "code".to_string(),
                workspace_id: Some(4),
            },
        ],
        Some("0xeditor"),
        Some(ActiveWorkspace {
            id: 4,
            name: "4".to_string(),
        }),
    ));
    let controller =
        TuiFocusController::new(transport.clone()).with_compositor(compositor.clone());
    let target = TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    };

    // Must raise the TUI rather than toggling away, and remember 0xeditor.
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );
    assert_eq!(compositor.active_window_address().as_deref(), Some("0xtui"));
    assert_eq!(
        compositor.take_calls(),
        vec![FakeCompositorCall::FocusByPid(4242)]
    );

    // Second invocation now toggles back to 0xeditor.
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::PreviousWindowFocused
    );
    assert_eq!(
        compositor.take_calls(),
        vec![FakeCompositorCall::FocusByAddress("0xeditor".to_string())]
    );
}

#[tokio::test]
async fn focus_tui_hyprland_closed_window_stays_on_tui_and_clears_stale_target() {
    let tui_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock],
        vec![kitty_window(tui_sock, 1, 10, false)],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(
        true,
        vec![
            ActiveWindow {
                address: "0xtui".to_string(),
                pid: 4242,
                class: "kitty".to_string(),
                workspace_id: Some(1),
            },
            ActiveWindow {
                address: "0xdead".to_string(),
                pid: 7777,
                class: "firefox".to_string(),
                workspace_id: Some(2),
            },
        ],
        Some("0xdead"),
        Some(ActiveWorkspace {
            id: 2,
            name: "2".to_string(),
        }),
    ));
    let controller =
        TuiFocusController::new(transport.clone()).with_compositor(compositor.clone());
    let target = TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    };

    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );
    assert_eq!(compositor.active_window_address().as_deref(), Some("0xtui"));

    // Close the remembered Hyprland window before toggling back.
    compositor.remove_window("0xdead");
    let _ = compositor.take_calls();

    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiAlreadyFocused
    );
    assert_eq!(compositor.active_window_address().as_deref(), Some("0xtui"));

    // Stale target cleared: next press does not retry focus_window_by_address("0xdead").
    let _ = compositor.take_calls();
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiAlreadyFocused
    );
    assert!(compositor.take_calls().is_empty());
}

#[tokio::test]
async fn focus_tui_falls_back_to_kitty_only_when_hyprland_inactive() {
    let tui_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock],
        vec![
            kitty_window(tui_sock, 1, 10, false),
            kitty_window(tui_sock, 2, 20, true),
        ],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(
        false, // Hyprland inactive
        vec![ActiveWindow {
            address: "0xignored".to_string(),
            pid: 9999,
            class: "firefox".to_string(),
            workspace_id: Some(5),
        }],
        Some("0xignored"),
        Some(ActiveWorkspace {
            id: 5,
            name: "5".to_string(),
        }),
    ));
    let controller =
        TuiFocusController::new(transport.clone()).with_compositor(compositor.clone());
    let target = TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    };

    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );
    assert_eq!(
        transport.take_focus_calls(),
        vec![(tui_sock.to_string(), 10)]
    );
    assert!(compositor.take_calls().is_empty());

    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::PreviousWindowFocused
    );
    assert_eq!(
        transport.take_focus_calls(),
        vec![(tui_sock.to_string(), 20)]
    );
    assert!(compositor.take_calls().is_empty());
}

#[tokio::test]
async fn focus_tui_non_hyprland_fallback_scans_other_kitty_sockets() {
    let tui_sock = "unix:/tmp/kitty-4242";
    let other_sock = "unix:/tmp/kitty-5555";
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock, other_sock],
        vec![
            kitty_window(tui_sock, 1, 10, false),
            kitty_window(other_sock, 2, 52, true),
        ],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(false, vec![], None, None));
    let controller =
        TuiFocusController::new(transport.clone()).with_compositor(compositor.clone());
    let target = TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    };

    // Jump from focused pane on socket B (52) to TUI on socket A (10).
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );
    assert_eq!(
        transport.take_focus_calls(),
        vec![(tui_sock.to_string(), 10)]
    );
    assert!(compositor.take_calls().is_empty());

    // Toggle back returns to pane 52 on socket B.
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::PreviousWindowFocused
    );
    assert_eq!(
        transport.take_focus_calls(),
        vec![(other_sock.to_string(), 52)]
    );
    assert!(compositor.take_calls().is_empty());
}

#[tokio::test]
async fn focus_tui_invalidates_previous_target_on_focus_lost() {
    let kitty_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![kitty_sock],
        vec![
            kitty_window(kitty_sock, 1, 10, false), // TUI
            kitty_window(kitty_sock, 2, 20, true),  // Editor (initial active)
            kitty_window(kitty_sock, 3, 30, false), // Agent
        ],
    ));
    let controller = TuiFocusController::new(transport.clone()).with_hyprland_raise(false);
    let target = TuiWindowTarget {
        kitty_socket: Some(kitty_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    };

    // 1. Jump from Editor (20) to TUI (10), lose focus, return manually to TUI, press again -> no-op.
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );
    assert_eq!(transport.focused_window_id(), Some(10));

    // User switches away (TUI emits FocusLost -> clears remembered target).
    controller.clear_previous_focus_target();
    transport.set_focused_window(Some(20));
    // User manually returns to TUI without invoking focus-tui.
    transport.set_focused_window(Some(10));
    let _ = transport.take_focus_calls();

    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiAlreadyFocused
    );
    assert!(transport.take_focus_calls().is_empty());

    // 2. Jump from Editor (20) to TUI (10), then focus Agent (30) (emitting FocusLost).
    // Pressing focus-tui from Agent (30) returns to TUI (10) and remembers Agent (30).
    transport.set_focused_window(Some(20));
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );

    controller.clear_previous_focus_target();
    transport.set_focused_window(Some(30));

    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::TuiFocused
    );
    assert_eq!(transport.focused_window_id(), Some(10));

    // Pressing again in TUI toggles back to the Agent (30), not the stale Editor (20).
    assert_eq!(
        controller.focus_tui(&target, 4242).await.unwrap(),
        FocusTuiOutcome::PreviousWindowFocused
    );
    assert_eq!(transport.focused_window_id(), Some(30));
}
