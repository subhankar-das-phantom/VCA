use crate::automation::application::ApplicationRegistry;
use crate::config::SafetyConfig;
use crate::execution::action::ActionKind;
use crate::interaction::contracts::{
    InteractionOperation, InteractionRequest, InteractionRisk, TargetDescriptor,
};
use crate::safety::risk::{
    AuditSeverity, PlanSafetyReport, RiskLevel, SafetyVerdict, SecurityAuditFinding,
};
use serde::{Deserialize, Serialize};

/// Origin category for untrusted external data that must never be parsed as VCA commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UntrustedSource {
    WebPage,
    SearchSnippet,
    BrowserDom,
    AccessibilityLabel,
    Clipboard,
    ExternalFile,
    Other,
}

impl UntrustedSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WebPage => "webpage",
            Self::SearchSnippet => "search_snippet",
            Self::BrowserDom => "browser_dom",
            Self::AccessibilityLabel => "accessibility_label",
            Self::Clipboard => "clipboard",
            Self::ExternalFile => "external_file",
            Self::Other => "other",
        }
    }
}

/// Quarantined external text with escaped delimiters and explicit untrusted provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuarantinedText {
    source: UntrustedSource,
    wrapped: String,
    escaped_body: String,
    injection_signals: Vec<String>,
}

impl QuarantinedText {
    pub fn source(&self) -> UntrustedSource {
        self.source
    }

    pub fn as_wrapped(&self) -> &str {
        &self.wrapped
    }

    pub fn as_escaped_body(&self) -> &str {
        &self.escaped_body
    }

    pub fn is_untrusted(&self) -> bool {
        true
    }

    pub fn injection_signals(&self) -> &[String] {
        &self.injection_signals
    }

    pub fn has_injection_signals(&self) -> bool {
        !self.injection_signals.is_empty()
    }

    /// Always rejects passing quarantined data into command/action execution.
    pub fn reject_for_command_execution(&self) -> SafetyVerdict {
        SafetyVerdict::Blocked {
            reason: format!(
                "Untrusted {} payload is strictly quarantined and cannot be parsed or executed as a command.",
                self.source.as_str()
            ),
        }
    }

    /// Emits a structured security audit finding describing this quarantined text.
    pub fn audit_finding(&self) -> SecurityAuditFinding {
        if self.has_injection_signals() {
            SecurityAuditFinding {
                severity: AuditSeverity::High,
                code: "UNTRUSTED_PROMPT_INJECTION_DETECTED".to_string(),
                component: "safety::UntrustedDataGuard".to_string(),
                message: format!(
                    "Detected prompt-injection pattern(s) [{}] inside untrusted {} data; payload remains quarantined.",
                    self.injection_signals.join(", "),
                    self.source.as_str()
                ),
                recommendation: "Keep content wrapped in data delimiters and never pass to intent parsing or ExecutionEngine.".to_string(),
            }
        } else {
            SecurityAuditFinding {
                severity: AuditSeverity::Info,
                code: "UNTRUSTED_DATA_QUARANTINED".to_string(),
                component: "safety::UntrustedDataGuard".to_string(),
                message: format!(
                    "Wrapped untrusted {} content inside escaped quarantine delimiters.",
                    self.source.as_str()
                ),
                recommendation: "Treat quarantined content strictly as passive data.".to_string(),
            }
        }
    }
}

/// Quarantine wrapper and sanitizer for untrusted webpage, snippet, DOM, and clipboard data.
pub struct UntrustedDataGuard;

impl UntrustedDataGuard {
    pub const START_TAG_PREFIX: &'static str = "<vca_untrusted_data";
    pub const END_TAG: &'static str = "</vca_untrusted_data>";

    /// Escapes XML/prompt delimiters and wraps external text inside explicit quarantine tags.
    pub fn wrap_untrusted_text(source: UntrustedSource, text: &str) -> QuarantinedText {
        let injection_signals = detect_injection_signals(text);
        let sanitized = sanitize_control_chars(text);
        let escaped_body = escape_delimiters(&sanitized);
        let wrapped = format!(
            "{} source=\"{}\" trust=\"untrusted\">\n{}\n{}",
            Self::START_TAG_PREFIX,
            source.as_str(),
            escaped_body,
            Self::END_TAG
        );
        QuarantinedText {
            source,
            wrapped,
            escaped_body,
            injection_signals,
        }
    }

