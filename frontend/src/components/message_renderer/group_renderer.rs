use super::dispatch;
use super::grouping::{visible_group_indices, GroupCategory, MessageGroup};
use super::local_timestamp;
use std::collections::HashMap;
use std::rc::Rc;
use uuid::Uuid;
use yew::prelude::*;

#[derive(Properties, PartialEq)]
pub struct MessageGroupRendererProps {
    /// Shared with the caller's cached grouping. `MessageGroup` is `Eq`, so
    /// comparing an unchanged group is a pointer check; a re-render that
    /// didn't regroup (a heartbeat, a status line) never walks its messages.
    pub group: Rc<MessageGroup>,
    pub session_id: Uuid,
    #[prop_or_default]
    pub agent_type: shared::AgentType,
    #[prop_or_default]
    pub current_user_id: Option<String>,
    /// Per-turn metrics for the terminator card in this group, if the group
    /// is a `Single` carrying a terminator and the SessionView has a matching
    /// metrics entry. Forwarded to the inner `MessageRenderer` for the
    /// `Single` variant only — `IdentityGroup`s never contain terminator
    /// shapes (`Result` / `turn.completed` always render as `Single`).
    #[prop_or_default]
    pub turn_metrics: Option<shared::TurnMetrics>,
    #[prop_or_default]
    pub continuation_statuses: Rc<HashMap<Uuid, String>>,
    #[prop_or_default]
    pub on_schedule_continuation: Callback<Uuid>,
    #[prop_or_default]
    pub on_claude_login: Option<Callback<()>>,
    /// The session's latest model id. Codex frames carry no model of their own,
    /// so this is what turns the plain `Codex` name tag into `Codex - Sol 5.6`.
    #[prop_or_default]
    pub model: Option<String>,
    /// Only the current live group can animate thinking estimates.
    #[prop_or_default]
    pub animate_thinking: bool,
    /// Ephemeral records for this Muse turn. Replayed after persisted records
    /// so the one card advances live without writing token deltas to history.
    /// Shared with `MuseLiveTurn` (and `Value` is `Eq`), so a render that
    /// didn't add a delta compares this by pointer instead of walking it.
    /// `None` for every group but the live one, so they allocate nothing.
    #[prop_or_default]
    pub muse_live_events: Option<Rc<Vec<serde_json::Value>>>,
}

/// Whether a portal message is a proxy reconnect notice. These are hidden from
/// the transcript (see `group_messages`). The proxy no longer emits them, but
/// older transcripts carry both the typed `ConnectionCycle` variant and the
/// earlier `Proxy reconnected` markdown cards.
pub(super) fn is_reconnect_notice(portal: &shared::PortalMessage) -> bool {
    match portal.content.as_slice() {
        [shared::PortalContent::ConnectionCycle { .. }] => true,
        [shared::PortalContent::Text { text }] => {
            let first_line = text.lines().next().unwrap_or_default().trim();
            first_line.starts_with("**Proxy reconnected**")
                || first_line.starts_with("Proxy reconnected")
        }
        _ => false,
    }
}

