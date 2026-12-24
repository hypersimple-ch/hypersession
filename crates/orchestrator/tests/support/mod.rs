use std::path::Path;

use async_trait::async_trait;
use hypersession_terminal::{
    KittyWindowInfo, OmpIpcRequest, OmpIpcResponse, TerminalTransport, TransportError,
};

pub struct NoopTransport;

#[async_trait]
impl TerminalTransport for NoopTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        Ok(vec![])
    }

    async fn list_windows(&self, _socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
        Ok(vec![])
    }

    async fn focus_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> {
        Ok(())
    }

    async fn close_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> {
        Ok(())
    }

    async fn get_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _lines: usize,
    ) -> Result<String, TransportError> {
        Ok(String::new())
    }

    async fn send_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _text: &str,
        _bracketed: bool,
    ) -> Result<(), TransportError> {
        Ok(())
    }

    async fn send_key(
        &self,
        _socket: &str,
        _window_id: u64,
        _keys: &[&str],
    ) -> Result<(), TransportError> {
        Ok(())
    }

    async fn launch_tab(
        &self,
        _socket: &str,
        _cwd: &Path,
        _title: Option<&str>,
        _argv: &[String],
    ) -> Result<u64, TransportError> {
        Ok(1)
    }

    async fn omp_ipc_request(
        &self,
        pid: u32,
        _request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        Err(TransportError::OmpIpcUnavailable(pid))
    }
}
