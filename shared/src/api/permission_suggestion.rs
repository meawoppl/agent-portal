//! Portal-owned Claude permission suggestion.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One entry of a Claude `can_use_tool` request's `permission_suggestions`.
///
/// Claude's suggestions are the same `PermissionUpdate` objects it accepts
/// back as `updatedPermissions` when the user picks "always allow", e.g.
/// `{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"npm test"}],
/// "behavior":"allow","destination":"localSettings"}` or
/// `{"type":"addDirectories","directories":["/tmp"],"destination":"session"}`.
///
/// The Portal only stores, shows and returns them, so it keeps the exact
/// object Claude sent: every key, rule shape and update type survives the
/// proxy, the `pending_permission_requests` row and the browser round trip,
/// whichever SDK version each side was built with.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PermissionSuggestion(pub Map<String, Value>);

impl PermissionSuggestion {
    /// The update type (`addRules`, `setMode`, `addDirectories`, …).
    pub fn kind(&self) -> Option<&str> {
        self.0.get("type").and_then(Value::as_str)
    }

    /// Suggestions from a raw Claude `control_request` frame
    /// (`request.permission_suggestions`). Entries that aren't JSON objects
    /// are skipped.
    pub fn from_claude_control_request(frame: &Value) -> Vec<Self> {
        frame
            .pointer("/request/permission_suggestions")
            .and_then(Value::as_array)
            .map(|suggestions| {
                suggestions
                    .iter()
                    .filter_map(|suggestion| suggestion.as_object().cloned().map(Self))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl From<PermissionSuggestion> for Value {
    fn from(suggestion: PermissionSuggestion) -> Self {
        Value::Object(suggestion.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Shapes the claude-codes struct lost (an `addDirectories` update's
    /// `directories`, a whole-tool rule without `ruleContent`, unknown keys)
    /// survive decode and re-encode unchanged.
    #[test]
    fn suggestions_round_trip_losslessly() {
        let frame = json!({
            "type": "control_request",
            "request_id": "r1",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "Bash",
                "input": {"command": "npm test"},
                "permission_suggestions": [
                    {"type": "addRules", "rules": [{"toolName": "Bash"}],
                     "behavior": "allow", "destination": "localSettings"},
                    {"type": "addDirectories", "directories": ["/tmp"],
                     "destination": "session"},
                    {"type": "someFutureUpdate", "destination": "cliArg", "extra": 1},
                    "not-an-object"
                ]
            }
        });
        let suggestions = PermissionSuggestion::from_claude_control_request(&frame);
        assert_eq!(suggestions.len(), 3);
        assert_eq!(suggestions[1].kind(), Some("addDirectories"));

        let encoded = serde_json::to_value(&suggestions).unwrap();
        let expected = &frame["request"]["permission_suggestions"];
        assert_eq!(
            encoded.as_array().unwrap()[..],
            expected.as_array().unwrap()[..3]
        );

        let decoded: Vec<PermissionSuggestion> = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, suggestions);
    }

    /// Rows persisted by the claude-codes-typed version decode unchanged.
    #[test]
    fn sdk_serialized_suggestion_decodes() {
        let sdk: claude_codes::io::PermissionSuggestion = serde_json::from_value(json!({
            "type": "setMode", "mode": "acceptEdits", "destination": "session"
        }))
        .unwrap();
        let stored = serde_json::to_value(&sdk).unwrap();
        let portal: PermissionSuggestion = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(Value::from(portal), stored);
    }

    /// No suggestions, or a frame without the field, is an empty list.
    #[test]
    fn missing_suggestions_are_empty() {
        assert!(
            PermissionSuggestion::from_claude_control_request(&json!({"request": {}})).is_empty()
        );
    }
}
