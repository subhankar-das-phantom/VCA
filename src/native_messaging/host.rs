use crate::execution::cancellation::TaskToken;
use crate::native_messaging::protocol::{NmRequest, NmResponse};
use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\vca-chrome-bridge";

#[derive(Debug, Default)]
pub struct NativeMessagingHost;

#[derive(Debug, Clone)]
pub struct NativeMessagingBridgeClient {
    pipe_name: String,
}

impl NativeMessagingBridgeClient {
    pub fn new(pipe_name: impl Into<String>) -> Self {
        Self {
            pipe_name: pipe_name.into(),
        }
    }

    pub fn default_pipe() -> Self {
        Self::new(DEFAULT_PIPE_NAME)
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub async fn send_request(
        &self,
        _request: NmRequest,
        _token: Option<&TaskToken>,
        _timeout: Duration,
    ) -> Result<NmResponse, String> {
        Err("NativeMessagingBridgeClient Wave 0 stub".to_string())
    }
}

pub fn native_messaging_manifest_path() -> PathBuf {
    PathBuf::from("vca-nm-host.json")
}

pub fn install_native_messaging_host(
    _exe_path: Option<PathBuf>,
    _extension_id: Option<&str>,
) -> Result<PathBuf, String> {
    Err("install_native_messaging_host Wave 0 stub".to_string())
}

pub async fn run_native_messaging_host_stdio(_pipe_name: Option<&str>) -> Result<(), String> {
    Err("run_native_messaging_host_stdio Wave 0 stub".to_string())
}
