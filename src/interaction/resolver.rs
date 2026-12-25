use crate::interaction::contracts::{
    InteractionError, InteractionOperation, InteractionPattern, TargetDescriptor, TargetHint,
    TargetKind, TargetResolution,
};

/// Shared deterministic target resolver implementing strict role, pattern, liveness,
/// hint matching, and ambiguity detection (never guessing the first match).
pub struct TargetResolver;

impl TargetResolver {
    /// Resolves candidate targets deterministically against `hint` and `op`.
    /// Steps:
    /// 1-2. Caller scopes candidates to expected app & window/tab.
    /// 3-4. Filter by visibility, enabled state, non-password policy, role & operation pattern.
    /// 5. Match hint query / ordinal index cleanly.
    /// 6-9. Detect ambiguity (`>= 2` matches -> `Ambiguous`) or return unique `Selected` / `NotFound`.
    pub fn resolve(
        candidates: &[TargetDescriptor],
        hint: &TargetHint,
        op: &InteractionOperation,
    ) -> TargetResolution {
        let allow_pwd = match op {
            InteractionOperation::TypeText {
                allow_password_fields,
                ..
            }
            | InteractionOperation::SetValue {
                allow_password_fields,
                ..
            } => *allow_password_fields || hint.allow_password_fields,
            _ => hint.allow_password_fields,
        };

        let mut compatible: Vec<TargetDescriptor> = candidates
            .iter()
            .filter(|c| is_eligible_for_op(c, op, allow_pwd))
            .cloned()
            .collect();

        if compatible.is_empty() {
            return TargetResolution::NotFound {
                reason: format!(
                    "no visible, enabled control supporting '{}' was found",
                    op.short_name()
                ),
            };
        }

        if !hint.preferred_kinds.is_empty() {
            let role_filtered: Vec<TargetDescriptor> = compatible
                .iter()
                .filter(|c| hint.preferred_kinds.contains(&c.kind))
                .cloned()
                .collect();
            if !role_filtered.is_empty() {
                compatible = role_filtered;
            }
        }

        if let Some(ordinal_1based) = hint.result_index {
            let mut links_or_items: Vec<TargetDescriptor> = compatible
                .iter()
                .filter(|c| c.kind == TargetKind::Link)
                .cloned()
                .collect();
            if links_or_items.is_empty() {
                links_or_items = compatible
                    .iter()
                    .filter(|c| matches!(c.kind, TargetKind::ListItem | TargetKind::Button))
                    .cloned()
                    .collect();
            }
            if ordinal_1based == 0 || ordinal_1based > links_or_items.len() {
                return TargetResolution::NotFound {
                    reason: format!(
                        "ordinal result index {} is out of bounds ({} candidates)",
                        ordinal_1based,
                        links_or_items.len()
                    ),
                };
            }
            return TargetResolution::Selected(links_or_items[ordinal_1based - 1].clone());
        }

        let query = hint.query.trim();
        if query.is_empty() {
            // Focus/Type without an explicit label can disambiguate only if unique or uniquely focused.
            if compatible.len() == 1 {
                return TargetResolution::Selected(compatible.into_iter().next().unwrap());
            }
            if matches!(
                op,
                InteractionOperation::TypeText { .. } | InteractionOperation::Focus
            ) {
                let focused: Vec<TargetDescriptor> = compatible
                    .iter()
                    .filter(|c| c.has_keyboard_focus)
                    .cloned()
                    .collect();
                if focused.len() == 1 {
                    return TargetResolution::Selected(focused.into_iter().next().unwrap());
                }
            }
            return TargetResolution::Ambiguous {
                prompt: format!(
                    "multiple plausible controls match '{}': {}; please name which control you mean.",
                    op.short_name(),
                    summarize_candidates(&compatible)
                ),
                candidates: compatible,
            };
        }

        let clean_q = strip_kind_suffix_words(query);
        let query_norm = query.to_ascii_lowercase();

        // Exact accessible name or automation_id match first (only if unique or narrower than partial matches).
        let exact_matches: Vec<TargetDescriptor> = compatible
            .iter()
            .filter(|c| {
                let name_l = c.name.trim().to_ascii_lowercase();
                let aid_l = c.automation_id.trim().to_ascii_lowercase();
                (!name_l.is_empty()
                    && (name_l == query_norm || (!clean_q.is_empty() && name_l == clean_q)))
                    || (!aid_l.is_empty()
                        && (aid_l == query_norm || (!clean_q.is_empty() && aid_l == clean_q)))
            })
            .cloned()
            .collect();

        if exact_matches.len() == 1 {
            return TargetResolution::Selected(exact_matches.into_iter().next().unwrap());
        }
        if exact_matches.len() > 1 {
            return TargetResolution::Ambiguous {
                prompt: format!(
                    "multiple plausible controls match '{query}': {}; please clarify which one.",
                    summarize_candidates(&exact_matches)
                ),
                candidates: exact_matches,
            };
        }

        // Token-based fuzzy/natural-language match across name, automation_id, role, and dialog title.
        let token_matches: Vec<TargetDescriptor> = compatible
            .iter()
            .filter(|c| {
                matches_descriptor_tokens(c, query)
                    || (!clean_q.is_empty() && matches_descriptor_tokens(c, &clean_q))
            })
            .cloned()
            .collect();

        match token_matches.len() {
            0 => TargetResolution::NotFound {
                reason: format!(
                    "no control matching '{query}' (available: {})",
                    summarize_candidates(&compatible)
                ),
            },
            1 => TargetResolution::Selected(token_matches.into_iter().next().unwrap()),
            _ => TargetResolution::Ambiguous {
                prompt: format!(
                    "multiple plausible controls match '{query}': {}; please specify which one.",
                    summarize_candidates(&token_matches)
                ),
                candidates: token_matches,
            },
        }
    }

