pub mod browser_cdp;
pub mod contracts;
pub mod coordinator;
pub mod native_uia;
pub mod resolver;

pub use browser_cdp::BrowserCdpBackend;
pub use contracts::{
    BackendKind, ExpandDesiredState, InteractionAuthorization, InteractionBackend,
    InteractionContext, InteractionError, InteractionOperation, InteractionPattern,
    InteractionRequest, InteractionResult, InteractionRisk, TargetDescriptor, TargetHint,
    TargetIdentity, TargetKind, TargetResolution, ToggleDesiredState,
};
pub use coordinator::InteractionCoordinator;
pub use native_uia::NativeUiaBackend;
pub use resolver::{TargetResolver, summarize_candidates};
