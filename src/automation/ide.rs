use crate::automation::controls::{
    EditableControlValidator, EditableTargetSelector, matches_hint_tokens,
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

impl IdeKind {
    /// Returns the canonical normalized application identifier for this IDE kind.
    pub fn app_id(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::VsCode => "vscode",
            Self::Notepad => "notepad",
            Self::GenericEditor => "generic_editor",
        }
    }
}

/// Functional role of a discovered editable control inside an IDE or editor window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdePromptRole {
    ChatPromptInput,
    CodeEditor,
    SearchInput,
    TerminalInput,
    PlainDocument,
    Other,
}

/// Structured profile describing how to validate and select prompt fields for an editor.
#[derive(Debug, Clone)]
pub struct IdeTargetProfile {
    pub kind: IdeKind,
    pub selector: EditableTargetSelector,
}

impl IdeTargetProfile {
    /// Builds the default safe validation and selection profile for `kind`.
    pub fn for_kind(kind: IdeKind) -> Self {
        Self {
            kind,
            selector: EditableTargetSelector {
                app_id: kind.app_id().to_string(),
                label_hint: None,
                prefer_focused: true,
                allow_password_fields: false,
            },
        }
    }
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

/// Builds a concise, human-readable summary of candidate input controls for disambiguation prompts.
pub fn build_prompt_hint_summary(candidates: &[EditableControlInfo]) -> String {
    if candidates.is_empty() {
        return "none".to_string();
    }
    candidates
        .iter()
        .map(describe_candidate_label)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolves safe prompt fields inside Antigravity IDE, VS Code, and desktop editors.
/// Expanded by Phase 4 Agent E.
pub struct IdeTargetResolver;

impl IdeTargetResolver {
    /// Classifies a visible top-level window into an `IdeKind`, explicitly excluding web browsers.
    pub fn classify_window(win: &WindowInfo) -> Option<IdeKind> {
        let proc_lower = win.process_name.trim().to_ascii_lowercase();
        let exe_name_lower = win
            .exe_path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let title_lower = win.title.trim().to_ascii_lowercase();

        // Keep browser automation (CDP) strictly separated from desktop IDE workflows,
        // even when a browser tab title mentions an IDE name.
        if is_browser_process(&proc_lower)
            || is_browser_process(&exe_name_lower)
            || is_browser_title(&title_lower)
        {
            return None;
        }

        if proc_lower.contains("antigravity")
            || exe_name_lower.contains("antigravity")
            || title_lower.contains("antigravity")
        {
            Some(IdeKind::Antigravity)
        } else if is_vscode_process(&proc_lower)
            || is_vscode_process(&exe_name_lower)
            || title_lower.contains("visual studio code")
        {
            Some(IdeKind::VsCode)
        } else if is_notepad_process(&proc_lower)
            || is_notepad_process(&exe_name_lower)
            || title_lower == "notepad"
            || title_lower.ends_with("- notepad")
        {
            Some(IdeKind::Notepad)
        } else if is_generic_editor_process(&proc_lower)
            || is_generic_editor_process(&exe_name_lower)
            || is_generic_editor_title(&title_lower)
        {
            Some(IdeKind::GenericEditor)
        } else {
            None
        }
    }

    /// Classifies a normalized application ID, alias, or executable name into an `IdeKind`.
    pub fn classify_app_id(app_id: &str) -> Option<IdeKind> {
        let norm = app_id.trim().to_ascii_lowercase();
        if norm.is_empty() || is_browser_app_id(&norm) {
            return None;
        }

        if norm.contains("antigravity") {
            Some(IdeKind::Antigravity)
        } else if matches!(
            norm.as_str(),
            "vscode"
                | "vs code"
                | "vs_code"
                | "visual studio code"
                | "code"
                | "code.exe"
                | "code - insiders.exe"
                | "vscodium"
                | "vscodium.exe"
        ) {
            Some(IdeKind::VsCode)
        } else if matches!(norm.as_str(), "notepad" | "notepad.exe") {
            Some(IdeKind::Notepad)
        } else if matches!(
            norm.as_str(),
            "editor"
                | "generic_editor"
                | "genericeditor"
                | "generic editor"
                | "notepad++"
                | "notepad++.exe"
                | "sublime"
                | "sublime_text"
                | "sublime_text.exe"
                | "cursor"
                | "cursor.exe"
                | "windsurf"
                | "windsurf.exe"
                | "zed"
                | "zed.exe"
                | "wordpad"
                | "wordpad.exe"
        ) {
            Some(IdeKind::GenericEditor)
        } else {
            None
        }
    }

    /// Classifies the semantic role of an editable control using safety and UIA metadata hints.
    pub fn classify_control_role(kind: IdeKind, control: &EditableControlInfo) -> IdePromptRole {
        if !EditableControlValidator::is_safe_editable(control, false) {
            return IdePromptRole::Other;
        }

        let name_lower = control.name.trim().to_ascii_lowercase();
        let id_lower = control.automation_id.trim().to_ascii_lowercase();
        let class_lower = control.class_name.trim().to_ascii_lowercase();
        let type_lower = control.control_type.trim().to_ascii_lowercase();
        let combined = format!("{name_lower} {id_lower} {class_lower}");

        // Classify search/filter and terminal inputs before generic "input" matching so
        // controls like `search-input` or `terminal-input` are never misclassified as chat prompts.
        if contains_any(
            &combined,
            &[
                "search",
                "find",
                "filter",
                "replace",
                "quick open",
                "quickopen",
                "command palette",
                "palette",
            ],
        ) {
            return IdePromptRole::SearchInput;
        }

        if contains_any(
            &combined,
            &["terminal", "xterm", "powershell", "cmd.exe", "shell"],
        ) {
            return IdePromptRole::TerminalInput;
        }

        if contains_any(&combined, &["transcript", "history", "viewer", "output"])
            && !contains_any(&combined, &["input", "prompt", "compose", "ask"])
        {
            return IdePromptRole::Other;
        }

        if matches!(
            kind,
            IdeKind::Antigravity | IdeKind::VsCode | IdeKind::GenericEditor
        ) {
            let is_prompt_keyword = contains_any(
                &combined,
                &[
                    "chat",
                    "prompt",
                    "ask",
                    "message",
                    "compose",
                    "agent",
                    "copilot",
                    "assistant",
                    "cascade",
                ],
            );
            let is_generic_prompt_input = combined.contains("input")
                && !contains_any(
                    &combined,
                    &[
                        "editor", "code", "rename", "line", "column", "url", "address",
                    ],
                );
            if is_prompt_keyword || is_generic_prompt_input {
                return IdePromptRole::ChatPromptInput;
            }
        }

        if kind == IdeKind::Notepad
            && (matches!(type_lower.as_str(), "document" | "edit")
                || combined.contains("text editor")
                || combined.contains("notepad"))
        {
            return IdePromptRole::PlainDocument;
        }

        if matches!(
            kind,
            IdeKind::Antigravity | IdeKind::VsCode | IdeKind::GenericEditor
        ) && contains_any(
            &combined,
            &[
                "editor",
                "monaco",
                "source",
                "code",
                "buffer",
                "view-lines",
                "workbench.parts.editor",
            ],
        ) {
            return IdePromptRole::CodeEditor;
        }

        if kind == IdeKind::GenericEditor && matches!(type_lower.as_str(), "document" | "edit") {
            return IdePromptRole::PlainDocument;
        }

        IdePromptRole::Other
    }

    /// Resolves a safe target input control using default IDE heuristics (delegates with no explicit intent).
    pub fn resolve_prompt_control(
        kind: IdeKind,
        controls: &[EditableControlInfo],
    ) -> IdePromptResolution {
        Self::resolve_prompt_control_with_intent(kind, controls, None, None)
    }

    /// Resolves a safe target input control with optional role intent and label hint,
    /// enforcing a strict ambiguity policy rather than guessing.
    pub fn resolve_prompt_control_with_intent(
        kind: IdeKind,
        controls: &[EditableControlInfo],
        requested_role: Option<IdePromptRole>,
        label_hint: Option<&str>,
    ) -> IdePromptResolution {
        let profile = IdeTargetProfile::for_kind(kind);
        let valid: Vec<EditableControlInfo> = controls
            .iter()
            .filter(|c| {
                EditableControlValidator::is_safe_editable(
                    c,
                    profile.selector.allow_password_fields,
                )
            })
            .cloned()
            .collect();

        if valid.is_empty() {
            return IdePromptResolution::NotFound(format!(
                "no enabled editable control found in '{}'",
                profile.selector.app_id
            ));
        }

        let normalized_hint = label_hint.map(str::trim).filter(|s| !s.is_empty());

        if valid.len() == 1 {
            let sole = &valid[0];
            if let Some(hint) = normalized_hint
                && !matches_label_hint(sole, hint)
            {
                return IdePromptResolution::NotFound(format!(
                    "no editable control matching '{hint}' found in '{}' (available: {})",
                    profile.selector.app_id,
                    build_prompt_hint_summary(&valid)
                ));
            }
            if let Some(role) = requested_role {
                let sole_role = Self::classify_control_role(kind, sole);
                if sole_role != role && sole_role != IdePromptRole::Other {
                    return IdePromptResolution::NotFound(format!(
                        "no {role:?} control found in '{}' (only {sole_role:?} '{}' is editable)",
                        profile.selector.app_id,
                        describe_candidate_label(sole)
                    ));
                }
            }
            return IdePromptResolution::Selected(sole.clone());
        }

        if let Some(hint) = normalized_hint {
            return resolve_by_label_hint(&valid, hint, &profile.selector.app_id);
        }

        if let Some(role) = requested_role {
            let role_matches: Vec<EditableControlInfo> = valid
                .iter()
                .filter(|c| Self::classify_control_role(kind, c) == role)
                .cloned()
                .collect();

            if role_matches.len() == 1 {
                let candidate = &role_matches[0];
                let any_other_unclassified = valid.iter().any(|c| {
                    c != candidate && Self::classify_control_role(kind, c) == IdePromptRole::Other
                });
                if candidate.has_keyboard_focus || !any_other_unclassified {
                    return IdePromptResolution::Selected(candidate.clone());
                }
                return IdePromptResolution::Ambiguous {
                    prompt: format!(
                        "Multiple plausible editor inputs found in '{}' while targeting {role:?}: {}",
                        profile.selector.app_id,
                        build_prompt_hint_summary(&valid)
                    ),
                    candidates: valid,
                };
            }

            if role_matches.len() >= 2 {
                let focused: Vec<EditableControlInfo> = role_matches
                    .iter()
                    .filter(|c| c.has_keyboard_focus)
                    .cloned()
                    .collect();
                if focused.len() == 1 {
                    return IdePromptResolution::Selected(focused[0].clone());
                }
                return IdePromptResolution::Ambiguous {
                    prompt: format!(
                        "Multiple plausible {role:?} inputs found in '{}': {}",
                        profile.selector.app_id,
                        build_prompt_hint_summary(&role_matches)
                    ),
                    candidates: role_matches,
                };
            }

            // 0 controls matched `requested_role`.
            let any_unclassified = valid
                .iter()
                .any(|c| Self::classify_control_role(kind, c) == IdePromptRole::Other);
            if !any_unclassified {
                return IdePromptResolution::NotFound(format!(
                    "no {role:?} control found in '{}' (available: {})",
                    profile.selector.app_id,
                    build_prompt_hint_summary(&valid)
                ));
            }
            return IdePromptResolution::Ambiguous {
                prompt: format!(
                    "Multiple plausible editor inputs found in '{}'; none explicitly matched {role:?}: {}",
                    profile.selector.app_id,
                    build_prompt_hint_summary(&valid)
                ),
                candidates: valid,
            };
        }

        // `requested_role` is None and >= 2 safe editable controls exist.
        let focused: Vec<EditableControlInfo> = valid
            .iter()
            .filter(|c| c.has_keyboard_focus)
            .cloned()
            .collect();
        if focused.len() == 1 {
            IdePromptResolution::Selected(focused[0].clone())
        } else {
            IdePromptResolution::Ambiguous {
                prompt: format!(
                    "Multiple plausible editor inputs found in '{}': {}",
                    profile.selector.app_id,
                    build_prompt_hint_summary(&valid)
                ),
                candidates: valid,
            }
        }
    }

    /// Formats candidate control labels into a readable summary string.
    pub fn build_prompt_hint_summary(candidates: &[EditableControlInfo]) -> String {
        build_prompt_hint_summary(candidates)
    }
}

fn resolve_by_label_hint(
    valid: &[EditableControlInfo],
    hint: &str,
    app_id: &str,
) -> IdePromptResolution {
    let hint_lower = hint.to_ascii_lowercase();
    let exact: Vec<EditableControlInfo> = valid
        .iter()
        .filter(|c| {
            c.name.trim().to_ascii_lowercase() == hint_lower
                || c.automation_id.trim().to_ascii_lowercase() == hint_lower
        })
        .cloned()
        .collect();

    if exact.len() == 1 {
        return IdePromptResolution::Selected(exact[0].clone());
    }
    if exact.len() > 1 {
        return IdePromptResolution::Ambiguous {
            prompt: format!(
                "Multiple editable controls matched '{hint}' in '{app_id}': {}",
                build_prompt_hint_summary(&exact)
            ),
            candidates: exact,
        };
    }

    let partial: Vec<EditableControlInfo> = valid
        .iter()
        .filter(|c| matches_label_hint(c, hint))
        .cloned()
        .collect();

    if partial.len() == 1 {
        IdePromptResolution::Selected(partial[0].clone())
    } else if partial.len() > 1 {
        IdePromptResolution::Ambiguous {
            prompt: format!(
                "Multiple editable controls matched '{hint}' in '{app_id}': {}",
                build_prompt_hint_summary(&partial)
            ),
            candidates: partial,
        }
    } else {
        let token_matches: Vec<EditableControlInfo> = valid
            .iter()
            .filter(|c| matches_hint_tokens(c, hint))
            .cloned()
            .collect();
        if token_matches.len() == 1 {
            IdePromptResolution::Selected(token_matches[0].clone())
        } else if token_matches.len() > 1 {
            IdePromptResolution::Ambiguous {
                prompt: format!(
                    "Multiple editable controls matched '{hint}' in '{app_id}': {}",
                    build_prompt_hint_summary(&token_matches)
                ),
                candidates: token_matches,
            }
        } else {
            IdePromptResolution::NotFound(format!(
                "no editable control matching '{hint}' found in '{app_id}' (available: {})",
                build_prompt_hint_summary(valid)
            ))
        }
    }
}

fn matches_label_hint(control: &EditableControlInfo, hint: &str) -> bool {
    let hint_lower = hint.trim().to_ascii_lowercase();
    if hint_lower.is_empty() {
        return false;
    }
    let name_lower = control.name.trim().to_ascii_lowercase();
    let id_lower = control.automation_id.trim().to_ascii_lowercase();
    let class_lower = control.class_name.trim().to_ascii_lowercase();
    (!name_lower.is_empty() && name_lower.contains(&hint_lower))
        || (!id_lower.is_empty() && id_lower.contains(&hint_lower))
        || (!class_lower.is_empty() && class_lower.contains(&hint_lower))
}

fn describe_candidate_label(control: &EditableControlInfo) -> String {
    let label = if !control.name.trim().is_empty() {
        control.name.trim().to_string()
    } else if !control.automation_id.trim().is_empty() {
        control.automation_id.trim().to_string()
    } else if !control.class_name.trim().is_empty() {
        control.class_name.trim().to_string()
    } else {
        "unnamed".to_string()
    };

    let ctype = control.control_type.trim();
    let base = if ctype.is_empty() {
        label
    } else {
        format!("{label} ({ctype})")
    };

    if control.has_keyboard_focus {
        format!("{base} [focused]")
    } else {
        base
    }
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn is_browser_process(name: &str) -> bool {
    matches!(
        name,
        "chrome.exe"
            | "chrome"
            | "msedge.exe"
            | "msedge"
            | "edge"
            | "firefox.exe"
            | "firefox"
            | "brave.exe"
            | "brave"
            | "opera.exe"
            | "opera"
            | "vivaldi.exe"
            | "vivaldi"
            | "arc.exe"
            | "arc"
            | "iexplore.exe"
            | "chromium.exe"
            | "chromium"
    )
}

fn is_browser_title(title_lower: &str) -> bool {
    matches!(
        title_lower,
        "google chrome" | "microsoft edge" | "mozilla firefox"
    ) || title_lower.ends_with("- google chrome")
        || title_lower.ends_with("- microsoft edge")
        || title_lower.ends_with("- mozilla firefox")
}

fn is_browser_app_id(norm: &str) -> bool {
    matches!(
        norm,
        "chrome"
            | "chrome.exe"
            | "google chrome"
            | "edge"
            | "msedge"
            | "msedge.exe"
            | "microsoft edge"
            | "firefox"
            | "firefox.exe"
            | "mozilla firefox"
            | "brave"
            | "brave.exe"
            | "browser"
    )
}

fn is_vscode_process(name: &str) -> bool {
    matches!(
        name,
        "code.exe" | "code" | "code - insiders.exe" | "vscodium.exe" | "vscodium"
    )
}

fn is_notepad_process(name: &str) -> bool {
    matches!(name, "notepad.exe" | "notepad")
}

fn is_generic_editor_process(name: &str) -> bool {
    matches!(
        name,
        "notepad++.exe"
            | "notepad++"
            | "sublime_text.exe"
            | "sublime_text"
            | "cursor.exe"
            | "cursor"
            | "windsurf.exe"
            | "windsurf"
            | "zed.exe"
            | "zed"
            | "wordpad.exe"
            | "wordpad"
    )
}

fn is_generic_editor_title(title_lower: &str) -> bool {
    title_lower.ends_with("- notepad++")
        || title_lower.ends_with("- sublime text")
        || title_lower.ends_with("- cursor")
        || title_lower.ends_with("- windsurf")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn make_window(process_name: &str, title: &str) -> WindowInfo {
        WindowInfo {
            hwnd: 101,
            pid: 4242,
            process_name: process_name.to_string(),
            exe_path: None,
            title: title.to_string(),
            class_name: "Chrome_WidgetWin_1".to_string(),
            is_visible: true,
            is_minimized: false,
            is_elevated: false,
        }
    }

    fn make_control(
        name: &str,
        automation_id: &str,
        control_type: &str,
        class_name: &str,
    ) -> EditableControlInfo {
        EditableControlInfo {
            name: name.to_string(),
            automation_id: automation_id.to_string(),
            control_type: control_type.to_string(),
            class_name: class_name.to_string(),
            is_enabled: true,
            is_offscreen: false,
            is_keyboard_focusable: true,
            has_keyboard_focus: false,
            is_read_only: false,
            is_password: false,
            supports_text_or_value: true,
            hwnd: 202,
            pid: 4242,
            runtime_id: vec![1, 2],
        }
    }

    #[test]
    fn classifies_ide_windows_and_app_ids_without_misclassifying_browsers() {
        assert_eq!(
            IdeTargetResolver::classify_window(&make_window(
                "Antigravity IDE.exe",
                "VCA - Antigravity"
            )),
            Some(IdeKind::Antigravity)
        );
        assert_eq!(
            IdeTargetResolver::classify_window(&make_window(
                "Code.exe",
                "ide.rs - VCA - Visual Studio Code"
            )),
            Some(IdeKind::VsCode)
        );
        assert_eq!(
            IdeTargetResolver::classify_window(&make_window("notepad.exe", "notes.txt - Notepad")),
            Some(IdeKind::Notepad)
        );
        assert_eq!(
            IdeTargetResolver::classify_window(&make_window(
                "notepad++.exe",
                "scratch.txt - Notepad++"
            )),
            Some(IdeKind::GenericEditor)
        );

        // Browser windows MUST return None even if the active tab title mentions an IDE!
        assert_eq!(
            IdeTargetResolver::classify_window(&make_window(
                "chrome.exe",
                "Antigravity IDE Docs - Google Chrome"
            )),
            None
        );
        assert_eq!(
            IdeTargetResolver::classify_window(&make_window(
                "msedge.exe",
                "Visual Studio Code Web - Microsoft Edge"
            )),
            None
        );
        assert_eq!(
            IdeTargetResolver::classify_window(&make_window(
                "firefox.exe",
                "Notepad Online - Mozilla Firefox"
            )),
            None
        );

        let mut exe_only_browser = make_window("", "Antigravity - Workspace");
        exe_only_browser.exe_path = Some(PathBuf::from(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        ));
        assert_eq!(IdeTargetResolver::classify_window(&exe_only_browser), None);

        assert_eq!(
            IdeTargetResolver::classify_app_id("antigravity"),
            Some(IdeKind::Antigravity)
        );
        assert_eq!(
            IdeTargetResolver::classify_app_id("Visual Studio Code"),
            Some(IdeKind::VsCode)
        );
        assert_eq!(
            IdeTargetResolver::classify_app_id("notepad"),
            Some(IdeKind::Notepad)
        );
        assert_eq!(
            IdeTargetResolver::classify_app_id("generic_editor"),
            Some(IdeKind::GenericEditor)
        );
        assert_eq!(IdeTargetResolver::classify_app_id("chrome"), None);
        assert_eq!(IdeTargetResolver::classify_app_id("msedge"), None);
        assert_eq!(IdeTargetResolver::classify_app_id("firefox"), None);
    }

    #[test]
    fn antigravity_prompt_vs_readonly_transcript_vs_search_and_multipane_ambiguity() {
        let prompt_box = make_control("Type a prompt", "agent-prompt-input", "Edit", "monaco");
        let mut readonly_transcript = make_control(
            "Chat Transcript",
            "chat-history-view",
            "Document",
            "webview",
        );
        readonly_transcript.is_read_only = true;

        let mut status_text = make_control("Ready", "status-bar", "Text", "statusbar");
        status_text.supports_text_or_value = false;

        let search_filter = make_control("Search files", "search-input", "Edit", "input");

        assert_eq!(
            IdeTargetResolver::classify_control_role(IdeKind::Antigravity, &prompt_box),
            IdePromptRole::ChatPromptInput
        );
        assert_eq!(
            IdeTargetResolver::classify_control_role(IdeKind::Antigravity, &readonly_transcript),
            IdePromptRole::Other
        );
        assert_eq!(
            IdeTargetResolver::classify_control_role(IdeKind::Antigravity, &search_filter),
            IdePromptRole::SearchInput
        );

        // Prompt box + read-only transcript + non-text status bar -> sole safe candidate selected.
        let res = IdeTargetResolver::resolve_prompt_control(
            IdeKind::Antigravity,
            &[
                readonly_transcript.clone(),
                status_text.clone(),
                prompt_box.clone(),
            ],
        );
        assert_eq!(res, IdePromptResolution::Selected(prompt_box.clone()));

        // Prompt box + enabled search filter with explicit ChatPromptInput intent -> selects prompt box.
        let res_intent = IdeTargetResolver::resolve_prompt_control_with_intent(
            IdeKind::Antigravity,
            &[search_filter.clone(), prompt_box.clone()],
            Some(IdePromptRole::ChatPromptInput),
            None,
        );
        assert_eq!(
            res_intent,
            IdePromptResolution::Selected(prompt_box.clone())
        );

        // Prompt box + search filter without intent or focus -> Ambiguous (never guesses first).
        let res_no_intent = IdeTargetResolver::resolve_prompt_control(
            IdeKind::Antigravity,
            &[search_filter.clone(), prompt_box.clone()],
        );
        match res_no_intent {
            IdePromptResolution::Ambiguous { prompt, candidates } => {
                assert!(prompt.contains("Multiple plausible editor inputs"));
                assert!(prompt.contains("Search files"));
                assert!(prompt.contains("Type a prompt"));
                assert_eq!(candidates.len(), 2);
            }
            other => panic!("expected Ambiguous, got {other:?}"),
        }

        // Two unfocused prompt boxes in multi-pane Antigravity -> Ambiguous even with ChatPromptInput intent.
        let second_prompt = make_control("Ask Agent", "secondary-chat-input", "Edit", "monaco");
        let res_multi_prompt = IdeTargetResolver::resolve_prompt_control_with_intent(
            IdeKind::Antigravity,
            &[prompt_box.clone(), second_prompt.clone()],
            Some(IdePromptRole::ChatPromptInput),
            None,
        );
        match res_multi_prompt {
            IdePromptResolution::Ambiguous { prompt, candidates } => {
                assert!(prompt.contains("Type a prompt"));
                assert!(prompt.contains("Ask Agent"));
                assert_eq!(candidates.len(), 2);
            }
            other => panic!("expected Ambiguous for multi-pane prompt boxes, got {other:?}"),
        }

        // Explicit label_hint disambiguates cleanly when unique.
        let res_hint = IdeTargetResolver::resolve_prompt_control_with_intent(
            IdeKind::Antigravity,
            &[prompt_box, second_prompt.clone()],
            Some(IdePromptRole::ChatPromptInput),
            Some("Ask Agent"),
        );
        assert_eq!(res_hint, IdePromptResolution::Selected(second_prompt));
    }

    #[test]
    fn vscode_chat_input_vs_editor_pane_focus_and_ambiguity() {
        let mut chat_input = make_control(
            "Chat Input",
            "workbench.panel.chat.input",
            "Edit",
            "monaco-editor",
        );
        let editor_pane =
            make_control("main.rs", "workbench.parts.editor", "Edit", "monaco-editor");

        assert_eq!(
            IdeTargetResolver::classify_control_role(IdeKind::VsCode, &chat_input),
            IdePromptRole::ChatPromptInput
        );
        assert_eq!(
            IdeTargetResolver::classify_control_role(IdeKind::VsCode, &editor_pane),
            IdePromptRole::CodeEditor
        );

        // Unfocused multi-pane without intent -> Ambiguous.
        let unfocused_res = IdeTargetResolver::resolve_prompt_control(
            IdeKind::VsCode,
            &[editor_pane.clone(), chat_input.clone()],
        );
        assert!(matches!(
            unfocused_res,
            IdePromptResolution::Ambiguous { .. }
        ));

        // Focused chat input disambiguates cleanly without guessing.
        chat_input.has_keyboard_focus = true;
        let focused_res = IdeTargetResolver::resolve_prompt_control(
            IdeKind::VsCode,
            &[editor_pane.clone(), chat_input.clone()],
        );
        assert_eq!(focused_res, IdePromptResolution::Selected(chat_input));

        // Explicit ChatPromptInput intent also selects sole chat input over unfocused editor pane.
        let mut unfocused_chat =
            make_control("Ask Copilot", "copilot-chat-input", "Edit", "monaco");
        unfocused_chat.has_keyboard_focus = false;
        let intent_res = IdeTargetResolver::resolve_prompt_control_with_intent(
            IdeKind::VsCode,
            &[editor_pane, unfocused_chat.clone()],
            Some(IdePromptRole::ChatPromptInput),
            None,
        );
        assert_eq!(intent_res, IdePromptResolution::Selected(unfocused_chat));
    }

    #[test]
    fn notepad_single_editable_document_selected_unambiguously() {
        let doc = make_control("Text Editor", "", "Document", "RichEditD2DPT");
        assert_eq!(
            IdeTargetResolver::classify_control_role(IdeKind::Notepad, &doc),
            IdePromptRole::PlainDocument
        );

        let res =
            IdeTargetResolver::resolve_prompt_control(IdeKind::Notepad, std::slice::from_ref(&doc));
        assert_eq!(res, IdePromptResolution::Selected(doc));
    }

    #[test]
    fn excludes_readonly_disabled_offscreen_and_password_panels_strictly() {
        let mut disabled = make_control("Chat Prompt", "prompt-1", "Edit", "Edit");
        disabled.is_enabled = false;

        let mut offscreen = make_control("Chat Prompt", "prompt-2", "Edit", "Edit");
        offscreen.is_offscreen = true;

        let mut readonly = make_control("Terminal Output", "term-out", "Document", "Edit");
        readonly.is_read_only = true;

        let mut password = make_control("API Token", "token-input", "Edit", "Edit");
        password.is_password = true;

        let mut non_text = make_control("Status", "status", "Pane", "Pane");
        non_text.supports_text_or_value = false;

        let all_unsafe = [disabled, offscreen, readonly, password, non_text];
        for ctrl in &all_unsafe {
            assert_eq!(
                IdeTargetResolver::classify_control_role(IdeKind::Antigravity, ctrl),
                IdePromptRole::Other
            );
        }

        let res = IdeTargetResolver::resolve_prompt_control(IdeKind::Antigravity, &all_unsafe);
        assert!(matches!(res, IdePromptResolution::NotFound(_)));
    }

    #[test]
    fn profile_and_hint_summary_helpers_work_cleanly() {
        let profile = IdeTargetProfile::for_kind(IdeKind::Antigravity);
        assert_eq!(profile.kind, IdeKind::Antigravity);
        assert_eq!(profile.selector.app_id, "antigravity");
        assert!(profile.selector.prefer_focused);
        assert!(!profile.selector.allow_password_fields);

        let mut a = make_control("Chat Input", "chat", "Edit", "Edit");
        a.has_keyboard_focus = true;
        let b = make_control("", "search-box", "Edit", "Edit");
        let summary = build_prompt_hint_summary(&[a, b]);
        assert_eq!(summary, "Chat Input (Edit) [focused], search-box (Edit)");
    }
}
