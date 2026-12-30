//! Optimistic-send reconciliation.

use super::activity::{extract_user_text, ActivityTag};
use crate::components::renderers::message::types::ClaudeMessage;
use crate::components::renderers::message::RenderedMessage;

/// Drain pending optimistic-send entries when the server confirms our input.
///
/// - [`ActivityTag::User`] echo: match by content (via [`extract_user_text`])
///   so a lost message doesn't consume an unrelated pending entry — only the
///   first matching pending entry is removed.
/// - [`ActivityTag::Assistant`] / [`ActivityTag::Result`]: agent is responding;
///   slash commands like `/cost`, `/status`, `/clear` don't produce a user
///   echo, so the assistant/result response is treated as the signal that
///   the input was received and clears *all* pending entries.
/// - Any other tag: no-op.
pub(crate) fn reconcile_pending_sends(
    pending_sends: &mut Vec<RenderedMessage>,
    tag: ActivityTag,
    output: &str,
) {
    use crate::components::renderers::codex::CodexEvent;

    if pending_sends.is_empty() {
        return;
    }
    match tag {
        ActivityTag::User => {
            let echo_text = ClaudeMessage::parse(output)
                .ok()
                .as_ref()
                .and_then(extract_user_text);
            if let Some(ref echo) = echo_text {
                if let Some(pos) = pending_sends.iter().position(|pending| {
                    if pending_has_client_msg_id(pending) {
                        return false;
                    }
                    ClaudeMessage::parse(pending.content())
                        .ok()
                        .as_ref()
                        .and_then(extract_user_text)
                        .as_ref()
                        == Some(echo)
                }) {
                    pending_sends.remove(pos);
                }
            }
        }
        ActivityTag::Assistant | ActivityTag::Result => {
            pending_sends.retain(pending_has_client_msg_id);
        }
        ActivityTag::Error
            if matches!(
                crate::claude_adapter::parse_output(output),
                Ok(crate::claude_adapter::ClaudeOutput::Result(_))
            ) || matches!(
                serde_json::from_str::<CodexEvent>(output),
                Ok(CodexEvent::TurnCompleted { .. } | CodexEvent::TurnFailed { .. })
            ) =>
        {
            // A failed result still proves the turn reached the agent. Keep
            // correlated rows receipt-driven, just as successful results do.
            pending_sends.retain(pending_has_client_msg_id);
        }
        _ => {}
    }
}

pub(crate) fn update_pending_send_delivery(
    pending_sends: &mut Vec<RenderedMessage>,
    client_msg_id: uuid::Uuid,
    stage: shared::InputDeliveryStage,
    message: Option<&str>,
    queued: bool,
) -> bool {
    // A row that already completed (removed) or failed has nothing to update.
    let Some(pos) = pending_sends
        .iter()
        .position(|pending| pending_client_msg_id(pending) == Some(client_msg_id))
    else {
        return false;
    };

    if stage == shared::InputDeliveryStage::AgentAccepted {
        pending_sends.remove(pos);
        return true;
    }

    let Some(meta) = pending_sends[pos].meta.as_mut() else {
        return false;
    };
    let Some(delivery) = meta.delivery.as_mut() else {
        return false;
    };
    // A late `ServerReceived` (the queued notice can race a reconnect's
    // acks) must not pull a row back from a later stage.
    let server_received = stage == shared::InputDeliveryStage::ServerReceived;
    if server_received && delivery.stage.is_some_and(|current| current != stage) {
        return false;
    }

    delivery.stage = Some(stage);
    delivery.message = message.map(ToOwned::to_owned);
    delivery.queued = queued && server_received;
    true
}

fn pending_has_client_msg_id(pending: &RenderedMessage) -> bool {
    pending_client_msg_id(pending).is_some()
}

