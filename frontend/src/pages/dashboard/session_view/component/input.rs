//! Sending user input to the agent through the outbox.

use super::*;

pub(super) fn optimistic_user_message(
    content: &str,
    created_at: &str,
    client_msg_id: Uuid,
) -> RenderedMessage {
    RenderedMessage::local(
        shared::LocalFrame::user(content),
        Some(PortalMeta {
            message_id: None,
            source_created_at: None,
            created_at: Some(created_at.to_string()),
            source: None,
            delivery: Some(DeliveryMeta {
                client_msg_id,
                stage: None,
                message: None,
                queued: false,
            }),
        }),
    )
}

impl SessionView {
    pub(super) fn notify_input_bar(&self, message: InputBarInbound) {
        if let Some(dispatcher) = &self.input_bar_dispatcher {
            dispatcher.emit(message);
        }
    }
    /// Translate a plain-text submission from `InputBar` into an outbox-tracked
    /// `AgentInput`. The bar has already trimmed and cleared its textarea.
    pub(super) fn send_text_input(
        &mut self,
        input: String,
        send_mode: SendMode,
        reasoning_effort: Option<ReasoningEffort>,
    ) {
        if input.is_empty() {
            return;
        }
        let send_mode = (send_mode != SendMode::Normal).then_some(send_mode);
        self.dispatch_agent_input(
            serde_json::Value::String(input),
            send_mode,
            reasoning_effort,
        );
    }

    /// Optimistically echo an `AgentInput`, record it in the outbox (assigning a
    /// fresh `client_msg_id`), and try to transmit. If the socket is down — or
    /// the send fails — the entry stays queued and is flushed on the next
    /// reconnect, so the input is never silently lost.
    pub(super) fn dispatch_agent_input(
        &mut self,
        content: serde_json::Value,
        send_mode: Option<SendMode>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Uuid {
        let client_msg_id = Uuid::new_v4();
        if let Some(text) = content.as_str() {
            let now_iso = js_sys::Date::new_0()
                .to_iso_string()
                .as_string()
                .unwrap_or_default();
            self.pending_sends
                .push(optimistic_user_message(text, &now_iso, client_msg_id));
        }
        let frame = ClientToServer::AgentInput {
            content,
            send_mode,
            reasoning_effort,
            client_msg_id: Some(client_msg_id),
        };
        for dropped in self.outbox.record(client_msg_id, frame.clone()) {
            // Evicted from a full outbox — surface as failed rather than leave
            // it displaying as forever-pending.
            update_pending_send_delivery(
                &mut self.pending_sends,
                dropped,
                shared::InputDeliveryStage::Failed,
                Some("send backlog full"),
                false,
            );
        }
        self.transmit_input(client_msg_id, frame);
        client_msg_id
    }

    /// Hand a recorded frame to the transport, marking it transmitted on
    /// success. A failure (no socket / closing channel) leaves it queued for
    /// the reconnect flush.
    pub(super) fn transmit_input(&mut self, client_msg_id: Uuid, frame: ClientToServer) {
        if let Some(sender) = self.ws_sender.clone() {
            if send_message(&sender, frame) {
                self.outbox.mark_transmitted(client_msg_id);
            }
        }
    }

    /// Resend every unresolved outbox frame on reconnect — including ones
    /// already handed to the old (now dead) transport, closing the
    /// in-flight-loss window. The backend dedupes by `client_msg_id` and
    /// re-acks anything it already handled (#1236), so this is at-least-once
    /// with idempotent delivery, never duplicate delivery.
    pub(super) fn flush_outbox(&mut self) {
        let Some(sender) = self.ws_sender.clone() else {
            return;
        };
        for (client_msg_id, frame) in self.outbox.unresolved() {
            if send_message(&sender, frame) {
                self.outbox.mark_transmitted(client_msg_id);
            }
        }
    }
}
