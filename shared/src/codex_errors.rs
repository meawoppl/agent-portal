//! Error details retained when projecting Codex app-server frames into the
//! portal transcript. Old archives have only `message`; absent retry metadata
//! must retain their terminal-error behavior.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodexErrorDetails {
    pub message: Option<String>,
    #[serde(
        default,
        rename = "codexErrorInfo",
        alias = "codex_error_info",
        skip_serializing_if = "Option::is_none"
    )]
    // The wire value can be a unit error name or a tagged error with fields.
    // Keep structured and future errors intact when reserializing archives.
    pub codex_error_info: Option<Value>,
    #[serde(default, rename = "willRetry", alias = "will_retry")]
    pub will_retry: bool,
}

/// The normalized completion carries error metadata beyond exec ThreadEvent.
/// Preserve it here so replay and live follow agree with dashboard activity.
#[derive(serde::Deserialize)]
#[serde(tag = "type")]
pub enum CodexLifecycleFrame {
    #[serde(rename = "turn.started")]
    Started,
    #[serde(rename = "turn.completed")]
    Completed {
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        error: Option<CodexErrorDetails>,
    },
    #[serde(rename = "turn.failed")]
    Failed { error: Option<CodexErrorDetails> },
    #[serde(rename = "error")]
    Error {
        #[serde(flatten)]
        error: CodexErrorDetails,
    },
}

impl CodexLifecycleFrame {
    pub fn activity(&self) -> crate::api::SessionActivityState {
        use crate::api::SessionActivityState::{Busy, Idle};
        match self {
            Self::Started => Busy,
            Self::Completed { error, .. } | Self::Failed { error } => {
                error.as_ref().map_or(Idle, CodexErrorDetails::activity)
            }
            Self::Error { error } => error.activity(),
        }
    }
}

impl CodexErrorDetails {
    fn error_name(&self) -> Option<&str> {
        self.codex_error_info.as_ref()?.as_str()
    }

    /// A capacity refusal remains throttled even when the provider ends its
    /// turn. Callers must inspect the completion's error too, rather than
    /// letting the subsequent completion reset a throttled session to idle.
    pub fn activity(&self) -> crate::api::SessionActivityState {
        use crate::api::SessionActivityState::{Busy, Idle, Throttled};
        if matches!(
            self.error_name(),
            Some(
                "usageLimitExceeded"
                    | "rateLimitExceeded"
                    | "serverOverloaded"
                    | "policyCapacityUnavailable"
            )
        ) {
            Throttled
        } else if self.will_retry {
            Busy
        } else {
            Idle
        }
    }

    pub fn action_hint(&self) -> Option<&'static str> {
        match self.error_name()? {
            "modelNotFound" => Some("This model is unavailable for your account. Choose another model in the session settings."),
            "usageLimitExceeded" | "rateLimitExceeded" | "serverOverloaded" | "policyCapacityUnavailable" | "flexUnavailable" => Some("Try again later or choose another model in the session settings."),
            "contextWindowExceeded" => Some("Compact the conversation or fork into a new session."),
            "gatewaySpendLimitExceeded" => Some("Check the spend limit on your Codex gateway before retrying."),
            "sessionBudgetExceeded" => Some("Increase the session budget or start a new session."),
            "unauthorized" => Some("Sign in to Codex again, then retry."),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::SessionActivityState::{Busy, Idle, Throttled};

    #[test]
    fn archived_errors_and_future_codes_keep_terminal_fallback() {
        for wire in [
            r#"{"message":"legacy error"}"#,
            r#"{"message":"future error","codexErrorInfo":{"newCode":{}}}"#,
        ] {
            let error: CodexErrorDetails = serde_json::from_str(wire).unwrap();
            assert_eq!(error.activity(), Idle);
            assert!(!error.will_retry);
            let original: Value = serde_json::from_str(wire).unwrap();
            assert_eq!(
                serde_json::to_value(error).unwrap().get("codexErrorInfo"),
                original.get("codexErrorInfo")
            );
        }
    }

    #[test]
    fn inference_hook_denial_is_typed_and_terminal() {
        // A workspace hook denial must stop the turn, not enter capacity backoff.
        let error: CodexErrorDetails = serde_json::from_str(
            r#"{"message":"workspace hook denied inference","codexErrorInfo":"inferenceHookDenied"}"#,
        )
        .unwrap();
        assert_eq!(
            error.codex_error_info,
            Some(serde_json::json!("inferenceHookDenied"))
        );
        assert_eq!(error.activity(), Idle);
        assert!(!error.will_retry);
    }

    #[test]
    fn gateway_spend_limit_has_its_own_hint() {
        let error: CodexErrorDetails = serde_json::from_str(
            r#"{"message":"gateway budget exhausted","codexErrorInfo":"gatewaySpendLimitExceeded"}"#,
        )
        .unwrap();
        assert_eq!(
            error.codex_error_info,
            Some(serde_json::json!("gatewaySpendLimitExceeded"))
        );
        assert_eq!(error.activity(), Idle);
        assert_eq!(
            error.action_hint(),
            Some("Check the spend limit on your Codex gateway before retrying.")
        );
    }

    #[test]
    fn retry_and_capacity_have_distinct_activity() {
        let retry: CodexErrorDetails =
            serde_json::from_str(r#"{"message":"network retry","willRetry":true}"#).unwrap();
        assert_eq!(retry.activity(), Busy);
        for code in [
            "usageLimitExceeded",
            "rateLimitExceeded",
            "serverOverloaded",
            "policyCapacityUnavailable",
        ] {
            for will_retry in [false, true] {
                let wire = format!(
                    r#"{{"message":"capacity","codexErrorInfo":"{code}","willRetry":{will_retry}}}"#
                );
                let error: CodexErrorDetails = serde_json::from_str(&wire).unwrap();
                assert_eq!(error.activity(), Throttled);
                assert!(error.action_hint().is_some());
            }
        }
    }
}