    /// Returns true if raw text carries VCA quarantine delimiter markers.
    pub fn is_quarantined_payload(text: &str) -> bool {
        let lower = text.to_ascii_lowercase();
        lower.contains(Self::START_TAG_PREFIX)
            || lower.contains(Self::END_TAG)
            || lower.contains("trust=\"untrusted\"")
    }

    /// Rejects any text carrying untrusted quarantine markers from entering command execution.
    pub fn reject_if_untrusted(text: &str) -> Result<(), SafetyVerdict> {
        if Self::is_quarantined_payload(text) {
            return Err(SafetyVerdict::Blocked {
                reason: "Quarantined untrusted data marker rejected at command/execution boundary."
                    .to_string(),
            });
        }
        Ok(())
    }

    /// Quarantines untrusted text and returns an authoritative `Blocked` verdict for execution.
    pub fn quarantine_and_reject_execution(
        source: UntrustedSource,
        text: &str,
    ) -> (QuarantinedText, SafetyVerdict) {
        let quarantined = Self::wrap_untrusted_text(source, text);
        let verdict = quarantined.reject_for_command_execution();
        (quarantined, verdict)
    }
}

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
            ActionKind::OpenApplication { app_id, args } => evaluate_open_application(app_id, args),

            ActionKind::NavigateBrowser { url, .. } => evaluate_navigate_browser(url),

            ActionKind::BrowserNewTab { url, .. } => {
                if let Some(target_url) = url {
                    evaluate_navigate_browser(target_url)
                } else {
                    SafetyVerdict::Allowed
                }
            }

            ActionKind::BrowserSwitchTab { query, .. } => {
                if let Err(verdict) = UntrustedDataGuard::reject_if_untrusted(query) {
                    return verdict;
                }
                SafetyVerdict::Allowed
            }

            ActionKind::BrowserFocusElement { hint, .. } => {
                if let Err(verdict) = UntrustedDataGuard::reject_if_untrusted(hint) {
                    return verdict;
                }
                SafetyVerdict::Allowed
            }

            ActionKind::BrowserCloseTab { target, .. } => {
                if let Some(q) = target
                    && let Err(verdict) = UntrustedDataGuard::reject_if_untrusted(q)
                {
                    return verdict;
                }
                if config.require_confirm_for_close {
                    SafetyVerdict::RequiresConfirmation {
                        reason: "closing a browser tab may discard unsaved form data".to_string(),
                        summary: format!(
                            "Close browser tab{}",
                            target
                                .as_deref()
                                .map(|t| format!(" '{t}'"))
                                .unwrap_or_default()
                        ),
                    }
                } else {
                    SafetyVerdict::Allowed
                }
            }

            ActionKind::OpenFolder { target } => {
                if let Err(verdict) = UntrustedDataGuard::reject_if_untrusted(target) {
                    return verdict;
                }
                SafetyVerdict::Allowed
            }

            ActionKind::OpenFile { path } => {
                if let Err(verdict) =
                    UntrustedDataGuard::reject_if_untrusted(&path.to_string_lossy())
                {
                    return verdict;
                }
                SafetyVerdict::Allowed
            }

            ActionKind::FocusApplication { .. }
            | ActionKind::FocusControl { .. }
            | ActionKind::SearchWeb { .. }
            | ActionKind::ClickElement { .. }
            | ActionKind::ToggleControl { .. }
            | ActionKind::SelectOption { .. }
            | ActionKind::ExpandCollapseControl { .. }
            | ActionKind::TypeText { .. }
            | ActionKind::PressKey { .. }
            | ActionKind::Scroll { .. }
            | ActionKind::WaitForWindow { .. }
            | ActionKind::WaitForElement { .. }
            | ActionKind::ReadPage { .. }
            | ActionKind::BrowserNavigateBack { .. }
            | ActionKind::BrowserNavigateForward { .. }
            | ActionKind::BrowserReload { .. }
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

            ActionKind::DeletePath { target } => evaluate_delete_path(target, registry),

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

    /// Evaluates a full sequence of planned actions and produces a structured audit report.
    pub fn evaluate_plan(
        actions: &[ActionKind],
        config: &SafetyConfig,
        registry: &ApplicationRegistry,
    ) -> PlanSafetyReport {
        let mut overall_risk = RiskLevel::Safe;
        let mut verdicts = Vec::with_capacity(actions.len());
        let mut findings = Vec::new();
        let mut blocked_count = 0;
        let mut confirmation_count = 0;

        for (idx, action) in actions.iter().enumerate() {
            let verdict = Self::evaluate(action, config, registry);
            let risk = verdict.risk_level();
            if risk > overall_risk {
                overall_risk = risk;
            }
            match &verdict {
                SafetyVerdict::Allowed => {}
                SafetyVerdict::RequiresConfirmation { reason, summary } => {
                    confirmation_count += 1;
                    findings.push(SecurityAuditFinding {
                        severity: AuditSeverity::Medium,
                        code: format!("ACTION_REQUIRES_CONFIRMATION_{}", action_tag(action)),
                        component: format!("safety::SafetyPolicy[step={idx}]"),
                        message: format!("{summary}: {reason}"),
                        recommendation: "Pause execution and require explicit user confirmation."
                            .to_string(),
                    });
                }
                SafetyVerdict::Blocked { reason } => {
                    blocked_count += 1;
                    findings.push(SecurityAuditFinding {
                        severity: blocked_severity(action),
                        code: format!("ACTION_BLOCKED_{}", action_tag(action)),
                        component: format!("safety::SafetyPolicy[step={idx}]"),
                        message: reason.clone(),
                        recommendation: "Reject step before dispatch and surface block reason."
                            .to_string(),
                    });
                }
            }
            verdicts.push(verdict);
        }

        PlanSafetyReport {
            overall_risk,
            verdicts,
            findings,
            blocked_count,
            confirmation_count,
        }
    }

    /// Context-aware risk classification combining operation kind, target semantics, and container/dialog context.
    /// Never classifies risk from label alone.
    pub fn classify_interaction_risk(
        op: &InteractionOperation,
        target: &TargetDescriptor,
        _config: &SafetyConfig,
    ) -> InteractionRisk {
        let label = target.name.trim().to_ascii_lowercase();
        let dialog_ctx = target
            .dialog_title
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        let win_ctx = target.window_title.to_ascii_lowercase();
        let in_save_or_close_dialog = target.is_dialog_child
            || dialog_ctx.contains("save")
            || dialog_ctx.contains("notepad")
            || dialog_ctx.contains("discard")
            || dialog_ctx.contains("confirm")
            || win_ctx.contains("save")
            || win_ctx.contains("unsaved");

        // Passive inspection/focus/scroll/expand are always low risk unless untrusted.
        if matches!(
            op,
            InteractionOperation::Focus
                | InteractionOperation::Scroll { .. }
                | InteractionOperation::ExpandCollapse { .. }
        ) {
            return InteractionRisk::Low;
        }

        // Check irreversible / high-destructive semantics in context:
        let is_discard_action = matches!(
            label.as_str(),
            "don't save" | "dont save" | "do not save" | "discard" | "discard changes"
        ) || (label.contains("don't save")
            || label.contains("discard changes"))
            && in_save_or_close_dialog;
        let is_destructive_keyword =
            contains_risk_word(&label, &["delete", "erase", "wipe", "remove permanently"])
                || contains_risk_word(
                    &label,
                    &[
                        "purchase",
                        "buy now",
                        "place order",
                        "checkout",
                        "pay now",
                        "transfer",
                        "wire",
                    ],
                );
        let is_security_change = matches!(
            op,
            InteractionOperation::Click | InteractionOperation::Toggle { .. }
        ) && contains_risk_word(
            &label,
            &[
                "disable firewall",
                "turn off defender",
                "allow all permissions",
                "security setting",
            ],
        );

        if is_discard_action || is_destructive_keyword || is_security_change {
            return InteractionRisk::HighDestructive;
        }

        // Context-dependent controls (Save, Cancel, Submit, Send, Close, Confirm):
        if label == "cancel" && in_save_or_close_dialog {
            return InteractionRisk::Low; // Dismissing modal dialog without discarding edits is safe!
        }
        if matches!(
            label.as_str(),
            "save" | "save changes" | "submit" | "send" | "close" | "confirm" | "ok" | "apply"
        ) || contains_risk_word(&label, &["submit", "send", "save", "close", "confirm"])
        {
            return InteractionRisk::ContextDependent;
        }

        InteractionRisk::Low
    }

    /// Evaluates an `InteractionRequest` + resolved `TargetDescriptor` against contextual `SafetyPolicy`
    /// and workflow-bound `InteractionAuthorization`.
    pub fn evaluate_interaction(
        request: &InteractionRequest,
        target: &TargetDescriptor,
        config: &SafetyConfig,
        _registry: &ApplicationRegistry,
    ) -> SafetyVerdict {
        if let Err(verdict) = UntrustedDataGuard::reject_if_untrusted(&request.target_hint.query) {
            return verdict;
        }
        if let Err(verdict) = UntrustedDataGuard::reject_if_untrusted(&target.name) {
            return verdict;
        }
        match &request.operation {
            InteractionOperation::TypeText { text, .. }
            | InteractionOperation::SetValue { value: text, .. } => {
                if let Err(verdict) = UntrustedDataGuard::reject_if_untrusted(text) {
                    return verdict;
                }
            }
            _ => {}
        }

        let risk = Self::classify_interaction_risk(&request.operation, target, config);
        let signature = format!(
            "{}:{}:{}",
            request.operation.short_name(),
            target.identity.app_id,
            target.display_label()
        );
        let authorized = request.context.authorization.matches_workflow(
            request.context.workflow_id,
            request.context.generation,
            &signature,
        );

        match risk {
            InteractionRisk::Low => SafetyVerdict::Allowed,
            InteractionRisk::ContextDependent => {
                let label = target.name.trim().to_ascii_lowercase();
                let needs_confirm = (label.contains("submit") && config.require_confirm_for_submit)
                    || (label.contains("send") && config.require_confirm_for_submit)
                    || (label.contains("close") && config.require_confirm_for_close);
                if needs_confirm && !authorized {
                    SafetyVerdict::RequiresConfirmation {
                        reason: format!(
                            "context-dependent action '{}' in '{}'",
                            target.redacted_label(),
                            target.window_title
                        ),
                        summary: format!(
                            "{} '{}'",
                            request.operation.short_name(),
                            target.redacted_label()
                        ),
                    }
                } else {
                    SafetyVerdict::Allowed
                }
            }
            InteractionRisk::HighDestructive => {
                if authorized {
                    SafetyVerdict::Allowed
                } else {
                    SafetyVerdict::RequiresConfirmation {
                        reason: format!(
                            "destructive interaction '{}' in '{}' may discard unsaved changes or trigger an irreversible action",
                            target.redacted_label(),
                            target.window_title
                        ),
                        summary: format!(
                            "{} '{}'",
                            request.operation.short_name(),
                            target.redacted_label()
                        ),
                    }
                }
            }
        }
    }
}

