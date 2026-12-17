use serde_json::Value;

/// Maximum number of actions permitted in a single `ActionProposal`.
pub const MAX_PROPOSED_ACTIONS: usize = 8;

/// Strict JSON Schema sent to `llama-server` (`response_format` / `json_schema`)
/// so grammar-constrained decoding matches Rust's `#[serde(deny_unknown_fields)]`
/// and finite enum definitions 1:1.
pub const ACTION_PROPOSAL_JSON_SCHEMA: &str = r#"{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "title": "ActionProposal",
  "type": "object",
  "additionalProperties": false,
  "required": ["status"],
  "properties": {
    "status": {
      "type": "string",
      "enum": [
        "resolved",
        "needs_clarification",
        "unsupported",
        "invalid",
        "failed"
      ]
    },
    "actions": {
      "type": "array",
      "maxItems": 8,
      "items": {
        "type": "object",
        "additionalProperties": false,
        "required": ["kind", "arguments"],
        "properties": {
          "kind": {
            "type": "string",
            "enum": [
              "open_application",
              "close_application",
              "focus_application",
              "focus_control",
              "open_folder",
              "type_text",
              "search_web",
              "navigate_browser",
              "click_element",
              "press_key",
              "scroll",
              "wait_for_window",
              "wait_for_element",
              "select_option",
              "expand_collapse_control",
              "toggle_control",
              "browser_new_tab",
              "browser_switch_tab",
              "browser_close_tab",
              "browser_navigate_back",
              "browser_navigate_forward",
              "browser_reload",
              "browser_focus_element",
              "read_page",
              "read_active_window",
              "inspect_controls",
              "read_selected_text",
              "manage_window",
              "prepare_summary_in_app",
              "submit_prompt",
              "cancel_task",
              "continue_workflow",
              "enter_dictation",
              "exit_dictation"
            ]
          },
          "target": {
            "type": ["string", "null"]
          },
          "arguments": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
              "query": {
                "type": ["string", "null"]
              },
              "url": {
                "type": ["string", "null"]
              },
              "text": {
                "type": ["string", "null"]
              },
              "key": {
                "type": ["string", "null"]
              },
              "direction": {
                "type": ["string", "null"]
              },
              "amount": {
                "type": ["integer", "null"],
                "minimum": 1,
                "maximum": 20
              },
              "browser_id": {
                "type": ["string", "null"]
              },
              "expected_app_id": {
                "type": ["string", "null"]
              },
              "control": {
                "type": ["string", "null"]
              },
              "option": {
                "type": ["string", "null"]
              },
              "desired": {
                "type": ["string", "null"]
              },
              "timeout_ms": {
                "type": ["integer", "null"],
                "minimum": 100,
                "maximum": 15000
              },
              "max_chars": {
                "type": ["integer", "null"],
                "minimum": 1,
                "maximum": 16000
              },
              "reason": {
                "type": ["string", "null"]
              },
              "selector": {
                "type": ["string", "null"]
              },
              "target_app_id": {
                "type": ["string", "null"]
              },
              "layout": {
                "type": ["string", "null"]
              },
              "max_points": {
                "type": ["integer", "null"],
                "minimum": 1,
                "maximum": 8
              }
            }
          }
        }
      }
    },
    "clarification": {
      "type": ["string", "null"]
    }
  }
}"#;

