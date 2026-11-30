pub mod browser_manager;
pub mod client;
pub mod connection;
pub mod controller;
pub mod discovery;
pub mod errors;
pub mod interaction;
pub mod models;
pub mod navigation;
pub mod readiness;
pub mod targets;
pub mod transport;

pub use controller::{BrowserController, parse_browser_element_hint};
pub use errors::BrowserError;
pub use models::{
    BoxFuture, BrowserConnectionState, BrowserElement, BrowserElementHint, BrowserElementRole,
    BrowserKind, BrowserLaunchConfig, BrowserOperation, BrowserOperationResult, BrowserSession,
    BrowserTab, BrowserTarget, BrowserTargetIdentity, BrowserWaitCondition, CdpEvent, CdpTransport,
    MockCdpTransport, default_automation_profile_dir, extract_origin, is_safe_http_url,
    redact_sensitive_text, validate_loopback_http_url, validate_loopback_ws_url,
    validate_navigation_url,
};
pub use transport::{
    BrowserTransport, BrowserTransportKind, ExternalCdpTransport, NativeMessagingCdpTransport,
};