    /// Converts a `TargetResolution` directly into an actionable `Result<TargetDescriptor, InteractionError>`.
    pub fn into_result(
        resolution: TargetResolution,
        query: &str,
    ) -> Result<TargetDescriptor, InteractionError> {
        match resolution {
            TargetResolution::Selected(target) => Ok(target),
            TargetResolution::Ambiguous { prompt, .. } => Err(InteractionError::AmbiguousTarget {
                query: query.to_string(),
                detail: prompt,
            }),
            TargetResolution::NotFound { reason } => Err(InteractionError::NotFound(reason)),
        }
    }
}

fn is_eligible_for_op(
    candidate: &TargetDescriptor,
    op: &InteractionOperation,
    allow_pwd: bool,
) -> bool {
    if !candidate.is_enabled || !candidate.is_visible {
        return false;
    }
    if candidate.is_password && !allow_pwd {
        return false;
    }
    if op.requires_editable_target() && (candidate.is_read_only || !candidate.is_editable) {
        return false;
    }
    candidate.supports_operation(op)
}

pub(crate) fn matches_descriptor_tokens(desc: &TargetDescriptor, hint: &str) -> bool {
    let hint_norm = hint.trim().to_ascii_lowercase();
    if hint_norm.is_empty() {
        return false;
    }
    let mut hay = String::with_capacity(128);
    hay.push_str(&desc.name.to_ascii_lowercase());
    hay.push(' ');
    hay.push_str(&desc.automation_id.to_ascii_lowercase());
    hay.push(' ');
    hay.push_str(&desc.control_type_label.to_ascii_lowercase());
    hay.push(' ');
    hay.push_str(kind_keyword(desc.kind));
    if desc
        .supported_patterns
        .contains(&InteractionPattern::Toggle)
    {
        hay.push_str(" checkbox toggle");
    }
    if desc
        .supported_patterns
        .contains(&InteractionPattern::ExpandCollapse)
    {
        hay.push_str(" dropdown combobox expand collapse");
    }
    if desc.supported_patterns.contains(&InteractionPattern::Value) {
        hay.push_str(" edit input field box bar");
    }
    hint_norm.split_whitespace().all(|tok| hay.contains(tok))
}

fn kind_keyword(kind: TargetKind) -> &'static str {
    match kind {
        TargetKind::Button => "button",
        TargetKind::Edit => "edit input field box bar",
        TargetKind::Checkbox => "checkbox check",
        TargetKind::RadioButton => "radio option",
        TargetKind::ComboBox => "combobox combo dropdown select",
        TargetKind::ListItem => "list item option",
        TargetKind::MenuItem => "menu item",
        TargetKind::Link => "link result",
        TargetKind::Tab => "tab",
        TargetKind::Group => "group panel",
        TargetKind::ScrollContainer => "scroll container pane",
        TargetKind::Dialog => "dialog popup",
        TargetKind::Other => "control",
    }
}

