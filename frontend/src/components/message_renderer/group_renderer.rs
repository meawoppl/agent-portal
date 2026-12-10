use super::dispatch;
use super::grouping::{visible_group_indices, FrameFacts, GroupCategory, MessageGroup};
use super::local_timestamp;
use super::types::RenderedMessage;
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
    /// Streaming Claude blocks for the reply this group holds, drawn after
    /// its durable parts. The final frame then lands in the same group, so
    /// it replaces the live part in place instead of a separate card
    /// vanishing and the content reappearing higher up.
    #[prop_or_default]
    pub claude_live_parts: Option<Rc<Vec<Html>>>,
    /// The streaming message's model label, for a group that has none of its
    /// own yet (only thinking estimates so far), so the header already reads
    /// what the durable frame will make it.
    #[prop_or_default]
    pub claude_live_label: Option<String>,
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
            // Last index of the thinking run already drawn as one line.
            let mut thinking_through: Option<usize> = None;
            // Render each member first, dropping the ones that produce nothing
            // (empty assistant/user bodies, empty tool results, etc.) so we
            // never emit an empty `grouped-message-part` — a zero-height flex
            // item that the body's `gap` still spaces into a blank row.
            let mut parts: Vec<Html> = visible
                .iter()
                .filter_map(|(i, item_id)| {
                    let i = *i;
                    if thinking_through.is_some_and(|last| i <= last) {
                        return None;
                    }
                    let message = &messages[i];
                    let facts = message.facts(props.agent_type);
                    if *category == GroupCategory::Assistant && is_thinking(&facts) {
                        let run = ThinkingRun::collect(messages, i, props.agent_type);
                        thinking_through = Some(run.last);
                        thinking_chip_count += 1;
                        let animate = props.animate_thinking
                            && run.ends_with_estimate
                            && run.last + 1 == messages.len()
                            && messages[run.last].is_live();
                        let key = message
                            .raw_iso()
                            .map(|iso| format!("thinking-{iso}"))
                            .unwrap_or_else(|| format!("thinking-{i}"));
                        return Some(thinking_line(key, &run, animate));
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
            // Streaming parts go last, exactly where the durable frames that
            // finalize them will be appended. Claude writes one durable frame
            // per block, so each counts in `× N` as its final frame will.
            if let (GroupCategory::Assistant, Some(live)) = (category, &props.claude_live_parts) {
                parts.extend(live.iter().cloned());
            }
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
            } else if let (true, Some(live)) = (label == "Claude", &props.claude_live_label) {
                // The bare name of a group with no model yet.
                live.clone()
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

fn is_thinking(facts: &FrameFacts) -> bool {
    facts.thinking_tokens.is_some() || facts.bare_thinking.is_some()
}

/// Consecutive thinking frames in a reply — `thinking_tokens` estimates and
/// thinking-only assistant frames, in any order — summed into one line.
#[derive(Debug, PartialEq)]
pub(super) struct ThinkingRun {
    /// Sum over estimate bursts of each burst's peak (estimates within a burst
    /// are cumulative; a thinking block ends the burst). `None` without any.
    pub tokens: Option<i64>,
    /// Whether any thinking block arrived, i.e. some thinking finished.
    pub completed: bool,
    /// Summed `thinking_duration_ms` of the blocks that carried one.
    pub duration_ms: Option<u64>,
    /// Visible thinking text, one entry per block that had any.
    pub texts: Vec<String>,
    /// Index of the run's last frame.
    pub last: usize,
    /// The run ends on an estimate, so it may still be counting.
    pub ends_with_estimate: bool,
}

impl ThinkingRun {
    pub(super) fn collect(
        messages: &[RenderedMessage],
        first: usize,
        agent_type: shared::AgentType,
    ) -> Self {
        let mut run = ThinkingRun {
            tokens: None,
            completed: false,
            duration_ms: None,
            texts: Vec::new(),
            last: first,
            ends_with_estimate: false,
        };
        let mut burst_peak = 0;
        for (index, message) in messages.iter().enumerate().skip(first) {
            let facts = message.facts(agent_type);
            if let Some(tokens) = facts.thinking_tokens {
                burst_peak = burst_peak.max(tokens);
                run.tokens = Some(run.tokens.unwrap_or(0));
                run.ends_with_estimate = true;
            } else if let Some(block) = &facts.bare_thinking {
                run.tokens = run.tokens.map(|sum| sum + burst_peak);
                burst_peak = 0;
                run.completed = true;
                if let Some(ms) = block.duration_ms {
                    run.duration_ms = Some(run.duration_ms.unwrap_or(0) + ms);
                }
                run.texts.extend(block.text.clone());
                run.ends_with_estimate = false;
            } else {
                break;
            }
            run.last = index;
        }
        run.tokens = run.tokens.map(|sum| sum + burst_peak);
        run
    }
}

/// One thinking line: the `thinking` badge, the summed token count (rolling
/// as estimates stream in when `animate`), and, once thinking finished, how
/// long it took. Visible thinking text folds under the line, collapsed.
pub(super) fn thinking_line(key: String, run: &ThinkingRun, animate: bool) -> Html {
    let line = html! {
        <>
            <span class="message-type-badge thinking">{ "thinking" }</span>
            if let Some(total) = run.tokens.filter(|total| *total > 0) {
                <span class="message-count" title={format!("~{total} thinking tokens")}>
                    <crate::components::CountUp target={total} start={total} {animate} suffix={" tokens"} compact={true} />
                </span>
            }
            if run.completed {
                <span class="thinking-completed">
                    { thinking_completed_text(super::renderers::shown_thinking_duration(run.duration_ms)) }
                </span>
            }
        </>
    };
    if run.texts.is_empty() {
        return html! {
            <div {key} class="grouped-message-part thinking-pulse-group">{ line }</div>
        };
    }
    html! {
        <details {key} class="grouped-message-part thinking-run">
            <summary class="thinking-pulse-group">{ line }</summary>
            <div class="thinking-content">
                { crate::components::markdown::linkify_urls(&run.texts.join("\n\n")) }
            </div>
        </details>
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