/// Returns the parsed `serde_json::Value` representation of `ACTION_PROPOSAL_JSON_SCHEMA`.
pub fn action_proposal_schema_value() -> Value {
    serde_json::from_str(ACTION_PROPOSAL_JSON_SCHEMA)
        .expect("ACTION_PROPOSAL_JSON_SCHEMA must be valid JSON")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reasoning::action_proposal::{
        ActionProposal, ProposalStatus, ProposedAction, ProposedActionKind, ProposedArguments,
    };
    use std::collections::BTreeSet;

    fn assert_all_objects_deny_additional_properties(node: &Value, path: &str) {
        match node {
            Value::Object(map) => {
                let is_object_type = match map.get("type") {
                    Some(Value::String(t)) => t == "object",
                    Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some("object")),
                    _ => false,
                };
                if is_object_type {
                    assert_eq!(
                        map.get("additionalProperties"),
                        Some(&Value::Bool(false)),
                        "object schema at {path} must set additionalProperties: false"
                    );
                }
                for (k, v) in map {
                    assert_all_objects_deny_additional_properties(v, &format!("{path}.{k}"));
                }
            }
            Value::Array(items) => {
                for (idx, item) in items.iter().enumerate() {
                    assert_all_objects_deny_additional_properties(item, &format!("{path}[{idx}]"));
                }
            }
            _ => {}
        }
    }

    #[test]
    fn schema_is_valid_json_and_enforces_additional_properties_false_everywhere() {
        let schema = action_proposal_schema_value();
        let raw_parsed: Value =
            serde_json::from_str(ACTION_PROPOSAL_JSON_SCHEMA).expect("valid schema JSON");
        assert_eq!(schema, raw_parsed);
        assert_all_objects_deny_additional_properties(&schema, "$");
    }

    #[test]
    fn schema_status_enum_matches_proposal_status_1_to_1() {
        let schema = action_proposal_schema_value();
        let schema_statuses: BTreeSet<String> = schema["properties"]["status"]["enum"]
            .as_array()
            .expect("status enum array")
            .iter()
            .map(|v| v.as_str().expect("string enum").to_string())
            .collect();

        let rust_statuses: BTreeSet<String> = [
            ProposalStatus::Resolved,
            ProposalStatus::NeedsClarification,
            ProposalStatus::Unsupported,
            ProposalStatus::Invalid,
            ProposalStatus::Failed,
        ]
        .into_iter()
        .map(|s| {
            serde_json::to_value(s)
                .expect("serialize status")
                .as_str()
                .expect("string")
                .to_string()
        })
        .collect();

        assert_eq!(schema_statuses, rust_statuses);
        assert_eq!(schema_statuses.len(), 5);
    }

    #[test]
    fn schema_action_kinds_match_proposed_action_kind_1_to_1() {
        let schema = action_proposal_schema_value();
        let schema_kinds: BTreeSet<String> = schema["properties"]["actions"]["items"]["properties"]
            ["kind"]["enum"]
            .as_array()
            .expect("kind enum array")
            .iter()
            .map(|v| v.as_str().expect("string enum").to_string())
            .collect();

        let all_rust_kinds = [
            ProposedActionKind::OpenApplication,
            ProposedActionKind::CloseApplication,
            ProposedActionKind::FocusApplication,
            ProposedActionKind::FocusControl,
            ProposedActionKind::OpenFolder,
            ProposedActionKind::TypeText,
            ProposedActionKind::SearchWeb,
            ProposedActionKind::NavigateBrowser,
            ProposedActionKind::ClickElement,
            ProposedActionKind::PressKey,
            ProposedActionKind::Scroll,
            ProposedActionKind::WaitForWindow,
            ProposedActionKind::WaitForElement,
            ProposedActionKind::SelectOption,
            ProposedActionKind::ExpandCollapseControl,
            ProposedActionKind::ToggleControl,
            ProposedActionKind::BrowserNewTab,
            ProposedActionKind::BrowserSwitchTab,
            ProposedActionKind::BrowserCloseTab,
            ProposedActionKind::BrowserNavigateBack,
            ProposedActionKind::BrowserNavigateForward,
            ProposedActionKind::BrowserReload,
            ProposedActionKind::BrowserFocusElement,
            ProposedActionKind::ReadPage,
            ProposedActionKind::ReadActiveWindow,
            ProposedActionKind::InspectControls,
            ProposedActionKind::ReadSelectedText,
            ProposedActionKind::ManageWindow,
            ProposedActionKind::PrepareSummaryInApp,
            ProposedActionKind::SubmitPrompt,
            ProposedActionKind::CancelTask,
            ProposedActionKind::ContinueWorkflow,
            ProposedActionKind::EnterDictation,
            ProposedActionKind::ExitDictation,
        ];

        let rust_kinds: BTreeSet<String> = all_rust_kinds
            .into_iter()
            .map(|k| {
                serde_json::to_value(k)
                    .expect("serialize kind")
                    .as_str()
                    .expect("string")
                    .to_string()
            })
            .collect();

        assert_eq!(schema_kinds, rust_kinds);
        assert_eq!(schema_kinds.len(), 34);
    }

    #[test]
    fn schema_object_properties_match_rust_structs_1_to_1() {
        let schema = action_proposal_schema_value();

        // ActionProposal properties
        let sample_proposal = ActionProposal {
            status: ProposalStatus::Resolved,
            actions: vec![],
            clarification: None,
        };
        let proposal_keys: BTreeSet<String> = serde_json::to_value(sample_proposal)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let schema_proposal_keys: BTreeSet<String> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(schema_proposal_keys, proposal_keys);

        // ProposedAction properties
        let sample_action = ProposedAction {
            kind: ProposedActionKind::ExitDictation,
            target: None,
            arguments: ProposedArguments::default(),
        };
        let action_props = &schema["properties"]["actions"]["items"]["properties"];
        let action_keys: BTreeSet<String> = serde_json::to_value(sample_action)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let schema_action_keys: BTreeSet<String> =
            action_props.as_object().unwrap().keys().cloned().collect();
        assert_eq!(schema_action_keys, action_keys);

        // ProposedArguments properties
        let args_keys: BTreeSet<String> = serde_json::to_value(ProposedArguments::default())
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let schema_args_keys: BTreeSet<String> = action_props["arguments"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(schema_args_keys, args_keys);
        assert_eq!(schema_args_keys.len(), 18);
    }
}
