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

    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }

    pub fn requires_confirmation(&self) -> bool {
        matches!(self, Self::RequiresConfirmation { .. })
    }

    pub fn is_blocked(&self) -> bool {
        matches!(self, Self::Blocked { .. })
    }
}

/// Severity classification for security audit findings across the VCA pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AuditSeverity {
    Info,
    Low,
    Medium,
    High,
    Critical,
}

/// Structured security finding produced during safety evaluation or security auditing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityAuditFinding {
    pub severity: AuditSeverity,
    pub code: String,
    pub component: String,
    pub message: String,
    pub recommendation: String,
}

/// Aggregated safety assessment for a multi-step action plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSafetyReport {
    pub overall_risk: RiskLevel,
    pub verdicts: Vec<SafetyVerdict>,
    pub findings: Vec<SecurityAuditFinding>,
    pub blocked_count: usize,
    pub confirmation_count: usize,
}

impl PlanSafetyReport {
    pub fn is_fully_allowed(&self) -> bool {
        self.overall_risk == RiskLevel::Safe
    }

    pub fn has_blocked(&self) -> bool {
        self.blocked_count > 0
    }

    pub fn requires_confirmation(&self) -> bool {
        self.confirmation_count > 0
    }
}