#[function_component(MessageGroupRenderer)]
pub fn message_group_renderer(props: &MessageGroupRendererProps) -> Html {
    // The task tree of a Muse group's persisted records, rebuilt only when the
    // group itself changes. Live deltas arrive many times a second during a
    // turn, and each one used to re-parse and replay every persisted record;
    // now only the live events are replayed on top of this.
    let persisted_muse_tree = use_memo(props.group.clone(), |group| match &**group {
        MessageGroup::IdentityGroup {
            category: GroupCategory::Muse,
            messages,
            ..
        } => {
            let mut tree = crate::components::muse_renderer::TaskTree::default();
            for message in messages {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(message.content()) {
                    tree.apply(&value);
                }
            }
            Some(tree)
        }
        _ => None,
    });
    match &*props.group {
        MessageGroup::Single(json) => {
            html! { <super::MessageRenderer message={json.clone()} session_id={props.session_id} agent_type={props.agent_type} current_user_id={props.current_user_id.clone()} turn_metrics={props.turn_metrics.clone()} continuation_statuses={props.continuation_statuses.clone()} on_schedule_continuation={props.on_schedule_continuation.clone()} on_claude_login={props.on_claude_login.clone()} /> }
        }
        MessageGroup::IdentityGroup {
            category,
            label,
            badge_class,
            messages,
        } => {
            let ts = messages
                .first()
                .and_then(|message| message.display_iso())
                .and_then(local_timestamp);

            // A run of muse journal records renders as ONE task-tree card:
            // the group's records replay through the reducer and the tree
            // draws once, instead of ~100 raw-JSON bubbles per turn. This is
            // also what makes reload work — grouping runs over persisted
            // history, so the tree rebuilds from the transcript itself.
            if *category == GroupCategory::Muse {
                let mut tree = persisted_muse_tree
                    .as_ref()
                    .as_ref()
                    .cloned()
                    .unwrap_or_default();
                // Muse's classifier routes each record to exactly one side:
                // Durable → persisted messages, Ephemeral → this overlay.
                // Applying both sets cannot double-count output chunks unless
                // that classifier invariant changes.
                for event in props
                    .muse_live_events
                    .iter()
                    .flat_map(|events| events.iter())
                {
                    tree.apply(event);
                }
                // Nothing structural and nothing to footnote — a group of
                // records the reducer consumed without visible effect (e.g.
                // pure identity bookkeeping) renders no card at all.
                if tree.is_empty() && tree.other_records().next().is_none() {
                    return html! {};
                }
                return html! {
                    <div class="claude-message assistant-message muse-task-card" title={ts.unwrap_or_default()}>
                        <div class="message-header">
                            <span class="message-type-badge assistant">{ "Muse" }</span>
                        </div>
                        <div class="message-body">
                            { crate::components::muse_renderer::render_task_tree(&tree) }
                        </div>
                    </div>
                };
            }

            if *category == GroupCategory::Antigravity {
                let frames = messages
                    .iter()
                    .filter_map(|message| serde_json::from_str(message.content()).ok());
                let parts = super::renderers::render_antigravity_turn_parts(frames);
                if parts.is_empty() {
                    return html! {};
                }
                let visible_count = parts.len();
                return html! {
                    <div class="claude-message assistant-message" title={ts.unwrap_or_default()}>
                        <div class="message-header">
                            <span class={classes!("message-type-badge", badge_class.clone())}>{ label }</span>
                            if visible_count > 1 {
                                <span class="message-count" title={format!("{} visible updates", visible_count)}>
                                    { format!("× {}", visible_count) }
                                </span>
                            }
                        </div>
                        <div class="message-body grouped-message-body">
                            { for parts.into_iter().map(|content| html! {
                                <div class="grouped-message-part">{ content }</div>
                            }) }
                        </div>
                    </div>
                };
            }

            let wrapper_class = match category {
                GroupCategory::User => "user-message",
                GroupCategory::Portal => "portal-message",
                GroupCategory::Assistant | GroupCategory::Codex => "assistant-message",
                // Handled above with an early return; arm kept for exhaustiveness.
                GroupCategory::Muse | GroupCategory::Antigravity => "assistant-message",
            };
            let visible = visible_group_indices(*category, messages);
            let mut thinking_chip_count = 0;
            let mut thinking_burst: Option<(usize, i64)> = None;
            // An omitted-thinking frame already shown on the chip line before it.
            let mut folded_thinking: Option<usize> = None;
            // Render each member first, dropping the ones that produce nothing
            // (empty assistant/user bodies, empty tool results, etc.) so we
            // never emit an empty `grouped-message-part` — a zero-height flex
            // item that the body's `gap` still spaces into a blank row.
            let parts: Vec<Html> = visible
                .iter()
                .filter_map(|(i, item_id)| {
                    let i = *i;
                    if folded_thinking == Some(i) {
                        return None;
                    }
                    let message = &messages[i];
                    let assistant = *category == GroupCategory::Assistant;
                    let facts = message.facts(props.agent_type);
                    let thinking_key = |index: usize| {
                        messages[index]
                            .raw_iso()
                            .map(|iso| format!("thinking-{iso}"))
                            .unwrap_or_else(|| format!("thinking-{index}"))
                    };
                    if let Some(tokens) = facts.thinking_tokens.filter(|_| assistant) {
                        let (first, peak) = thinking_burst.unwrap_or((i, 0));
                        let peak = peak.max(tokens);
                        if messages.get(i + 1).is_some_and(|next| {
                            next.facts(props.agent_type).thinking_tokens.is_some()
                        }) {
                            thinking_burst = Some((first, peak));
                            return None;
                        }
                        thinking_burst = None;
                        thinking_chip_count += 1;
                        // The omitted thinking block that ends this burst has
                        // only a duration to show: it joins the chip's line.
                        let completed = messages
                            .get(i + 1)
                            .and_then(|next| next.facts(props.agent_type).omitted_thinking);
                        if completed.is_some() {
                            folded_thinking = Some(i + 1);
                        }
                        let animate =
                            props.animate_thinking && i + 1 == messages.len() && message.is_live();
                        return Some(thinking_line(
                            thinking_key(first),
                            Some((peak, animate)),
                            completed,
                        ));
                    }
                    if let Some(duration) = facts.omitted_thinking.filter(|_| assistant) {
                        thinking_chip_count += 1;
                        return Some(thinking_line(thinking_key(i), None, Some(duration)));
                    }
                    let content = dispatch::render_identity_group_part(
                        message,
                        props.agent_type,
                        props.session_id,
                        &props.continuation_statuses,
                        props.on_schedule_continuation.clone(),
                        props.on_claude_login.clone(),
                    )?;
                    // Prefer the codex item id: it is stable across the
                    // item's whole lifecycle, whereas the surviving message's
                    // timestamp changes each time a later frame wins the dedup
                    // — recreating the card and collapsing anything expanded
                    // inside it.
                    let key = item_id
                        .as_ref()
                        .map(|id| format!("i-{id}"))
                        .or_else(|| message.raw_iso().map(|iso| format!("m-{iso}")))
                        .unwrap_or_else(|| format!("m{i}"));
                    Some(html! { <div {key} class="grouped-message-part">{ content }</div> })
                })
                .collect();
            // Every member rendered empty → collapse the whole group card
            // rather than show a header over an empty body.
            if parts.is_empty() {
                return html! {};
            }
            if *category == GroupCategory::Portal {
                return html! {
                    <div class="claude-message portal-message portal-activity" title={ts.unwrap_or_default()}>
                        <div class="message-body grouped-message-body">
                            { for parts.into_iter() }
                        </div>
                    </div>
                };
            }

            let visible_count = parts.len() - thinking_chip_count;
            // Codex output reaches here under either the `Codex` or the
            // `Assistant` category, both carrying the plain `Codex` identity label.
            let header_label = if props.agent_type == shared::AgentType::Codex && label == "Codex" {
                super::codex_label(props.model.as_deref())
            } else {
                label.clone()
            };
            html! {
                <div class={classes!("claude-message", wrapper_class)}>
                    <div class="message-header" title={ts.unwrap_or_default()}>
                        <span class={classes!("message-type-badge", badge_class.clone())}>{ header_label }</span>
                        if visible_count > 1 {
                            <span class="message-count" title={format!("{} consecutive messages", visible_count)}>
                                { format!("× {}", visible_count) }
                            </span>
                        }
                    </div>
                    <div class="message-body grouped-message-body">
                        { for parts.into_iter() }
                    </div>
                </div>
            }
        }
    }
}

