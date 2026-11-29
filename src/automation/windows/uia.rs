use crate::automation::platform::{
    AutomationError, EditableControlInfo, UiAutomationBackend, UiaSearchOptions,
};
use crate::execution::cancellation::TaskToken;

/// Windows UI Automation backend isolated to a dedicated COM STA worker thread (`vca-uia-sta`).
/// Full implementation is owned by Phase 4 Agent A.
#[derive(Debug, Default)]
pub struct WindowsUiaWorker;

impl WindowsUiaWorker {
    pub fn new() -> Result<Self, AutomationError> {
        Ok(Self)
    }
}

impl UiAutomationBackend for WindowsUiaWorker {
    fn discover_editable_controls(
        &self,
        _hwnd: isize,
        _options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Vec<EditableControlInfo>, AutomationError> {
        if token.is_some_and(TaskToken::is_stale) {
            return Err(AutomationError::UiaCancelled(
                "cancelled before UIA discovery".to_string(),
            ));
        }
        Ok(Vec::new())
    }

    fn focused_control(
        &self,
        _hwnd: isize,
        _options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<Option<EditableControlInfo>, AutomationError> {
        if token.is_some_and(TaskToken::is_stale) {
            return Err(AutomationError::UiaCancelled(
                "cancelled before UIA focused inspection".to_string(),
            ));
        }
        Ok(None)
    }

    fn focus_control(
        &self,
        control: &EditableControlInfo,
        _options: &UiaSearchOptions,
        token: Option<&TaskToken>,
    ) -> Result<EditableControlInfo, AutomationError> {
        if token.is_some_and(TaskToken::is_stale) {
            return Err(AutomationError::UiaCancelled(
                "cancelled before UIA focus_control".to_string(),
            ));
        }
        Ok(control.clone())
    }
}
