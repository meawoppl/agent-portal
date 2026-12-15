//! Release verified Claude text, provider-visible thinking and named tool
//! argument prefixes. Other delta payloads keep the normal transport
//! redactor's suppression. Durable messages remain canonical.
mod tool;
use super::OutboundRules;
use crate::secrets::redaction::{MASK, STREAM_PREFIX_BYTES};
use serde_json::Value;
use shared::ServerToClient;
use uuid::Uuid;
use zeroize::Zeroizing;

// A URL-encoded prefix can occupy three wire bytes per matched byte. Keep
// enough raw suffix to detect it even when a percent escape crosses frames.
const LOOKAHEAD: usize = 3 * STREAM_PREFIX_BYTES;
const MAX_CHUNK_BYTES: usize = 64 * 1024;
type Binding = (Uuid, Option<Uuid>, i64);

#[derive(Default)]
pub(super) struct Stream {
    binding: Option<Binding>,
    message: Option<Message>,
}

struct Message {
    id: String,
    parent: Option<String>,
    phase: Phase,
    last_index: Option<u64>,
}

/// The block being checked. Each content block is checked from its own start,
/// so a block that fails stays masked while later blocks stream normally.
enum Phase {
    Idle,
    Prose {
        index: u64,
        kind: Prose,
        pending: Zeroizing<String>,
        plain_text: bool,
    },
    Tool {
        index: u64,
        tool: tool::Tool,
    },
}

#[derive(Clone, Copy)]
pub(super) enum Prose {
    Text,
    Thinking,
}

impl Prose {
    fn of(block_type: &str) -> Option<Self> {
        match block_type {
            "text" => Some(Self::Text),
            "thinking" => Some(Self::Thinking),
            _ => None,
        }
    }

    /// The block field and the matching delta type and field.
    fn field(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Thinking => "thinking",
        }
    }

    fn delta_type(self) -> &'static str {
        match self {
            Self::Text => "text_delta",
            Self::Thinking => "thinking_delta",
        }
    }
}

pub(super) enum Replacement {
    None,
    Start(Prose),
    Delta(Prose, String),
    Argument(String),
}

impl Replacement {
    pub(super) fn apply(self, frame: &mut ServerToClient) {
        let ServerToClient::Ephemeral { payload } = frame else {
            return;
        };
        let (pointer, text) = match self {
            Self::None => return,
            Self::Start(prose) => (
                format!("/event/content_block/{}", prose.field()),
                MASK.into(),
            ),
            Self::Argument(text) => ("/event/delta/partial_json".to_owned(), text),
            Self::Delta(prose, text) => (format!("/event/delta/{}", prose.field()), text),
        };
        if let Some(field) = payload
            .pointer_mut(&pointer)
            .filter(|field| field.is_string())
        {
            *field = Value::String(text);
        }
    }
}

