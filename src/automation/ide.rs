use crate::automation::controls::{
    EditableControlValidator, EditableResolution, EditableTargetSelector,
};
use crate::automation::platform::{EditableControlInfo, WindowInfo};

/// Supported IDE / editor categories with specific prompt-field discovery heuristics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdeKind {
    Antigravity,
    VsCode,
    Notepad,
    GenericEditor,
}

/// Structured profile describing how to validate and select prompt fields for an editor.
#[derive(Debug, Clone)]
pub struct IdeTargetProfile {
    pub kind: IdeKind,
    pub selector: EditableTargetSelector,
}

/// Resolution result for IDE/editor prompt targeting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdePromptResolution {
    Selected(EditableControlInfo),
    Ambiguous {
        prompt: String,
        candidates: Vec<EditableControlInfo>,
    },
    NotFound(String),
}

/// Resolves safe prompt fields inside Antigravity IDE, VS Code, and desktop editors.
/// Expanded by Phase 4 Agent E.
pub struct IdeTargetResolver;

impl IdeTargetResolver {
    pub fn classify_window(win: &WindowInfo) -> Option<IdeKind> {
        let proc_lower = win.process_name.to_ascii_lowercase();
        let title_lower = win.title.to_ascii_lowercase();
        if proc_lower.contains("antigravity") || title_lower.contains("antigravity") {
            Some(IdeKind::Antigravity)
        } else if proc_lower == "code.exe" || title_lower.contains("visual studio code") {
            Some(IdeKind::VsCode)
        } else if proc_lower == "notepad.exe" {
            Some(IdeKind::Notepad)
        } else {
            None
        }
    }

    pub fn resolve_prompt_control(
        kind: IdeKind,
        controls: &[EditableControlInfo],
    ) -> IdePromptResolution {
        let selector = EditableTargetSelector {
            app_id: format!("{kind:?}"),
            label_hint: None,
            prefer_focused: true,
            allow_password_fields: false,
        };
        match EditableControlValidator::resolve_candidates(controls, &selector) {
            Ok(EditableResolution::Selected(c)) => IdePromptResolution::Selected(c),
            Ok(EditableResolution::Ambiguous { prompt, candidates }) => {
                IdePromptResolution::Ambiguous { prompt, candidates }
            }
            Ok(EditableResolution::NoneFound { reason }) => IdePromptResolution::NotFound(reason),
            Err(err) => IdePromptResolution::NotFound(err.to_string()),
        }
    }
}
