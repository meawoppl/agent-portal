//! Live (streaming) Muse and Claude turns.

use std::rc::Rc;

/// Transient Muse records for the currently-running turn. Durable journal
/// records remain the source of truth; this buffer is only replayed over the
/// matching durable tree so status and streamed answer text update in place.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct MuseLiveTurn {
    pub(crate) causation_id: Option<String>,
    /// Shared with the live group's `MessageGroupRenderer` props, so a render
    /// that didn't add a delta passes and compares it by pointer. Writes go
    /// through `Rc::make_mut`, which copies only while a render holds it.
    pub(crate) events: Rc<Vec<serde_json::Value>>,
}

impl MuseLiveTurn {
    const MAX_EVENTS: usize = 256;

    pub(crate) fn push(&mut self, event: serde_json::Value) {
        let causation_id = event
            .get("causation_id")
            .and_then(|value| value.as_str())
            .map(str::to_string);
        if causation_id.is_some() && causation_id != self.causation_id {
            self.events = Rc::default();
            self.causation_id = causation_id;
        }
        let events = Rc::make_mut(&mut self.events);

        let payload_type = event.get("payload_type").and_then(|value| value.as_str());
        // Status is replacement state, not history. Keeping only the newest
        // line per task avoids a heartbeat-heavy turn growing without bound.
        if payload_type == Some("task.lifecycle.status") {
            let task_id = muse_task_id(&event);
            if let Some(existing) = events.iter_mut().rev().find(|candidate| {
                candidate
                    .get("payload_type")
                    .and_then(|value| value.as_str())
                    == Some("task.lifecycle.status")
                    && muse_task_id(candidate) == task_id
            }) {
                *existing = event;
                return;
            }
        }

        // Output deltas are one logical assistant response. Coalesce adjacent
        // chunks so rendering cost follows turns, not token count.
        if payload_type == Some("run.output.delta") {
            if let (Some(chunk), Some(previous)) = (
                event
                    .get("payload")
                    .and_then(|payload| payload.get("text"))
                    .and_then(|value| value.as_str()),
                events.last_mut(),
            ) {
                if previous
                    .get("payload_type")
                    .and_then(|value| value.as_str())
                    == Some("run.output.delta")
                {
                    if let Some(text) = previous
                        .get_mut("payload")
                        .and_then(|payload| payload.get_mut("text"))
                        .and_then(|value| value.as_str())
                    {
                        let mut joined = text.to_string();
                        joined.push_str(chunk);
                        previous["payload"]["text"] = serde_json::Value::String(joined);
                        return;
                    }
                }
            }
        }

        events.push(event);
        if events.len() > Self::MAX_EVENTS {
            events.remove(0);
        }
    }

    /// Apply a run's checked reply snapshot. It replaces that run's live
    /// answer text rather than appending, so a withheld snapshot never
    /// leaves fragments behind.
    pub(crate) fn set_reply(&mut self, preview: shared::live_preview::LivePreview) {
        let shared::live_preview::LivePreview { key, text } = preview;
        if self.causation_id.as_deref() != Some(key.turn.as_str()) {
            self.events = Rc::default();
            self.causation_id = Some(key.turn.clone());
        }
        let events = Rc::make_mut(&mut self.events);
        let run = |event: &serde_json::Value| {
            event["payload_type"] == "run.output.delta"
                && event["payload"]["run_stream"]["id"].as_str() == Some(key.item.as_str())
        };
        match events.iter_mut().find(|event| run(event)) {
            Some(event) => event["payload"]["text"] = serde_json::Value::String(text),
            None => {
                #[derive(serde::Serialize)]
                struct RunStream {
                    kind: &'static str,
                    id: String,
                }
                #[derive(serde::Serialize)]
                struct Payload {
                    run_stream: RunStream,
                    text: String,
                }
                #[derive(serde::Serialize)]
                struct Event {
                    #[serde(rename = "type")]
                    kind: &'static str,
                    payload_type: &'static str,
                    causation_id: String,
                    payload: Payload,
                }
                events.push(
                    serde_json::to_value(Event {
                        kind: "muse_record",
                        payload_type: "run.output.delta",
                        causation_id: key.turn,
                        payload: Payload {
                            run_stream: RunStream {
                                kind: "run",
                                id: key.item,
                            },
                            text,
                        },
                    })
                    .unwrap_or_default(),
                );
                if events.len() > Self::MAX_EVENTS {
                    events.remove(0);
                }
            }
        }
    }