pub(crate) fn strip_kind_suffix_words(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    let stripped = lower
        .strip_prefix("the ")
        .or_else(|| lower.strip_prefix("a "))
        .or_else(|| lower.strip_prefix("an "))
        .unwrap_or(&lower)
        .trim();
    for suffix in [
        " button",
        " checkbox",
        " check box",
        " radio button",
        " combo box",
        " combobox",
        " dropdown",
        " option",
        " menu item",
        " tab",
        " link",
        " bar",
        " box",
        " field",
        " input",
    ] {
        if let Some(head) = stripped.strip_suffix(suffix)
            && !head.trim().is_empty()
        {
            return head.trim().to_string();
        }
    }
    stripped.to_string()
}

pub fn summarize_candidates(candidates: &[TargetDescriptor]) -> String {
    candidates
        .iter()
        .take(5)
        .map(|c| {
            let prefix = if c.is_dialog_child { "dialog " } else { "" };
            format!("{prefix}{} '{}'", c.control_type_label, c.redacted_label())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction::contracts::{BackendKind, TargetIdentity, ToggleDesiredState};

    fn make_button(name: &str, enabled: bool, visible: bool) -> TargetDescriptor {
        TargetDescriptor {
            identity: TargetIdentity {
                backend: Some(BackendKind::NativeUia),
                app_id: "notepad".to_string(),
                window_hwnd: Some(100),
                process_id: Some(200),
                runtime_id: vec![42, name.len() as i32],
                ..TargetIdentity::default()
            },
            kind: TargetKind::Button,
            name: name.to_string(),
            automation_id: String::new(),
            control_type_label: "Button".to_string(),
            is_enabled: enabled,
            is_visible: visible,
            is_editable: false,
            is_read_only: false,
            is_password: false,
            has_keyboard_focus: false,
            is_dialog_child: true,
            dialog_title: Some("Notepad".to_string()),
            window_title: "Untitled - Notepad".to_string(),
            supported_patterns: vec![
                InteractionPattern::Invoke,
                InteractionPattern::KeyboardFocus,
            ],
            selection_state: None,
            toggle_state: None,
            expand_state: None,
            bounding_rect: None,
        }
    }

    #[test]
    fn notepad_dialog_save_dont_save_cancel_resolve_unambiguously() {
        let candidates = vec![
            make_button("Save", true, true),
            make_button("Don't Save", true, true),
            make_button("Cancel", true, true),
        ];

        let save = TargetResolver::resolve(
            &candidates,
            &TargetHint::for_query("Save button"),
            &InteractionOperation::Click,
        );
        assert!(matches!(save, TargetResolution::Selected(ref t) if t.name == "Save"));

        let dont_save = TargetResolver::resolve(
            &candidates,
            &TargetHint::for_query("Don't Save"),
            &InteractionOperation::Click,
        );
        assert!(matches!(dont_save, TargetResolution::Selected(ref t) if t.name == "Don't Save"));

        let cancel = TargetResolver::resolve(
            &candidates,
            &TargetHint::for_query("Cancel"),
            &InteractionOperation::Click,
        );
        assert!(matches!(cancel, TargetResolution::Selected(ref t) if t.name == "Cancel"));
    }

    #[test]
    fn duplicate_buttons_trigger_ambiguity_instead_of_guessing_first() {
        let mut b1 = make_button("Save", true, true);
        b1.identity.runtime_id = vec![1, 1];
        let mut b2 = make_button("Save", true, true);
        b2.identity.runtime_id = vec![1, 2];
        b2.is_dialog_child = false;

        let res = TargetResolver::resolve(
            &[b1, b2],
            &TargetHint::for_query("Save"),
            &InteractionOperation::Click,
        );
        assert!(matches!(res, TargetResolution::Ambiguous { .. }));
    }

    #[test]
    fn disabled_hidden_and_unsupported_controls_are_strictly_filtered() {
        let mut no_toggle = make_button("Accept", true, true);
        no_toggle.supported_patterns = vec![InteractionPattern::Invoke];
        let disabled_btn = make_button("Save", false, true);
        let hidden_btn = make_button("Submit", true, false);

        assert!(matches!(
            TargetResolver::resolve(
                &[disabled_btn, hidden_btn],
                &TargetHint::for_query("Save"),
                &InteractionOperation::Click,
            ),
            TargetResolution::NotFound { .. }
        ));
        assert!(matches!(
            TargetResolver::resolve(
                &[no_toggle],
                &TargetHint::for_query("Accept"),
                &InteractionOperation::Toggle {
                    desired: ToggleDesiredState::Check,
                },
            ),
            TargetResolution::NotFound { .. }
        ));
    }
}
