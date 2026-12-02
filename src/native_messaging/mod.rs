pub mod host;
pub mod protocol;

pub use host::{
    DEFAULT_PIPE_NAME, NativeMessagingBridgeClient, NativeMessagingHost,
    install_native_messaging_host, native_messaging_manifest_path, run_native_messaging_host_stdio,
};
pub use protocol::{
    MAX_NM_CHROME_RESPONSE_BYTES, MAX_NM_MESSAGE_BYTES, NM_PROTOCOL_VERSION, NmCommand, NmError,
    NmErrorCode, NmRequest, NmResponse, NmTabInfo, VCA_EXTENSION_ID, VCA_NATIVE_HOST_NAME,
    is_blocked_cdp_method, redact_nm_summary, validate_extension_origin,
};