    pub(crate) fn clear_if_terminal(&mut self, durable: &str) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(durable) else {
            return;
        };
        let terminal = value
            .get("payload_type")
            .and_then(|value| value.as_str())
            .is_some_and(|kind| kind.starts_with("run.terminal."));
        let same_turn = value.get("causation_id").and_then(|value| value.as_str())
            == self.causation_id.as_deref();
        if terminal && same_turn {
            self.events = Rc::default();
            self.causation_id = None;
        }
    }
}

/// The Claude reply that is still streaming, folded from ephemeral
/// `stream_event` frames. The durable `assistant` frames stay the transcript:
/// each one finalizes the live block it carries, and the turn's `result`
/// clears the rest.
#[derive(Debug, Clone, Default)]
pub(crate) struct ClaudeLiveTurn {
    assembler: crate::claude_adapter::StreamAssembler,
    /// Secret redaction replaced delta text (it can't match secrets split
    /// across chunks), so live blocks hold no text; show a placeholder.
    pub(crate) masked: bool,
}

impl ClaudeLiveTurn {
    /// Apply an ephemeral payload. Returns true when the live view changed.
    pub(crate) fn push(&mut self, payload: serde_json::Value) -> bool {
        let Ok(mut output) = crate::claude_adapter::decode_output(payload) else {
            return false;
        };
        if let crate::claude_adapter::ClaudeOutput::StreamEvent(frame) = &mut output {
            if let crate::claude_adapter::StreamEvent::ContentBlockDelta(delta) = &mut frame.event {
                use crate::claude_adapter::ContentDelta;
                let text = match &mut delta.delta {
                    ContentDelta::Text(d) => Some(&mut d.text),
                    ContentDelta::Thinking(d) => Some(&mut d.thinking),
                    ContentDelta::InputJson(d) => Some(&mut d.partial_json),
                    _ => None,
                };
                if let Some(text) = text.filter(|t| t.as_str() == shared::SECRET_MASK) {
                    text.clear();
                    self.masked = true;
                }
            }
        }
        self.assembler.ingest(&output)
    }

    /// Apply a durable frame (`assistant` finalizes, `result` clears).
    /// Returns true when the live view changed.
    pub(crate) fn observe_durable(&mut self, content: &str) -> bool {
        let Ok(output) = crate::claude_adapter::parse_output(content) else {
            return false;
        };
        let changed = self.assembler.ingest(&output);
        if self.assembler.is_empty() {
            self.masked = false;
        }
        changed
    }

    pub(crate) fn live_messages(
        &self,
    ) -> impl Iterator<Item = &crate::claude_adapter::LiveMessage> {
        self.assembler.live_messages()
    }
}

/// The group a streaming Claude reply renders inside: the transcript's last
/// group, when it is an assistant reply and no sent message waits below it.
/// That is the group the reply's durable frames join, so streaming there
/// means finalizing swaps content in place. Otherwise (the turn's first
/// message) the live reply renders as its own card after everything else.
pub(crate) fn live_reply_group(
    groups: &[Rc<crate::components::renderers::message::MessageGroup>],
    has_pending_sends: bool,
) -> Option<usize> {
    if has_pending_sends {
        return None;
    }
    let last = groups.len().checked_sub(1)?;
    groups[last].is_assistant_reply().then_some(last)
}

