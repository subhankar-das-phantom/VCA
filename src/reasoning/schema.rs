use serde_json::{Value, json};

pub const ACTION_PROPOSAL_JSON_SCHEMA: &str = "{}";

pub fn action_proposal_schema_value() -> Value {
    json!({})
}
