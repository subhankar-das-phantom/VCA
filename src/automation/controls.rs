use crate::automation::platform::{AutomationError, EditableControlInfo};

/// Criteria used to validate and select a safe, unambiguous editable target control.
#[derive(Debug, Clone, Default)]
pub struct EditableTargetSelector {
    pub app_id: String,
    pub label_hint: Option<String>,
    pub prefer_focused: bool,
    pub allow_password_fields: bool,
}

/// Resolution outcome for candidate editable controls discovered via UIA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditableResolution {
    Selected(EditableControlInfo),
    Ambiguous {
        prompt: String,
        candidates: Vec<EditableControlInfo>,
    },
    NoneFound {
        reason: String,
    },
}

/// Pure validation & disambiguation rules for editable desktop controls.
/// Expanded by Phase 4 Agent C.
pub struct EditableControlValidator;

impl EditableControlValidator {
    pub fn is_safe_editable(control: &EditableControlInfo, allow_password: bool) -> bool {
        control.is_enabled
            && !control.is_offscreen
            && !control.is_read_only
            && (allow_password || !control.is_password)
            && control.supports_text_or_value
    }

    pub fn resolve_candidates(
        controls: &[EditableControlInfo],
        selector: &EditableTargetSelector,
    ) -> Result<EditableResolution, AutomationError> {
        let valid: Vec<EditableControlInfo> = controls
            .iter()
            .filter(|c| Self::is_safe_editable(c, selector.allow_password_fields))
            .cloned()
            .collect();

        if valid.is_empty() {
            return Ok(EditableResolution::NoneFound {
                reason: format!("no enabled editable control found in '{}'", selector.app_id),
            });
        }
        if valid.len() == 1 {
            return Ok(EditableResolution::Selected(valid[0].clone()));
        }
        if selector.prefer_focused
            && let Some(focused) = valid.iter().find(|c| c.has_keyboard_focus)
        {
            return Ok(EditableResolution::Selected(focused.clone()));
        }
        Ok(EditableResolution::Ambiguous {
            prompt: format!(
                "Multiple editable controls found in '{}'; please focus or name the target field.",
                selector.app_id
            ),
            candidates: valid,
        })
    }
}