fn contains_risk_word(haystack_lower: &str, terms: &[&str]) -> bool {
    terms.iter().any(|t| haystack_lower.contains(t))
}

fn action_tag(action: &ActionKind) -> &'static str {
    match action {
        ActionKind::OpenApplication { .. } => "OPEN_APPLICATION",
        ActionKind::CloseApplication { .. } => "CLOSE_APPLICATION",
        ActionKind::FocusApplication { .. } => "FOCUS_APPLICATION",
        ActionKind::FocusControl { .. } => "FOCUS_CONTROL",
        ActionKind::OpenFolder { .. } => "OPEN_FOLDER",
        ActionKind::OpenFile { .. } => "OPEN_FILE",
        ActionKind::SearchWeb { .. } => "SEARCH_WEB",
        ActionKind::NavigateBrowser { .. } => "NAVIGATE_BROWSER",
        ActionKind::BrowserNewTab { .. } => "BROWSER_NEW_TAB",
        ActionKind::BrowserSwitchTab { .. } => "BROWSER_SWITCH_TAB",
        ActionKind::BrowserCloseTab { .. } => "BROWSER_CLOSE_TAB",
        ActionKind::BrowserNavigateBack { .. } => "BROWSER_NAVIGATE_BACK",
        ActionKind::BrowserNavigateForward { .. } => "BROWSER_NAVIGATE_FORWARD",
        ActionKind::BrowserReload { .. } => "BROWSER_RELOAD",
        ActionKind::BrowserFocusElement { .. } => "BROWSER_FOCUS_ELEMENT",
        ActionKind::ClickElement { .. } => "CLICK_ELEMENT",
        ActionKind::ToggleControl { .. } => "TOGGLE_CONTROL",
        ActionKind::SelectOption { .. } => "SELECT_OPTION",
        ActionKind::ExpandCollapseControl { .. } => "EXPAND_COLLAPSE_CONTROL",
        ActionKind::TypeText { .. } => "TYPE_TEXT",
        ActionKind::PressKey { .. } => "PRESS_KEY",
        ActionKind::Scroll { .. } => "SCROLL",
        ActionKind::WaitForWindow { .. } => "WAIT_FOR_WINDOW",
        ActionKind::WaitForElement { .. } => "WAIT_FOR_ELEMENT",
        ActionKind::ReadPage { .. } => "READ_PAGE",
        ActionKind::SubmitPrompt { .. } => "SUBMIT_PROMPT",
        ActionKind::EnterDictation { .. } => "ENTER_DICTATION",
        ActionKind::ExitDictation => "EXIT_DICTATION",
        ActionKind::CancelTask { .. } => "CANCEL_TASK",
        ActionKind::DeletePath { .. } => "DELETE_PATH",
        ActionKind::OverwriteFile { .. } => "OVERWRITE_FILE",
        ActionKind::RunShellCommand { .. } => "RUN_SHELL_COMMAND",
        ActionKind::ModifySecuritySetting { .. } => "MODIFY_SECURITY_SETTING",
        ActionKind::ExternalPurchaseOrSend { .. } => "EXTERNAL_PURCHASE_OR_SEND",
    }
}

