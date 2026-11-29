use serde::{Deserialize, Serialize};

/// Authoritative risk classification assigned by the Rust safety policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RiskLevel {
    Safe,
    Confirm,
    Blocked,
}

/// Decision returned by `SafetyPolicy::evaluate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SafetyVerdict {
    Allowed,
    RequiresConfirmation { reason: String, summary: String },
    Blocked { reason: String },
}

impl SafetyVerdict {
    pub fn risk_level(&self) -> RiskLevel {
        match self {
            Self::Allowed => RiskLevel::Safe,
            Self::RequiresConfirmation { .. } => RiskLevel::Confirm,
            Self::Blocked { .. } => RiskLevel::Blocked,
        }
    }
}