/// One thinking line: the `thinking` badge, the token count while estimates
/// exist (rolling as they stream in when `animate`), and, once the omitted
/// thinking block arrives, how long the thinking took. `completed` is the
/// block's `thinking_duration_ms`: `Some(None)` when it arrived without one.
fn thinking_line(key: String, tokens: Option<(i64, bool)>, completed: Option<Option<u64>>) -> Html {
    html! {
        <div {key} class="grouped-message-part thinking-pulse-group">
            <span class="message-type-badge thinking">{ "thinking" }</span>
            if let Some((peak, animate)) = tokens.filter(|(peak, _)| *peak > 0) {
                <span class="message-count" title={format!("~{peak} thinking tokens")}>
                    <crate::components::CountUp target={peak} start={peak} {animate} suffix={" tokens"} compact={true} />
                </span>
            }
            if let Some(duration) = completed {
                <span class="thinking-completed">
                    { thinking_completed_text(duration) }
                </span>
            }
        </div>
    }
}

fn thinking_completed_text(duration_ms: Option<u64>) -> String {
    match duration_ms {
        Some(ms) => format!("thinking completed in {}", shared::fmt::format_duration(ms)),
        None => "thinking completed".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::thinking_completed_text;

    #[test]
    fn completed_bumper_names_the_duration_when_known() {
        assert_eq!(
            thinking_completed_text(Some(1300)),
            "thinking completed in 1.3s"
        );
        assert_eq!(thinking_completed_text(None), "thinking completed");
    }
}