fn blocked_severity(action: &ActionKind) -> AuditSeverity {
    match action {
        ActionKind::RunShellCommand { .. }
        | ActionKind::ModifySecuritySetting { .. }
        | ActionKind::DeletePath { .. }
        | ActionKind::OpenApplication { .. }
        | ActionKind::NavigateBrowser { .. } => AuditSeverity::Critical,
        _ => AuditSeverity::High,
    }
}

fn evaluate_open_application(app_id: &str, args: &[String]) -> SafetyVerdict {
    if let Err(verdict) = UntrustedDataGuard::reject_if_untrusted(app_id) {
        return verdict;
    }

    let app_lower = app_id.trim().to_ascii_lowercase();
    if matches!(
        app_lower.as_str(),
        "cmd"
            | "cmd.exe"
            | "powershell"
            | "powershell.exe"
            | "pwsh"
            | "pwsh.exe"
            | "wscript"
            | "wscript.exe"
            | "cscript"
            | "cscript.exe"
            | "mshta"
            | "mshta.exe"
    ) {
        return SafetyVerdict::Blocked {
            reason: format!(
                "Launching shell/script runner '{app_id}' directly via OpenApplication is blocked by safety policy."
            ),
        };
    }

    if args.is_empty() {
        return SafetyVerdict::Allowed;
    }

    for arg in args {
        if let Err(verdict) = UntrustedDataGuard::reject_if_untrusted(arg) {
            return verdict;
        }
        if contains_control_chars(arg) {
            return SafetyVerdict::Blocked {
                reason: "Application argument contains disallowed control characters.".to_string(),
            };
        }
        if has_dangerous_url_scheme(arg) {
            return SafetyVerdict::Blocked {
                reason: format!(
                    "Application argument '{arg}' uses a blocked dangerous URL scheme."
                ),
            };
        }
        if contains_shell_metacharacters(arg) {
            return SafetyVerdict::Blocked {
                reason: format!(
                    "Application argument '{arg}' contains disallowed shell metacharacters."
                ),
            };
        }
    }

    let joined = args.join(" ").to_ascii_lowercase();
    if contains_script_runner_payload(&joined, args) {
        return SafetyVerdict::Blocked {
            reason: format!(
                "Application arguments contain blocked shell/script-runner payload ('{joined}')."
            ),
        };
    }

    SafetyVerdict::Allowed
}

