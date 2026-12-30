use shared::live_preview::{LivePreview, LivePreviewKind, LIVE_PREVIEW_ITEMS};
use shared::AgentType;
use uuid::Uuid;
use yew::prelude::*;

#[derive(Default)]
pub(super) struct ItemPreviews(Vec<LivePreview>);

impl ItemPreviews {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn push(&mut self, agent: AgentType, preview: LivePreview) -> bool {
        let expected_agent = match preview.key.kind {
            LivePreviewKind::AntigravityReply => AgentType::Antigravity,
            LivePreviewKind::MuseReply => AgentType::Muse,
            _ => AgentType::Codex,
        };
        if agent != expected_agent {
            return false;
        }
        if let Some(previous) = self.0.iter_mut().find(|p| p.key == preview.key) {
            if previous.text == preview.text {
                return false;
            }
            *previous = preview;
        } else {
            if self.0.len() == LIVE_PREVIEW_ITEMS {
                self.0.remove(0);
            }
            self.0.push(preview);
        }
        true
    }

    pub fn observe_durable(&mut self, agent: AgentType, content: &str) {
        if self.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
            return;
        };
        if agent == AgentType::Antigravity {
            match value["type"].as_str() {
                Some("antigravity_turn_completed") => self.clear(),
                Some("antigravity_event")
                    if value["event"] == "step_update" && value["is_final"] == true =>
                {
                    if let (Some(trajectory), Some(step)) = (
                        value["trajectory_id"].as_str(),
                        value["step_index"].as_i64(),
                    ) {
                        self.0
                            .retain(|p| p.key.turn != trajectory || p.key.part != step);
                    }
                }
                _ => {}
            }
            return;
        }
        let turn = value["turn_id"].as_str();
        match value["type"].as_str() {
            Some("item.completed") => {
                if let (Some(turn), Some(item)) = (turn, value["item"]["id"].as_str()) {
                    self.0.retain(|p| p.key.turn != turn || p.key.item != item);
                }
            }
            Some("turn.completed" | "turn.failed") => {
                self.0.retain(|p| turn.is_some_and(|id| p.key.turn != id));
            }
            _ => {}
        }
    }

    pub fn view(&self, session_id: Uuid) -> Html {
        self.0
            .iter()
            .filter(|preview| !preview.text.is_empty())
            .map(|preview| render_item_preview(preview, session_id))
            .collect()
    }
}

fn render_item_preview(
    preview: &shared::live_preview::LivePreview,
    session_id: uuid::Uuid,
) -> Html {
    let (label, terminal) = match preview.key.kind {
        LivePreviewKind::CodexReply => ("Codex", false),
        LivePreviewKind::AntigravityReply => ("Antigravity", false),
        LivePreviewKind::MuseReply => ("Muse", false),
        LivePreviewKind::CodexPlan => ("Plan", false),
        LivePreviewKind::CodexReasoningSummary => ("Reasoning summary", false),
        LivePreviewKind::CodexCommandOutput => ("Command output", true),
        LivePreviewKind::CodexFileOutput => ("File change output", true),
    };
    html! {
        <div class="claude-message assistant-message" key={format!("{:?}", preview.key)}>
            <div class="message-header">
                <span class="message-type-badge assistant">{label}</span>
            </div>
            <div class="message-body">
                if terminal {
                    { crate::components::renderers::codex::render_terminal_output(&preview.text, false) }
                } else {
                    { crate::components::markdown::render_markdown_for_session(&preview.text, session_id) }
                }
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::live_preview::{LivePreviewKey, LivePreviewKind};

    #[test]
    fn antigravity_final_step_only_retires_its_trajectory_and_index() {
        let mut state = ItemPreviews::default();
        for trajectory in ["one", "two"] {
            state.push(
                AgentType::Antigravity,
                LivePreview {
                    key: LivePreviewKey {
                        turn: trajectory.into(),
                        item: "7".into(),
                        kind: LivePreviewKind::AntigravityReply,
                        part: 7,
                    },
                    text: "draft".into(),
                },
            );
        }
        state.observe_durable(AgentType::Antigravity, r#"{"type":"antigravity_event","event":"step_update","trajectory_id":"one","step_index":7,"is_final":true}"#);
        assert_eq!(state.0.len(), 1);
        assert_eq!(state.0[0].key.turn, "two");
        state.observe_durable(
            AgentType::Antigravity,
            r#"{"type":"antigravity_turn_completed"}"#,
        );
        assert!(state.is_empty());
    }

    #[test]
    fn snapshots_replace_and_only_matching_final_item_retires() {
        let mut state = ItemPreviews::default();
        let preview = |item: &str, part, text: &str| LivePreview {
            key: LivePreviewKey {
                turn: "turn".into(),
                item: item.into(),
                kind: LivePreviewKind::CodexReasoningSummary,
                part,
            },
            text: text.into(),
        };
        state.push(AgentType::Codex, preview("one", 0, "a"));
        state.push(AgentType::Codex, preview("one", 0, "ab"));
        state.push(AgentType::Codex, preview("one", 1, "next summary"));
        state.push(AgentType::Codex, preview("two", 0, "other item"));
        assert_eq!(state.0.len(), 3);
        assert_eq!(state.0[0].text, "ab");
        state.observe_durable(
            AgentType::Codex,
            r#"{"type":"item.completed","turn_id":"turn","item":{"id":"one"}}"#,
        );
        assert_eq!(state.0.len(), 1);
        assert_eq!(state.0[0].key.item, "two");
        state.observe_durable(
            AgentType::Codex,
            r#"{"type":"turn.completed","turn_id":"turn"}"#,
        );
        assert!(state.is_empty());
    }
}