fn pending_client_msg_id(pending: &RenderedMessage) -> Option<uuid::Uuid> {
    pending.delivery().map(|delivery| delivery.client_msg_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(content: &str) -> RenderedMessage {
        RenderedMessage::new(format!(r#"{{"type":"user","content":"{content}"}}"#), None)
    }

    fn tracked_pending(content: &str, id: uuid::Uuid) -> RenderedMessage {
        RenderedMessage::new(
            format!(r#"{{"type":"user","content":"{content}"}}"#),
            Some(shared::PortalMeta {
                message_id: None,
                source_created_at: None,
                created_at: None,
                source: None,
                delivery: Some(shared::DeliveryMeta {
                    client_msg_id: id,
                    stage: None,
                    message: None,
                    queued: false,
                }),
            }),
        )
    }
    // --- reconcile_pending_sends ---

    #[test]
    fn reconcile_pending_sends_noop_when_empty() {
        let mut pending: Vec<RenderedMessage> = vec![];
        reconcile_pending_sends(
            &mut pending,
            ActivityTag::User,
            r#"{"type":"user","content":"x"}"#,
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn reconcile_pending_sends_user_echo_removes_first_matching_entry() {
        let mut pending = vec![pending("hello"), pending("world")];
        reconcile_pending_sends(
            &mut pending,
            ActivityTag::User,
            r#"{"type":"user","content":"hello"}"#,
        );
        assert_eq!(pending.len(), 1);
        assert!(pending[0].content().contains("world"));
    }

    #[test]
    fn reconcile_pending_sends_user_echo_no_match_keeps_pending() {
        // A user echo for a message we didn't optimistically send must NOT
        // consume an unrelated pending entry — otherwise a multi-tab scenario
        // would drop legitimate pending sends.
        let mut pending = vec![pending("hello")];
        reconcile_pending_sends(
            &mut pending,
            ActivityTag::User,
            r#"{"type":"user","content":"unrelated"}"#,
        );
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn reconcile_pending_sends_assistant_clears_all() {
        // Slash commands (/cost, /clear, /status) don't echo as "user",
        // so the assistant response is the only signal we get for
        // pre-InputProgress pending rows. Id-tracked rows wait for
        // InputProgress::AgentAccepted.
        let mut pending = vec![pending("a"), pending("b")];
        reconcile_pending_sends(
            &mut pending,
            ActivityTag::Assistant,
            r#"{"type":"assistant","message":{"content":[]}}"#,
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn reconcile_pending_sends_preserves_id_tracked_rows() {
        let id = uuid::Uuid::new_v4();
        let mut pending = vec![tracked_pending("hello", id), pending("legacy")];

        reconcile_pending_sends(
            &mut pending,
            ActivityTag::User,
            r#"{"type":"user","content":"hello"}"#,
        );
        assert_eq!(pending.len(), 2, "user echo must not clear id-tracked row");

        reconcile_pending_sends(
            &mut pending,
            ActivityTag::Assistant,
            r#"{"type":"assistant","message":{"content":[]}}"#,
        );
        assert_eq!(pending.len(), 1, "assistant clears only legacy rows");
        assert_eq!(pending[0].delivery().map(|d| d.client_msg_id), Some(id));
    }

    #[test]
    fn update_pending_send_delivery_updates_stage() {
        let id = uuid::Uuid::new_v4();
        let mut pending = vec![tracked_pending("hello", id)];

        assert!(update_pending_send_delivery(
            &mut pending,
            id,
            shared::InputDeliveryStage::ServerReceived,
            None,
            false,
        ));
        let delivery = pending[0].delivery().expect("delivery");
        assert_eq!(
            delivery.stage,
            Some(shared::InputDeliveryStage::ServerReceived)
        );
        assert!(delivery.pending());
    }

    #[test]
    fn update_pending_send_delivery_failed_marks_not_pending() {
        let id = uuid::Uuid::new_v4();
        let mut pending = vec![tracked_pending("hello", id)];

        assert!(update_pending_send_delivery(
            &mut pending,
            id,
            shared::InputDeliveryStage::Failed,
            Some("permission denied"),
            false,
        ));
        let delivery = pending[0].delivery().expect("delivery");
        assert_eq!(delivery.stage, Some(shared::InputDeliveryStage::Failed));
        assert_eq!(delivery.message.as_deref(), Some("permission denied"));
        assert!(!delivery.pending());
    }

    #[test]
    fn queued_notice_shows_never_regresses_and_clears_on_later_stages() {
        use shared::InputDeliveryStage::{AgentAccepted, ProxyReceived, ServerReceived};
        let id = uuid::Uuid::new_v4();
        let mut pending = vec![tracked_pending("hello", id)];
        assert!(update_pending_send_delivery(
            &mut pending,
            id,
            ServerReceived,
            None,
            false
        ));
        assert!(update_pending_send_delivery(
            &mut pending,
            id,
            ServerReceived,
            None,
            true
        ));
        assert!(pending[0].delivery().expect("delivery").queued);

        // The agent reconnects: a later stage clears queued, and a late
        // queued notice can't pull the row back.
        assert!(update_pending_send_delivery(
            &mut pending,
            id,
            ProxyReceived,
            None,
            false
        ));
        assert!(!update_pending_send_delivery(
            &mut pending,
            id,
            ServerReceived,
            None,
            true
        ));
        let delivery = pending[0].delivery().expect("delivery");
        assert_eq!(delivery.stage, Some(ProxyReceived));
        assert!(!delivery.queued);

        // Once accepted the row is gone; a late notice finds nothing.
        assert!(update_pending_send_delivery(
            &mut pending,
            id,
            AgentAccepted,
            None,
            false
        ));
        assert!(!update_pending_send_delivery(
            &mut pending,
            id,
            ServerReceived,
            None,
            true
        ));
        assert!(pending.is_empty());
    }

    #[test]
    fn update_pending_send_delivery_agent_accepted_removes_row() {
        let id = uuid::Uuid::new_v4();
        let mut pending = vec![tracked_pending("hello", id)];

        assert!(update_pending_send_delivery(
            &mut pending,
            id,
            shared::InputDeliveryStage::AgentAccepted,
            None,
            false,
        ));
        assert!(pending.is_empty());
    }

    #[test]
    fn reconcile_pending_sends_result_clears_all() {
        let mut pending = vec![pending("a")];
        reconcile_pending_sends(
            &mut pending,
            ActivityTag::Result,
            r#"{"type":"result","total_cost_usd":0.0}"#,
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn reconcile_pending_sends_ignores_other_tags() {
        let mut pending = vec![pending("a")];
        reconcile_pending_sends(&mut pending, ActivityTag::System, r#"{"type":"system"}"#);
        assert_eq!(pending.len(), 1);
    }
}