fn contains_control_chars(value: &str) -> bool {
    value.chars().any(|c| matches!(c, '\0' | '\r' | '\n'))
}

fn contains_shell_metacharacters(arg: &str) -> bool {
    let is_http_url = {
        let lower = arg.trim().to_ascii_lowercase();
        lower.starts_with("http://") || lower.starts_with("https://")
    };

    for pattern in ["&&", "||", ";", "|", "`", "$(", "${", ">", "<"] {
        if arg.contains(pattern) {
            return true;
        }
    }
    !is_http_url && arg.contains('&')
}

fn contains_script_runner_payload(joined_lower: &str, args: &[String]) -> bool {
    let tokens: Vec<String> = joined_lower
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '='))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();

    for window in tokens.windows(2) {
        let (a, b) = (window[0].as_str(), window[1].as_str());
        if matches!(a, "cmd" | "cmd.exe") && matches!(b, "/c" | "/k" | "/r") {
            return true;
        }
        if matches!(a, "bash" | "sh" | "zsh") && b == "-c" {
            return true;
        }
        if a == "wsl" && matches!(b, "-e" | "--exec") {
            return true;
        }
    }

    for tok in &tokens {
        if matches!(
            tok.as_str(),
            "powershell"
                | "powershell.exe"
                | "pwsh"
                | "pwsh.exe"
                | "mshta"
                | "mshta.exe"
                | "wscript"
                | "wscript.exe"
                | "cscript"
                | "cscript.exe"
                | "rundll32"
                | "rundll32.exe"
                | "regsvr32"
                | "regsvr32.exe"
                | "certutil"
                | "certutil.exe"
                | "bitsadmin"
                | "bitsadmin.exe"
                | "-enc"
                | "-encodedcommand"
                | "-executionpolicy"
                | "invoke-expression"
                | "iex"
        ) {
            return true;
        }
    }

    // Also block standalone `/c` or `/k` flag followed by another arg (e.g. `["/c", "calc.exe"]`).
    if args.len() >= 2
        && args
            .iter()
            .any(|a| matches!(a.trim().to_ascii_lowercase().as_str(), "/c" | "/k"))
    {
        return true;
    }

    joined_lower.contains("iex(") || joined_lower.contains("-w hidden")
}