fn muse_task_id(value: &serde_json::Value) -> Option<&str> {
    let payload = value.get("payload")?;
    payload
        .get("event")
        .and_then(|event| event.get("task_id"))
        .or_else(|| payload.get("task_id"))
        .and_then(|value| value.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::renderers::message::RenderedMessage;
    use serde_json::json;

    fn groups_of(
        frames: &[serde_json::Value],
    ) -> Vec<Rc<crate::components::renderers::message::MessageGroup>> {
        let messages: Vec<_> = frames
            .iter()
            .map(|frame| RenderedMessage::new(frame.to_string(), None))
            .collect();
        crate::components::renderers::message::group_messages(
            &messages,
            shared::AgentType::Claude,
            None,
        )
        .into_iter()
        .map(Rc::new)
        .collect()
    }

    fn user(text: &str) -> serde_json::Value {
        json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":text}]},"session_id":"s"})
    }

    fn thinking(tokens: u64) -> serde_json::Value {
        json!({"type":"system","subtype":"thinking_tokens","estimated_tokens":tokens,"estimated_tokens_delta":tokens,"session_id":"s","uuid":format!("u-{tokens}")})
    }

    fn assistant_text(id: &str, text: &str) -> serde_json::Value {
        json!({"type":"assistant","message":{"id":id,"type":"message","role":"assistant","model":"claude-opus-5-5","content":[{"type":"text","text":text}],"stop_reason":null,"stop_sequence":null,"usage":null},"session_id":"s"})
    }

    /// The live reply streams inside the group its final frame joins: same
    /// group, same key, so finalizing swaps content in place.
    #[test]
    fn live_reply_streams_in_the_group_its_final_frame_joins() {
        let streaming = [
            user("hi"),
            thinking(50),
            assistant_text("msg_1", "First part."),
        ];
        let before = groups_of(&streaming);
        let at = live_reply_group(&before, false).expect("the reply group is last");

        let mut finished = streaming.to_vec();
        finished.push(assistant_text("msg_2", "Second part."));
        let after = groups_of(&finished);
        assert_eq!(after.len(), before.len(), "the final frame adds no group");
        assert_eq!(after[at].key(at), before[at].key(at));
        let label = |group: &crate::components::renderers::message::MessageGroup| match group {
            crate::components::renderers::message::MessageGroup::IdentityGroup {
                label, ..
            } => label.clone(),
            other => panic!("expected the reply group, got {other:?}"),
        };
        assert_eq!(label(&after[at]), label(&before[at]));
        assert_eq!(label(&after[at]), "Claude - Opus 5.5");
    }

    /// A turn that so far holds only thinking estimates is already the reply
    /// group; the live label fills its header until a durable frame names it.
    #[test]
    fn thinking_only_turn_is_the_live_reply_group() {
        let groups = groups_of(&[user("hi"), thinking(50)]);
        assert_eq!(live_reply_group(&groups, false), Some(groups.len() - 1));
    }

    /// No reply group to join: right after a prompt, below a pending send,
    /// after a terminated turn, or in an empty transcript.
    #[test]
    fn live_reply_without_a_reply_group_renders_on_its_own() {
        assert_eq!(live_reply_group(&groups_of(&[user("hi")]), false), None);
        let replied = groups_of(&[user("hi"), assistant_text("msg_1", "Hello.")]);
        assert_eq!(live_reply_group(&replied, true), None);
        let ended = groups_of(&[
            user("hi"),
            assistant_text("msg_1", "Hello."),
            json!({"type":"result","subtype":"success","is_error":false,"duration_ms":1,"duration_api_ms":1,"num_turns":1,"session_id":"s","total_cost_usd":0.0,"usage":null,"result":"Hello."}),
        ]);
        assert_eq!(live_reply_group(&ended, false), None);
        assert_eq!(live_reply_group(&[], false), None);
    }
    #[test]
    fn muse_live_turn_coalesces_output_and_replaces_task_status() {
        let mut live = MuseLiveTurn::default();
        live.push(json!({
            "payload_type": "task.lifecycle.status",
            "causation_id": "turn-1",
            "payload": {"event": {"task_id": "task-1", "message": "starting"}}
        }));
        live.push(json!({
            "payload_type": "task.lifecycle.status",
            "causation_id": "turn-1",
            "payload": {"event": {"task_id": "task-1", "message": "running"}}
        }));
        live.push(json!({
            "payload_type": "run.output.delta",
            "causation_id": "turn-1",
            "payload": {"text": "hello "}
        }));
        live.push(json!({
            "payload_type": "run.output.delta",
            "causation_id": "turn-1",
            "payload": {"text": "world"}
        }));

        assert_eq!(live.events.len(), 2);
        assert_eq!(live.events[0]["payload"]["event"]["message"], "running");
        assert_eq!(live.events[1]["payload"]["text"], "hello world");
    }

    #[test]
    fn muse_reply_snapshots_replace_per_run_and_feed_the_task_tree() {
        use shared::live_preview::{LivePreview, LivePreviewKey, LivePreviewKind};
        let reply = |turn: &str, run: &str, text: &str| LivePreview {
            key: LivePreviewKey {
                turn: turn.into(),
                item: run.into(),
                kind: LivePreviewKind::MuseReply,
                part: 0,
            },
            text: text.into(),
        };
        let mut live = MuseLiveTurn::default();
        live.push(json!({
            "payload_type": "task.lifecycle.status",
            "causation_id": "turn-1",
            "payload": {"event": {"task_id": "task-1", "message": "running"}}
        }));
        live.set_reply(reply("turn-1", "run-a", "Hel"));
        live.set_reply(reply("turn-1", "run-a", "Hello"));
        live.set_reply(reply("turn-1", "run-b", "child"));
        assert_eq!(live.events.len(), 3);
        assert_eq!(live.events[1]["payload"]["text"], "Hello");
        assert_eq!(live.events[2]["payload"]["text"], "child");

        let mut tree = crate::components::renderers::muse::TaskTree::default();
        live.events.iter().for_each(|event| tree.apply(event));
        assert_eq!(tree.answer(), Some("Hellochild"));

        live.set_reply(reply("turn-2", "run-c", "next"));
        assert_eq!(live.causation_id.as_deref(), Some("turn-2"));
        assert_eq!(live.events.len(), 1);
    }

    #[test]
    fn muse_live_turn_shares_until_a_delta_lands() {
        let mut live = MuseLiveTurn::default();
        live.push(json!({
            "payload_type": "run.output.delta",
            "causation_id": "turn-1",
            "payload": {"text": "a"}
        }));
        // What a render hands to the live group's props.
        let rendered = live.events.clone();
        assert!(
            Rc::ptr_eq(&rendered, &live.events),
            "no delta: same pointer"
        );

        live.push(json!({
            "payload_type": "run.output.delta",
            "causation_id": "turn-1",
            "payload": {"text": "b"}
        }));
        assert!(
            !Rc::ptr_eq(&rendered, &live.events),
            "a delta gets a new pointer"
        );
        assert_eq!(
            rendered[0]["payload"]["text"], "a",
            "the rendered snapshot is untouched"
        );
        assert_eq!(live.events[0]["payload"]["text"], "ab");
    }

    #[test]
    fn muse_live_turn_resets_on_new_causation_and_terminal() {
        let mut live = MuseLiveTurn::default();
        live.push(json!({
            "payload_type": "run.output.delta",
            "causation_id": "turn-1",
            "payload": {"text": "old"}
        }));
        live.push(json!({
            "payload_type": "run.output.delta",
            "causation_id": "turn-2",
            "payload": {"text": "new"}
        }));
        assert_eq!(live.events.len(), 1);
        assert_eq!(live.causation_id.as_deref(), Some("turn-2"));

        live.clear_if_terminal(
            &json!({
                "payload_type": "run.terminal.completed",
                "causation_id": "turn-2",
                "payload": {"text": "done"}
            })
            .to_string(),
        );
        assert!(live.events.is_empty());
        assert!(live.causation_id.is_none());
    }

    fn claude_stream(event: serde_json::Value) -> serde_json::Value {
        json!({
            "type": "stream_event",
            "event": event,
            "parent_tool_use_id": null,
            "uuid": "u",
            "session_id": "s",
            "api_message_id": "msg_1"
        })
    }

    fn claude_text_delta(text: &str) -> serde_json::Value {
        claude_stream(json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": text}
        }))
    }

    fn start_claude_text_block(live: &mut ClaudeLiveTurn) {
        live.push(claude_stream(json!({
            "type": "message_start",
            "message": {"id": "msg_1", "model": "claude-opus-5-5", "role": "assistant", "content": []}
        })));
        live.push(claude_stream(json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": ""}
        })));
    }

    fn live_claude_text(live: &ClaudeLiveTurn) -> Option<String> {
        let message = live.live_messages().next()?;
        match &message.live_blocks().next()?.1.content {
            crate::claude_adapter::LiveContent::Text { text, .. } => Some(text.clone()),
            _ => None,
        }
    }

    #[test]
    fn claude_live_turn_streams_text_until_the_assistant_frame_lands() {
        let mut live = ClaudeLiveTurn::default();
        start_claude_text_block(&mut live);
        assert!(live.push(claude_text_delta("Hel")));
        assert!(live.push(claude_text_delta("lo")));
        assert_eq!(live_claude_text(&live).as_deref(), Some("Hello"));

        let assistant = json!({
            "type": "assistant",
            "message": {
                "id": "msg_1", "type": "message", "role": "assistant",
                "model": "claude-opus-5-5",
                "content": [{"type": "text", "text": "Hello"}],
                "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 1, "output_tokens": 1}
            },
            "parent_tool_use_id": null,
            "session_id": "s",
            "uuid": "a1"
        });
        assert!(live.observe_durable(&assistant.to_string()));
        assert!(live.live_messages().next().is_none());
    }

    #[test]
    fn claude_live_turn_hides_masked_deltas_and_result_clears() {
        let mut live = ClaudeLiveTurn::default();
        start_claude_text_block(&mut live);
        live.push(claude_text_delta(shared::SECRET_MASK));
        live.push(claude_text_delta(shared::SECRET_MASK));
        assert!(live.masked);
        assert_eq!(live_claude_text(&live).as_deref(), Some(""));

        let result = json!({
            "type": "result", "subtype": "success", "is_error": false,
            "duration_ms": 1, "duration_api_ms": 1, "num_turns": 1,
            "session_id": "s", "total_cost_usd": 0.0
        });
        assert!(live.observe_durable(&result.to_string()));
        assert!(live.live_messages().next().is_none());
        assert!(!live.masked);
    }
}