impl Stream {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn observe(
        &mut self,
        binding: Option<Binding>,
        frame: &ServerToClient,
        rules: &OutboundRules,
    ) -> Replacement {
        if self.binding != binding {
            self.clear();
            self.binding = binding;
        }
        let ServerToClient::Ephemeral { payload } = frame else {
            if let ServerToClient::AgentOutput {
                content,
                agent_type,
                ..
            } = frame
            {
                // The browser finalizes one live block per durable frame of
                // this message, so those frames leave later blocks live.
                let keep = self.message.as_ref().is_some_and(|message| {
                    *agent_type == shared::AgentType::Claude && continues(content, message)
                });
                if !keep {
                    self.message = None;
                }
            }
            return Replacement::None;
        };
        if binding.is_none() || payload["type"].as_str() != Some("stream_event") {
            return Replacement::None;
        }

        let event = &payload["event"];
        let kind = event["type"].as_str();
        let id = payload["api_message_id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 512);
        let parent = payload["parent_tool_use_id"].as_str();
        if kind == Some("message_start") {
            self.message = id
                .filter(|_| parent.is_none_or(|id| id.len() <= 512))
                .map(|id| Message {
                    id: id.to_owned(),
                    parent: parent.map(str::to_owned),
                    phase: Phase::Idle,
                    last_index: None,
                });
            return Replacement::None;
        }

        let block = &event["content_block"];
        let prose = (kind == Some("content_block_start"))
            .then(|| block["type"].as_str().and_then(Prose::of))
            .flatten();
        let initial = prose.and_then(|prose| block[prose.field()].as_str());
        let replacement = match prose {
            Some(prose) if initial.is_some_and(|text| !text.is_empty()) => {
                Replacement::Start(prose)
            }
            _ => Replacement::None,
        };
        let Some(message) = self.message.as_mut() else {
            return replacement;
        };
        if id.is_none() && parent == message.parent.as_deref() {
            // Older frames fall back to the most recent message in the
            // browser. Never resume a checked block across such a gap.
            self.message = None;
            return replacement;
        }
        if id != Some(&message.id) || parent != message.parent.as_deref() {
            return replacement;
        }
        let index = event["index"].as_u64();
        match kind {
            Some("message_stop") => self.message = None,
            Some("content_block_start") => {
                let Some(index) = index.filter(|i| message.last_index.is_none_or(|last| *i > last))
                else {
                    self.message = None;
                    return replacement;
                };
                message.last_index = Some(index);
                message.phase = match (prose, initial) {
                    (Some(kind), Some("")) => Phase::Prose {
                        index,
                        kind,
                        pending: Zeroizing::new(String::new()),
                        plain_text: false,
                    },
                    _ if block["type"] == "tool_use"
                        && block["input"].as_object().is_some_and(|o| o.is_empty()) =>
                    {
                        block["name"]
                            .as_str()
                            .and_then(shared::tool_input_preview::preview_shape)
                            .map_or(Phase::Idle, |shape| Phase::Tool {
                                index,
                                tool: tool::Tool::new(shape),
                            })
                    }
                    _ => Phase::Idle,
                };
            }
            Some("content_block_stop") if index.is_some() && index == message.phase.index() => {
                message.phase = Phase::Idle;
            }
            Some("content_block_delta") if index.is_some() && index == message.phase.index() => {
                let delta = &event["delta"];
                let released = match &mut message.phase {
                    Phase::Prose {
                        kind,
                        pending,
                        plain_text,
                        ..
                    } => (delta["type"] == kind.delta_type())
                        .then(|| delta[kind.field()].as_str())
                        .flatten()
                        .and_then(|text| append(pending, plain_text, text, rules))
                        .map(|safe| Replacement::Delta(*kind, safe)),
                    Phase::Tool { tool, .. } => (delta["type"] == "input_json_delta")
                        .then(|| delta["partial_json"].as_str())
                        .flatten()
                        .and_then(|json| tool.push(json, rules))
                        .map(Replacement::Argument),
                    Phase::Idle => None,
                };
                match released {
                    Some(Replacement::Delta(_, safe)) if safe.is_empty() => {}
                    Some(released) => return released,
                    None => message.phase = Phase::Idle,
                }
            }
            _ => {}
        }
        replacement
    }
}

impl Phase {
    fn index(&self) -> Option<u64> {
        match self {
            Self::Idle => None,
            Self::Prose { index, .. } | Self::Tool { index, .. } => Some(*index),
        }
    }
}

/// Durable frames that belong to the message being streamed.
fn continues(content: &Value, message: &Message) -> bool {
    if content["type"] == "system" && content["subtype"] == "thinking_tokens" {
        return true;
    }
    content["type"] == "assistant"
        && content["message"]["id"].as_str() == Some(message.id.as_str())
        && content["parent_tool_use_id"].as_str() == message.parent.as_deref()
}

pub(super) fn checked_snapshot(text: &str, rules: &OutboundRules) -> String {
    append(&mut Zeroizing::new(String::new()), &mut false, text, rules).unwrap_or_default()
}

fn append(
    pending: &mut Zeroizing<String>,
    plain_text: &mut bool,
    text: &str,
    (viewer, owner): &OutboundRules,
) -> Option<String> {
    if text.len() > MAX_CHUNK_BYTES {
        return None;
    }
    pending.push_str(text);
    if !*plain_text {
        // Only a whole JSON document can reinterpret escapes in a Claude text
        // field. Decide from the block start, never from a moving suffix.
        let start = pending.trim_start();
        let ambiguous = match start.as_bytes().first() {
            None => true,
            Some(b'[') => {
                let rest = start[1..].trim_start();
                match rest.as_bytes().first() {
                    None => true,
                    Some(b'"' | b'{' | b'[' | b']' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n') => {
                        return None
                    }
                    _ => false, // e.g. a Markdown link, already impossible as JSON
                }
            }
            Some(b'{' | b'"') => return None,
            _ => false,
        };
        if ambiguous {
            return (pending.len() <= LOOKAHEAD).then(String::new);
        }
        *plain_text = true;
    }
    if viewer.matches_stream_prefix(pending.as_bytes())
        || owner
            .as_ref()
            .is_some_and(|rules| rules.matches_stream_prefix(pending.as_bytes()))
    {
        return None;
    }

    let bytes = pending.as_bytes();
    let tail = &bytes[bytes.len().saturating_sub(LOOKAHEAD)..];
    let hold = if tail.contains(&b'%') {
        // Percent escapes may span frames and have variable decoded width.
        tail.len()
    } else {
        viewer
            .stream_suffix_len(tail)
            .max(owner.as_ref().map_or(0, |r| r.stream_suffix_len(tail)))
    };
    let mut cut = pending.len() - hold;
    while !pending.is_char_boundary(cut) {
        cut -= 1;
    }
    if cut == 0 {
        return Some(String::new());
    }
    let tail = Zeroizing::new(pending[cut..].to_owned());
    let safe = pending[..cut].to_owned();
    *pending = tail;
    Some(safe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::redaction::Redactor;
    use serde_json::json;
    use shared::api::SecretValue;

    fn rules(secret: &str) -> OutboundRules {
        let viewer = Uuid::new_v4();
        let owner = Uuid::new_v4();
        let catalog = Redactor::build(
            1,
            vec![(Uuid::new_v4(), SecretValue(secret.to_owned()), Some(owner))],
        )
        .unwrap();
        (catalog.scoped_for(viewer), Some(catalog.scoped_for(owner)))
    }

    fn frame(event: Value) -> ServerToClient {
        ServerToClient::Ephemeral {
            payload: json!({"type":"stream_event", "api_message_id":"msg_1", "event":event}),
        }
    }

    fn begin(stream: &mut Stream, binding: Binding, rules: &OutboundRules) {
        for event in [
            json!({"type":"message_start"}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        ] {
            stream.observe(Some(binding), &frame(event), rules);
        }
    }

    fn deliver(stream: &mut Stream, binding: Binding, text: &str, rules: &OutboundRules) -> String {
        let raw = frame(
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        );
        let replacement = stream.observe(Some(binding), &raw, rules);
        let mut safe = super::super::redact_outbound(&raw, rules.clone()).unwrap();
        replacement.apply(&mut safe);
        let ServerToClient::Ephemeral { payload } = safe else {
            panic!("Claude delta must remain ephemeral");
        };
        payload["event"]["delta"]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn cumulative_snapshot_holds_partial_owner_secret_and_releases_false_prefix() {
        let rules = rules("secret-value");
        assert_eq!(checked_snapshot("public sec", &rules), "public ");
        assert_eq!(checked_snapshot("public section", &rules), "public section");
        assert_eq!(checked_snapshot("public secret-value", &rules), "");
        assert_eq!(checked_snapshot("public %73%65%63", &rules), "");
    }

    #[test]
    fn muse_reply_snapshots_are_checked_on_delivery() {
        use shared::live_preview::{LivePreview, LivePreviewKey, LivePreviewKind};
        let rules = rules("VALIDATION-CANARY");
        let binding = (Uuid::new_v4(), None, 1);
        let deliver = |text: &str| {
            let frame = ServerToClient::Ephemeral {
                payload: LivePreview {
                    key: LivePreviewKey {
                        turn: "cause".into(),
                        item: "run".into(),
                        kind: LivePreviewKind::MuseReply,
                        part: 0,
                    },
                    text: text.into(),
                }
                .into_payload(),
            };
            let wire = super::super::sanitize_delivery(
                Some(rules.clone()),
                super::super::Delivery::Owned(frame),
                &mut Stream::default(),
                Some(binding),
            )
            .unwrap();
            let value: Value = serde_json::from_str(&wire).unwrap();
            let ServerToClient::Ephemeral { payload } = serde_json::from_value(value).unwrap()
            else {
                panic!("preview must stay ephemeral");
            };
            LivePreview::from_payload(&payload).unwrap().text
        };
        assert_eq!(deliver("Answer: VALI"), "Answer: ");
        assert_eq!(deliver("Answer: VALIDATION-CANARY done"), "");
        assert_eq!(deliver("Answer: valid"), "Answer: valid");
    }

    #[test]
    fn releases_safe_text_and_withholds_a_split_raw_or_encoded_value() {
        let rules = rules("VALIDATION-CANARY");
        let binding = (Uuid::new_v4(), None, 1);
        for (start, finish) in [
            ("VALI", "DATION-CANARY"),
            ("%56A%4", "CIDATION-CANARY"),
            ("VkFMSURB", "VElPTi1DQU5BUlk="),
        ] {
            let mut stream = Stream::default();
            begin(&mut stream, binding, &rules);
            let public = "This public sentence contains only ordinary text. ".repeat(3);
            let shown = deliver(&mut stream, binding, &format!("{public}{start}"), &rules);
            assert!(!shown.is_empty());
            assert!(public.starts_with(&shown));
            assert_eq!(deliver(&mut stream, binding, finish, &rules), MASK);
            assert_eq!(deliver(&mut stream, binding, &public, &rules), MASK);
        }
    }

    fn tool_stream(rules: &OutboundRules, binding: Binding, name: &str) -> Stream {
        let mut stream = Stream::default();
        for event in [
            json!({"type":"message_start"}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":name,"input":{}}}),
        ] {
            stream.observe(Some(binding), &frame(event), rules);
        }
        stream
    }

    fn argument(
        stream: &mut Stream,
        rules: &OutboundRules,
        binding: Binding,
        input: &str,
    ) -> String {
        let frame = frame(
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":input}}),
        );
        let replacement = stream.observe(Some(binding), &frame, rules);
        let mut output = super::super::redact_outbound(&frame, rules.clone()).unwrap();
        replacement.apply(&mut output);
        let ServerToClient::Ephemeral { payload } = output else {
            panic!()
        };
        payload["event"]["delta"]["partial_json"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn bash_previews_only_the_decoded_command_across_every_split() {
        let rules = rules("VALIDATION-CANARY");
        let binding = (Uuid::new_v4(), None, 1);
        let raw = r#"{"description":"VALIDATION-CANARY","extra":{"command":"private"},"command":"echo \"hi\" \ud83d\ude03","other":"private"}"#;
        for split in 0..=raw.len() {
            let mut stream = tool_stream(&rules, binding, "Bash");
            let mut wire = argument(&mut stream, &rules, binding, &raw[..split]);
            let next = argument(&mut stream, &rules, binding, &raw[split..]);
            if next != MASK {
                wire.push_str(&next);
            }
            assert_eq!(
                serde_json::from_str::<Value>(&wire).unwrap(),
                json!({"command":"echo \"hi\" 😃"}),
                "split {split}"
            );
        }
    }

    #[test]
    fn bash_shows_public_prefix_before_finish_and_holds_split_secret() {
        let rules = rules("VALIDATION-CANARY");
        let binding = (Uuid::new_v4(), None, 1);
        let mut stream = tool_stream(&rules, binding, "Bash");
        let public = argument(&mut stream, &rules, binding, r#"{"command":"echo VA"#);
        assert_eq!(public, r#"{"command":"echo "#);
        assert_eq!(
            argument(&mut stream, &rules, binding, r#"L\u0049DATION-CANARY"}"#),
            MASK
        );
        let mut stream = tool_stream(&rules, binding, "Read");
        assert_eq!(
            argument(&mut stream, &rules, binding, r#"{"command":"echo "#),
            "{"
        );
        let mut stream = tool_stream(&rules, binding, "mcp__private__tool");
        assert_eq!(
            argument(&mut stream, &rules, binding, r#"{"file_path":"/tmp"#),
            MASK
        );
        let mut stream = tool_stream(&rules, binding, "Bash");
        assert_eq!(
            argument(
                &mut stream,
                &rules,
                (binding.0, None, 2),
                r#"{"command":"echo "#
            ),
            MASK
        );
    }

    #[test]
    fn named_tool_fields_preview_and_other_arguments_never_appear() {
        let rules = rules("VALIDATION-CANARY");
        let binding = (Uuid::new_v4(), None, 1);
        let raw = r#"{"file_path":"/src/a.rs","replace_all":true,"old_string":"x","token":"VALIDATION-CANARY","new_string":"y"}"#;
        for split in 0..=raw.len() {
            let mut stream = tool_stream(&rules, binding, "Edit");
            let mut wire = argument(&mut stream, &rules, binding, &raw[..split]);
            let next = argument(&mut stream, &rules, binding, &raw[split..]);
            if next != MASK {
                wire.push_str(&next);
            }
            assert_eq!(
                serde_json::from_str::<Value>(&wire).unwrap(),
                json!({"file_path":"/src/a.rs","old_string":"x","new_string":"y"}),
                "split {split}"
            );
        }
        let mut stream = tool_stream(&rules, binding, "Write");
        assert_eq!(
            argument(&mut stream, &rules, binding, r#"{"content":"a VALIDATION"#),
            r#"{"content":"a "#
        );
        assert_eq!(argument(&mut stream, &rules, binding, r#"-CANARY"}"#), MASK);
    }

    #[test]
    fn nested_display_fields_preview_by_array_index_and_hold_secrets() {
        let rules = rules("VALIDATION-CANARY");
        let binding = (Uuid::new_v4(), None, 1);
        let raw = r#"{"todos":[{"content":"Build","status":"pending","activeForm":"Building","note":"VALIDATION-CANARY"},{"content":"Ship \"it\"","status":"completed","activeForm":"Shipping"}]}"#;
        for split in 0..=raw.len() {
            let mut stream = tool_stream(&rules, binding, "TodoWrite");
            let mut wire = argument(&mut stream, &rules, binding, &raw[..split]);
            let next = argument(&mut stream, &rules, binding, &raw[split..]);
            if next != MASK {
                wire.push_str(&next);
            }
            assert_eq!(
                serde_json::from_str::<Value>(&wire).unwrap(),
                json!({"todos":[
                    {"content":"Build","status":"pending","activeForm":"Building"},
                    {"content":"Ship \"it\"","status":"completed","activeForm":"Shipping"}
                ]}),
                "split {split}"
            );
        }
        let mut stream = tool_stream(&rules, binding, "AskUserQuestion");
        assert_eq!(
            argument(
                &mut stream,
                &rules,
                binding,
                r#"{"questions":[{"question":"Use VALID"#
            ),
            r#"{"questions":[{"question":"Use "#
        );
        assert_eq!(
            argument(&mut stream, &rules, binding, r#"ATION-CANARY?"}]}"#),
            MASK
        );
    }

    fn event(stream: &mut Stream, binding: Binding, rules: &OutboundRules, event: Value) -> Value {
        let raw = frame(event);
        let replacement = stream.observe(Some(binding), &raw, rules);
        let mut safe = super::super::redact_outbound(&raw, rules.clone()).unwrap();
        replacement.apply(&mut safe);
        let ServerToClient::Ephemeral { payload } = safe else {
            panic!("Claude delta must remain ephemeral");
        };
        payload["event"].clone()
    }

    #[test]
    fn thinking_and_later_text_blocks_stream_checked() {
        let rules = rules("VALIDATION-CANARY");
        let binding = (Uuid::new_v4(), None, 1);
        let mut stream = Stream::default();
        let mut send = |e: Value| event(&mut stream, binding, &rules, e);
        send(json!({"type":"message_start"}));
        send(
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        );
        let thinking = |text: &str| json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":text}});
        assert_eq!(
            send(thinking("Plan the fix. "))["delta"]["thinking"],
            "Plan the fix. "
        );
        assert_eq!(send(thinking("VALIDATION"))["delta"]["thinking"], MASK);
        assert_eq!(send(thinking("-CANARY now"))["delta"]["thinking"], MASK);
        assert_eq!(send(thinking("more"))["delta"]["thinking"], MASK);
        let signature = send(
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}),
        );
        assert_eq!(signature["delta"]["signature"], "sig");
        send(json!({"type":"content_block_stop","index":0}));
        let text = |index: u64, text: &str| json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}});
        for index in [1, 2] {
            send(
                json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}),
            );
            assert_eq!(
                send(text(index, "Block text."))["delta"]["text"],
                "Block text."
            );
            send(json!({"type":"content_block_stop","index":index}));
            // Stale deltas for a closed block stay masked.
            assert_eq!(send(text(index, "late"))["delta"]["text"], MASK);
        }
        assert_eq!(
            send(
                json!({"type":"content_block_start","index":3,"content_block":{"type":"thinking","thinking":"VALI"}})
            )["content_block"]["thinking"],
            MASK
        );
    }

    #[test]
    fn durable_frames_for_the_message_keep_later_blocks_live() {
        let rules = rules("VALIDATION-CANARY");
        let binding = (Uuid::new_v4(), None, 1);
        let mut stream = Stream::default();
        begin(&mut stream, binding, &rules);
        assert_eq!(deliver(&mut stream, binding, "First.", &rules), "First.");
        stream.observe(
            Some(binding),
            &frame(json!({"type":"content_block_stop","index":0})),
            &rules,
        );
        let durable = |id: &str| ServerToClient::AgentOutput {
            content: json!({"type":"assistant","message":{"id":id,"content":[{"type":"text","text":"First."}]}}),
            agent_type: shared::AgentType::Claude,
            meta: None,
        };
        stream.observe(Some(binding), &durable("msg_1"), &rules);
        stream.observe(Some(binding), &frame(json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}})), &rules);
        let second = frame(
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Second."}}),
        );
        assert!(matches!(
            stream.observe(Some(binding), &second, &rules),
            Replacement::Delta(_, t) if t == "Second."
        ));
        stream.observe(Some(binding), &durable("msg_other"), &rules);
        assert!(matches!(
            stream.observe(Some(binding), &second, &rules),
            Replacement::None
        ));
    }

    #[test]
    fn prose_streams_immediately_and_a_false_prefix_is_released() {
        let rules = rules("VALIDATION-CANARY");
        let binding = (Uuid::new_v4(), None, 1);
        let mut stream = Stream::default();
        begin(&mut stream, binding, &rules);
        assert_eq!(deliver(&mut stream, binding, "Read ", &rules), "Read ");
        assert_eq!(
            deliver(&mut stream, binding, r"C:\docs ", &rules),
            r"C:\docs "
        );
        assert_eq!(deliver(&mut stream, binding, "see VAL", &rules), "see ");
        assert_eq!(deliver(&mut stream, binding, "ley.", &rules), "VALley.");
    }

    #[test]
    fn distinguishes_markdown_from_a_json_document_across_frames() {
        let rules = rules("VALIDATION-CANARY");
        let binding = (Uuid::new_v4(), None, 1);
        let mut stream = Stream::default();
        begin(&mut stream, binding, &rules);
        assert_eq!(deliver(&mut stream, binding, "[", &rules), MASK);
        assert_eq!(
            deliver(&mut stream, binding, "docs](path)", &rules),
            "[docs](path)"
        );
        begin(&mut stream, binding, &rules);
        assert_eq!(deliver(&mut stream, binding, "[", &rules), MASK);
        assert_eq!(
            deliver(&mut stream, binding, r#""some JSON"]"#, &rules),
            MASK
        );
    }

    #[test]
    fn thinking_completion_keeps_the_following_text_live() {
        let rules = rules("VALIDATION-CANARY");
        let binding = (Uuid::new_v4(), None, 1);
        let mut stream = Stream::default();
        for event in [
            json!({"type":"message_start"}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_stop","index":0}),
        ] {
            stream.observe(Some(binding), &frame(event), &rules);
        }
        stream.observe(Some(binding), &ServerToClient::AgentOutput {
            content: json!({"type":"system","subtype":"thinking_tokens","estimated_tokens":700}),
            agent_type: shared::AgentType::Claude, meta: None,
        }, &rules);
        stream.observe(Some(binding), &ServerToClient::AgentOutput {
            content: json!({"type":"assistant","message":{"id":"msg_1","content":[{"type":"thinking","thinking":"done"}]}}),
            agent_type: shared::AgentType::Claude, meta: None,
        }, &rules);
        stream.observe(Some(binding), &frame(json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}})), &rules);
        let delta = frame(
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Here it is."}}),
        );
        assert!(
            matches!(stream.observe(Some(binding), &delta,&rules), Replacement::Delta(_, t) if t == "Here it is.")
        );
    }

    #[test]
    fn rule_generation_changes_never_restart_a_partially_seen_block() {
        let rules = rules("VALIDATION-CANARY");
        let (mut stream, session) = (Stream::default(), Uuid::new_v4());
        begin(&mut stream, (session, None, 1), &rules);
        let public = "ordinary public text ".repeat(8);
        assert_ne!(
            deliver(&mut stream, (session, None, 1), &public, &rules),
            MASK
        );
        assert_eq!(
            deliver(&mut stream, (session, None, 2), &public, &rules),
            MASK
        );
        begin(&mut stream, (session, None, 2), &rules);
        assert_ne!(
            deliver(&mut stream, (session, None, 2), &public, &rules),
            MASK
        );
    }
}