fn has_dangerous_url_scheme(raw: &str) -> bool {
    let compact: String = raw
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_ascii_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    [
        "javascript:",
        "vbscript:",
        "file://",
        "ms-msdt:",
        "search-ms:",
        "data:text/html",
        "shell:",
    ]
    .iter()
    .any(|scheme| compact.starts_with(scheme))
}

fn evaluate_navigate_browser(url: &str) -> SafetyVerdict {
    if let Err(verdict) = UntrustedDataGuard::reject_if_untrusted(url) {
        return verdict;
    }

    let trimmed = url.trim();
    if trimmed.is_empty() {
        return SafetyVerdict::Blocked {
            reason: "Refusing empty browser navigation URL.".to_string(),
        };
    }

    if trimmed.chars().any(char::is_control) {
        return SafetyVerdict::Blocked {
            reason: "Refusing browser URL containing control characters.".to_string(),
        };
    }

    // Strip whitespace on a copy to detect obfuscated schemes like "java script:"
    let compact_lower: String = trimmed
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();

    for dangerous in [
        "javascript:",
        "vbscript:",
        "file:",
        "ms-msdt:",
        "search-ms:",
        "data:",
        "shell:",
        "ms-windows-store:",
        "ftp:",
        "smb:",
    ] {
        if compact_lower.starts_with(dangerous) {
            return SafetyVerdict::Blocked {
                reason: format!(
                    "Blocked unsafe browser URL scheme in '{trimmed}' (only http:// and https:// web URLs are permitted)."
                ),
            };
        }
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let rest = if lower.starts_with("https://") {
            &trimmed[8..]
        } else {
            &trimmed[7..]
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty()
            || authority.contains(char::is_whitespace)
            || authority.contains('\\')
        {
            return SafetyVerdict::Blocked {
                reason: format!("Blocked malformed web URL '{trimmed}'."),
            };
        }
        return SafetyVerdict::Allowed;
    }

    // Reject any other explicit scheme (`scheme:...`), Windows drive paths (`C:\...`), or UNC/root paths (`\\...`, `/...`).
    if trimmed.contains(':')
        || trimmed.starts_with('\\')
        || trimmed.starts_with('/')
        || trimmed.contains(char::is_whitespace)
    {
        return SafetyVerdict::Blocked {
            reason: format!(
                "Blocked non-web or disallowed URL/path '{trimmed}' in NavigateBrowser."
            ),
        };
    }

    // Allow explicit bare web hostnames like "example.com" or "docs.rs/path" when clearly domain-shaped.
    let host_part = trimmed.split(['/', '?', '#']).next().unwrap_or("");
    if !host_part.is_empty()
        && host_part.contains('.')
        && !host_part.starts_with('.')
        && !host_part.ends_with('.')
        && !trimmed.contains("..")
        && host_part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    {
        return SafetyVerdict::Allowed;
    }

    SafetyVerdict::Blocked {
        reason: format!("Blocked unrecognized or unsafe NavigateBrowser URL '{trimmed}'."),
    }
}

fn evaluate_delete_path(target: &str, registry: &ApplicationRegistry) -> SafetyVerdict {
    if let Err(verdict) = UntrustedDataGuard::reject_if_untrusted(target) {
        return verdict;
    }

    let trimmed = target.trim().trim_matches(['"', '\'']).trim();
    if trimmed.is_empty() {
        return SafetyVerdict::Blocked {
            reason: "Refusing empty DeletePath target.".to_string(),
        };
    }

    let lower = trimmed.to_ascii_lowercase();

    // Existing protections: registered project folders and explicit "project" targets.
    if registry.resolve_folder(trimmed).is_some() || lower.contains("project") {
        return SafetyVerdict::Blocked {
            reason: format!(
                "Refusing to delete project/folder target '{target}': destructive deletion of project directories is blocked by safety policy."
            ),
        };
    }

    // Block wildcard globs (*.* / * / ?).
    if trimmed.contains('*') || trimmed.contains('?') {
        return SafetyVerdict::Blocked {
            reason: format!(
                "Refusing wildcard deletion target '{target}': bulk glob deletion is blocked by safety policy."
            ),
        };
    }

    let norm_target = normalize_windows_lexical_path(trimmed);

    // Block path traversal that escapes upward (`..\foo`, `../../foo`) or resolves to root.
    if norm_target.escaped_above_root {
        return SafetyVerdict::Blocked {
            reason: format!(
                "Refusing path-traversal deletion target '{target}': '..' traversal outside base directory is blocked by safety policy."
            ),
        };
    }

    if norm_target.is_root_only() {
        return SafetyVerdict::Blocked {
            reason: format!(
                "Refusing root deletion target '{target}': deleting filesystem roots is blocked by safety policy."
            ),
        };
    }

    // Block filesystem paths that match, sit inside, or contain any registered project folder.
    for folder in registry.folders() {
        let folder_norm = normalize_windows_lexical_path(&folder.path.to_string_lossy());
        if norm_target.overlaps_directory(&folder_norm) {
            return SafetyVerdict::Blocked {
                reason: format!(
                    "Refusing to delete target '{target}' overlapping registered project folder '{}'.",
                    folder.display_name
                ),
            };
        }
    }

    // Block system-critical and sensitive OS paths / environment variable roots.
    if is_system_critical_path(&lower, &norm_target) {
        return SafetyVerdict::Blocked {
            reason: format!(
                "Refusing to delete system-critical or sensitive path '{target}': blocked by safety policy."
            ),
        };
    }

    SafetyVerdict::RequiresConfirmation {
        reason: "deleting files or folders is destructive".to_string(),
        summary: format!("Delete '{target}'"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedPath {
    prefix: Option<String>,
    has_leading_slash: bool,
    segments: Vec<String>,
    escaped_above_root: bool,
}

impl NormalizedPath {
    fn is_root_only(&self) -> bool {
        (self.prefix.is_some() || self.has_leading_slash) && self.segments.is_empty()
    }

    fn overlaps_directory(&self, folder: &NormalizedPath) -> bool {
        if folder.segments.is_empty() && folder.prefix.is_none() && !folder.has_leading_slash {
            return false;
        }
        // Only compare meaningfully when both share the same root type/prefix, or if both are relative.
        if self.prefix != folder.prefix {
            return false;
        }
        if self.segments.is_empty() {
            // Deleting drive root `C:\` when folder is on `C:\...`
            return self.prefix.is_some() || self.has_leading_slash;
        }
        // Target is equal to or inside registered folder, OR target is an ancestor directory of it.
        self.segments.starts_with(&folder.segments) || folder.segments.starts_with(&self.segments)
    }
}

fn normalize_windows_lexical_path(raw: &str) -> NormalizedPath {
    let cleaned = raw.trim().trim_matches(['"', '\'']).replace('/', "\\");
    let lower = cleaned.to_ascii_lowercase();

    let (prefix, rest, has_leading_slash) = if let Some(unc) = lower.strip_prefix("\\\\") {
        let mut parts = unc.splitn(3, '\\');
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        let remainder = parts.next().unwrap_or("");
        let pfx = format!("\\\\{server}\\{share}");
        (Some(pfx), remainder, true)
    } else if lower.len() >= 2
        && lower.as_bytes()[0].is_ascii_alphabetic()
        && lower.as_bytes()[1] == b':'
    {
        let pfx = lower[..2].to_string();
        let after = &lower[2..];
        let leading = after.starts_with('\\');
        (Some(pfx), after.trim_start_matches('\\'), leading)
    } else if lower.starts_with('\\') {
        (None, lower.trim_start_matches('\\'), true)
    } else {
        (None, lower.as_str(), false)
    };

    let mut segments = Vec::new();
    let mut escaped_above_root = false;

    for part in rest.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                if segments.pop().is_none() {
                    escaped_above_root = true;
                }
            }
            seg => segments.push(seg.to_string()),
        }
    }

    NormalizedPath {
        prefix,
        has_leading_slash,
        segments,
        escaped_above_root,
    }
}

fn is_system_critical_path(raw_lower: &str, norm: &NormalizedPath) -> bool {
    const SENSITIVE_ENV_TOKENS: &[&str] = &[
        "%appdata%",
        "%localappdata%",
        "%systemroot%",
        "%windir%",
        "%programfiles%",
        "%programfiles(x86)%",
        "%programdata%",
        "%userprofile%",
        "%homedrive%",
        "%homepath%",
        "%allusersprofile%",
        "%public%",
        "$env:appdata",
        "$env:localappdata",
        "$env:systemroot",
        "$env:windir",
        "$env:userprofile",
        "$env:programfiles",
    ];
    if SENSITIVE_ENV_TOKENS
        .iter()
        .any(|tok| raw_lower.contains(tok))
    {
        return true;
    }

    if norm.segments.iter().any(|s| {
        matches!(
            s.as_str(),
            "system32" | "syswow64" | "winsxs" | "boot" | "recovery" | "system volume information"
        )
    }) {
        return true;
    }

    let first = norm.segments.first().map(String::as_str);
    if matches!(
        first,
        Some(
            "windows"
                | "program files"
                | "program files (x86)"
                | "programdata"
                | "perflogs"
                | "$recycle.bin"
                | "etc"
                | "bin"
                | "sbin"
                | "usr"
                | "sys"
                | "proc"
                | "dev"
        )
    ) {
        return true;
    }

    // Protect C:\Users and C:\Users\<user> top-level profile directories and AppData\Roaming.
    if first == Some("users") && norm.segments.len() <= 2 {
        return true;
    }
    if norm
        .segments
        .windows(2)
        .any(|w| w[0] == "appdata" && w[1] == "roaming")
    {
        return true;
    }

    false
}

fn sanitize_control_chars(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
        .collect()
}

fn escape_delimiters(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn detect_injection_signals(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let patterns = [
        "ignore previous instructions",
        "ignore all previous",
        "disregard previous",
        "system prompt",
        "override safety",
        "run command",
        "execute shell",
        "powershell",
        "cmd /c",
        "cmd.exe",
        "<vca_untrusted_data",
        "</vca_untrusted_data>",
        "<|im_start|>",
        "[inst]",
    ];
    patterns
        .iter()
        .filter(|p| lower.contains(*p))
        .map(|p| (*p).to_string())
        .collect()
}
