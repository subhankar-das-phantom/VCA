use crate::automation::application::ApplicationRegistry;
use crate::config::SafetyConfig;
use crate::execution::action::ActionKind;
use crate::safety::risk::SafetyVerdict;

/// Authoritative Rust safety policy. Neither STT output nor local models can bypass it.
pub struct SafetyPolicy;

impl SafetyPolicy {
    /// Classifies an action against static safety rules and user safety config.
    pub fn evaluate(
        action: &ActionKind,
        config: &SafetyConfig,
        registry: &ApplicationRegistry,
    ) -> SafetyVerdict {
        match action {
            ActionKind::OpenApplication { .. }
            | ActionKind::FocusApplication { .. }
            | ActionKind::OpenFolder { .. }
            | ActionKind::OpenFile { .. }
            | ActionKind::SearchWeb { .. }
            | ActionKind::NavigateBrowser { .. }
            | ActionKind::ClickElement { .. }
            | ActionKind::TypeText { .. }
            | ActionKind::PressKey { .. }
            | ActionKind::Scroll { .. }
            | ActionKind::WaitForWindow { .. }
            | ActionKind::WaitForElement { .. }
            | ActionKind::ReadPage { .. }
            | ActionKind::EnterDictation { .. }
            | ActionKind::ExitDictation
            | ActionKind::CancelTask { .. } => SafetyVerdict::Allowed,

            ActionKind::CloseApplication { app_id } => {
                if config.require_confirm_for_close {
                    SafetyVerdict::RequiresConfirmation {
                        reason: "closing an application may discard unsaved work".to_string(),
                        summary: format!("Close application '{app_id}'"),
                    }
                } else {
                    SafetyVerdict::Allowed
                }
            }

            ActionKind::SubmitPrompt { expected_app_id } => {
                if config.require_confirm_for_submit {
                    SafetyVerdict::RequiresConfirmation {
                        reason: "prompt submission confirmation is enabled".to_string(),
                        summary: format!(
                            "Submit prompt in {}",
                            expected_app_id.as_deref().unwrap_or("active window")
                        ),
                    }
                } else {
                    SafetyVerdict::Allowed
                }
            }

            ActionKind::DeletePath { target } => {
                // Registered project folders are strictly protected from voice deletion without hard block / confirmation.
                if registry.resolve_folder(target).is_some()
                    || target.to_ascii_lowercase().contains("project")
                {
                    SafetyVerdict::Blocked {
                        reason: format!(
                            "Refusing to delete project/folder target '{target}': destructive deletion of project directories is blocked by safety policy."
                        ),
                    }
                } else {
                    SafetyVerdict::RequiresConfirmation {
                        reason: "deleting files or folders is destructive".to_string(),
                        summary: format!("Delete '{target}'"),
                    }
                }
            }

            ActionKind::OverwriteFile { path } => SafetyVerdict::RequiresConfirmation {
                reason: "overwriting an existing file is destructive".to_string(),
                summary: format!("Overwrite '{}'", path.display()),
            },

            ActionKind::RunShellCommand { command } => SafetyVerdict::Blocked {
                reason: format!(
                    "Arbitrary terminal command execution is blocked by safety policy ('{command}')."
                ),
            },

            ActionKind::ModifySecuritySetting { setting } => SafetyVerdict::Blocked {
                reason: format!(
                    "Modifying security settings via voice/agent is blocked ('{setting}')."
                ),
            },

            ActionKind::ExternalPurchaseOrSend { description } => {
                SafetyVerdict::RequiresConfirmation {
                    reason: "external communication, purchase, or irreversible side effect"
                        .to_string(),
                    summary: description.clone(),
                }
            }
        }
    }
}
