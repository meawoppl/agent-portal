//! Pure state helpers for `SessionView` buffers.
//!
//! These helpers keep retention and turn-metric ordering rules out of the
//! component event loop. They mutate only the buffer passed to them, which
//! makes the invariants easy to unit-test without mounting Yew.

use crate::components::renderers::message::RenderedMessage;
use shared::TurnMetrics;

use super::types::{MAX_MESSAGES_PER_SESSION, MAX_MESSAGES_WHILE_SCROLLED_BACK};

/// Trim a chronological buffer to at most `max_cost` counted items.
///
/// Items for which `counts_toward_limit` is false remain alongside the newest
/// counted tail without displacing it. Free items older than that tail are
/// discarded too, preventing detached metadata from growing without bound.
pub(super) use shared::render_budget::retain_newest_items_by_cost;

/// The live message buffer.
///
/// Reads go through `Deref`; the only mutable access is [`Transcript::edit`],
/// which bumps [`Transcript::revision`]. `SessionView` caches its message
/// grouping by revision, so a render that doesn't follow a transcript change
/// (a tool heartbeat, a status line, a parent re-render) reuses it instead of
/// regrouping every message. There is deliberately no `DerefMut`, so a new
/// mutation site can't forget to invalidate.
#[derive(Default)]
pub(super) struct Transcript {
    messages: Vec<RenderedMessage>,
    revision: u64,
}

impl Transcript {
    pub(super) fn edit(&mut self) -> &mut Vec<RenderedMessage> {
        self.revision += 1;
        &mut self.messages
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }
}

impl std::ops::Deref for Transcript {
    type Target = Vec<RenderedMessage>;

    fn deref(&self) -> &Self::Target {
        &self.messages
    }
}

/// Counted-message budget for the live buffer. While tailing, the normal
/// render budget applies; while scrolled back, eviction is deferred up to a
/// larger ceiling so trimming the top never moves the text being read.
pub(super) fn live_render_budget(tailing: bool) -> usize {
    if tailing {
        MAX_MESSAGES_PER_SESSION
    } else {
        MAX_MESSAGES_WHILE_SCROLLED_BACK
    }
}

/// Re-delivery is a status notification, not a second transcript event. Keep
/// the first position, including when history overlaps live delivery.
pub(super) fn deduplicate_secret_notices(
    messages: &mut Vec<crate::components::renderers::message::RenderedMessage>,
) {
    let mut seen = std::collections::HashSet::new();
    messages.retain(|message| message.secret_request_id().is_none_or(|id| seen.insert(id)));
}

/// A status notification may re-broadcast an old persisted row. It must never
/// rewind replay and cause newer messages to be delivered again on reconnect.
pub(super) fn advance_replay_watermark(watermark: &mut Option<String>, candidate: Option<&str>) {
    let Some(candidate) = candidate else {
        return;
    };
    let parse = |value: &str| {
        chrono::DateTime::parse_from_rfc3339(&shared::time::normalize_iso_utc(value)).ok()
    };
    let Some(next) = parse(candidate) else {
        return;
    };
    let previous = watermark.as_deref().and_then(parse);
    if previous.is_none_or(|previous| next > previous) {
        *watermark = Some(candidate.to_owned());
    }
}

/// Merge replayed rows into the transcript by their server timestamp.
///
/// A replay can carry rows older than the ones already shown: with no or a
/// stale watermark the server replays up to the retention limit, oldest
/// first, while hydration showed only the newest page. Appending them put
/// old rows below the newest ones, and the positional render budget then
/// kept the old block and dropped the real latest reply. Each replayed row
/// now goes before the first timestamped row that is newer than it; rows at
/// or after the newest shown row, and rows without a timestamp, are
/// appended as before. `fresh` is in server order (oldest first).
pub(super) fn merge_replay_by_time<T>(
    buffer: &mut Vec<T>,
    fresh: Vec<T>,
    created_at: impl Fn(&T) -> Option<&str>,
) {
    let parse = |value: &str| {
        chrono::DateTime::parse_from_rfc3339(&shared::time::normalize_iso_utc(value)).ok()
    };
    for row in fresh {
        let Some(at) = created_at(&row).and_then(parse) else {
            buffer.push(row);
            continue;
        };
        let position = buffer
            .iter()
            .position(|kept| {
                created_at(kept)
                    .and_then(parse)
                    .is_some_and(|kept| kept > at)
            })
            .unwrap_or(buffer.len());
        buffer.insert(position, row);
    }
}

/// Claude emits many bodyless cumulative thinking-token markers during one
/// turn. They render as one compact chip and therefore cost nothing against
/// the live DOM budget. The rule lives in `shared::render_budget` — the same
/// definition sizes the backend's `render_limit` hydration page, so the page
/// sent and the buffer kept can never disagree (#1915).
#[cfg(test)]
use shared::render_budget::counts_toward_render_limit;

/// Insert one live `TurnMetrics` into the buffer, preserving `started_at ASC`
/// order and deduping by populated DB `id`.
///
/// Dedup matters because REST hydration and websocket broadcasts can deliver
/// the same row during reconnect. Rows with `None` ids are not deduped: today
/// live backend broadcasts have ids, but keeping `None` rows distinct avoids
/// collapsing future backfills before they are persisted.
pub(super) fn insert_turn_metrics_sorted(buffer: &mut Vec<TurnMetrics>, metrics: TurnMetrics) {
    if let Some(new_id) = metrics.id {
        if let Some(slot) = buffer.iter_mut().find(|m| m.id == Some(new_id)) {
            *slot = metrics;
            return;
        }
    }

    let pos = buffer
        .binary_search_by(|m| m.started_at.cmp(&metrics.started_at))
        .unwrap_or_else(|p| p);
    buffer.insert(pos, metrics);
}

/// Sort a hydrated metrics batch defensively before the view pairs the Nth
/// terminator card with the Nth metrics row.
pub(super) fn sort_turn_metrics_by_start(metrics: &mut [TurnMetrics]) {
    metrics.sort_by_key(|m| m.started_at);
}

#[cfg(test)]
mod tests {
    use super::merge_replay_by_time;

    fn merged(buffer: &[(&str, Option<&str>)], fresh: &[(&str, Option<&str>)]) -> Vec<String> {
        let mut buffer: Vec<(String, Option<String>)> = buffer
            .iter()
            .map(|(n, t)| (n.to_string(), t.map(str::to_string)))
            .collect();
        let fresh = fresh
            .iter()
            .map(|(n, t)| (n.to_string(), t.map(str::to_string)))
            .collect();
        merge_replay_by_time(&mut buffer, fresh, |(_, t)| t.as_deref());
        buffer.into_iter().map(|(n, _)| n).collect()
    }

    #[test]
    fn a_full_replay_leaves_the_newest_rows_last() {
        // Hydration showed 09:45..10:48; the replay starts from 06:05.
        let shown = [
            ("wake-0945", Some("2026-12-30T17:45:16.000001")),
            ("question-1048", Some("2026-12-30T18:48:41.000001")),
            ("reply-1048", Some("2026-12-30T18:48:44.321587")),
        ];
        let replay = [
            ("wake-0605", Some("2026-12-30T14:05:02.000001")),
            ("wake-0625", Some("2026-12-30T14:25:02.000001")),
        ];
        assert_eq!(
            merged(&shown, &replay),
            [
                "wake-0605",
                "wake-0625",
                "wake-0945",
                "question-1048",
                "reply-1048"
            ]
        );
    }

    #[test]
    fn newer_and_untimed_rows_are_appended() {
        let shown = [("a", Some("2026-12-30T18:00:00.000001"))];
        let replay = [("b", Some("2026-12-30T18:00:01.000001")), ("local", None)];
        assert_eq!(merged(&shown, &replay), ["a", "b", "local"]);
    }

    #[test]
    fn a_late_row_lands_between_its_neighbours() {
        let shown = [
            ("a", Some("2026-12-30T18:00:00.000001")),
            ("local-notice", None),
            ("c", Some("2026-12-30T18:00:02.000001")),
        ];
        let replay = [("b", Some("2026-12-30T18:00:01.000001"))];
        assert_eq!(merged(&shown, &replay), ["a", "local-notice", "b", "c"]);
    }

    #[test]
    fn transcript_revision_moves_only_on_edit() {
        let mut transcript = super::Transcript::default();
        let start = transcript.revision();
        assert!(transcript.is_empty());
        assert_eq!(transcript.revision(), start, "reads don't invalidate");
        transcript.edit().clear();
        assert_ne!(transcript.revision(), start);
    }

    use super::*;
    use crate::test_fixtures::TurnMetricsBuilder;
    use uuid::Uuid;

    fn metric(id: Option<Uuid>, started_secs: i64, output_tokens: i64) -> TurnMetrics {
        TurnMetricsBuilder::new()
            .id(id)
            .started_secs(started_secs)
            .output_tokens(output_tokens)
            .model(None)
            .service_tier(None)
            .ttft_ms(None)
            .generation_duration_ms(None)
            .max_gap_ms(None)
            .input_tokens(0)
            .cache_creation(0)
            .cache_read(0)
            .total_cost_usd(None)
            .stop_reason(None)
            .build()
    }

    #[test]
    fn notice_identity_is_typed_and_accepts_json_escaped_tags() {
        use crate::components::renderers::message::RenderedMessage;
        let id = uuid::Uuid::new_v4();
        let canonical =
            shared::PortalMessage::with_content(vec![shared::PortalContent::SecretAccessRequest {
                request_id: id,
            }])
            .to_json()
            .to_string();
        let escaped = canonical.replace("secret_access_request", r"secr\u0065t_access_request");
        assert_eq!(
            RenderedMessage::new(escaped, None).secret_request_id(),
            Some(id)
        );
        let forged = canonical.replace("\"type\":\"portal\"", "\"type\":\"assistant\"");
        assert_eq!(RenderedMessage::new(forged, None).secret_request_id(), None);
    }

    #[test]
    fn secret_notice_replay_keeps_one_original_position_and_distinct_requests() {
        use crate::components::renderers::message::RenderedMessage;
        fn marker(id: uuid::Uuid) -> RenderedMessage {
            RenderedMessage::new(
                shared::PortalMessage::with_content(vec![
                    shared::PortalContent::SecretAccessRequest { request_id: id },
                ])
                .to_json()
                .to_string(),
                None,
            )
        }
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        let text = RenderedMessage::new(
            shared::PortalMessage::text("TASK STARTED".into())
                .to_json()
                .to_string(),
            None,
        );
        let mut messages = vec![marker(first), text.clone(), marker(second)];
        for _ in 0..8 {
            messages.push(marker(first));
            messages.push(text.clone());
        }
        deduplicate_secret_notices(&mut messages);
        assert_eq!(messages.len(), 11);
        assert_eq!(messages[0].secret_request_id(), Some(first));
        assert_eq!(messages[1], text);
        assert_eq!(messages[2].secret_request_id(), Some(second));
        assert_eq!(
            messages
                .iter()
                .filter(|m| m.secret_request_id().is_some())
                .count(),
            2
        );
    }

    #[test]
    fn approval_notifications_cannot_rewind_reconnect_watermark() {
        let mut watermark = Some("2026-11-12T00:08:00Z".into());
        for timestamp in [
            Some("2026-11-12T00:07:52.248753Z"),
            None,
            Some("invalid"),
            Some("2026-11-12T01:08:00+01:00"),
        ] {
            advance_replay_watermark(&mut watermark, timestamp);
            assert_eq!(watermark.as_deref(), Some("2026-11-12T00:08:00Z"));
        }
        advance_replay_watermark(&mut watermark, Some("2026-11-12T00:08:01.000001Z"));
        assert_eq!(watermark.as_deref(), Some("2026-11-12T00:08:01.000001Z"));
    }

    #[test]
    fn server_microsecond_timestamps_seed_and_advance_reconnect_watermark() {
        let mut watermark = None;
        advance_replay_watermark(&mut watermark, Some("2026-11-12T00:08:01.000001"));
        advance_replay_watermark(&mut watermark, Some("2026-11-12T00:08:01.000002"));
        advance_replay_watermark(&mut watermark, Some("2026-11-12T00:08:01.000001Z"));
        assert_eq!(watermark.as_deref(), Some("2026-11-12T00:08:01.000002"));
    }

    #[test]
    fn retain_newest_items_keeps_counted_tail() {
        let mut messages = vec!["old".to_string(), "middle".to_string(), "new".to_string()];

        retain_newest_items_by_cost(&mut messages, 2, |_| true);

        assert_eq!(messages, vec!["middle", "new"]);
    }

    #[test]
    fn retain_newest_items_noops_when_within_limit() {
        let mut messages = vec!["one".to_string(), "two".to_string()];

        retain_newest_items_by_cost(&mut messages, 2, |_| true);

        assert_eq!(messages, vec!["one", "two"]);
    }

    #[test]
    fn scrolled_back_budget_defers_eviction() {
        assert_eq!(live_render_budget(true), MAX_MESSAGES_PER_SESSION);
        assert!(live_render_budget(false) > live_render_budget(true));
    }

    #[test]
    fn free_items_do_not_displace_counted_history() {
        let mut messages = vec!["old", "free-a", "middle", "free-b", "new"];

        retain_newest_items_by_cost(&mut messages, 2, |message| !message.starts_with("free"));

        assert_eq!(messages, vec!["free-a", "middle", "free-b", "new"]);
    }

    #[test]
    fn free_items_before_the_retained_tail_are_discarded() {
        let mut messages = vec!["orphan-free", "old", "middle", "new"];

        retain_newest_items_by_cost(&mut messages, 2, |message| !message.ends_with("free"));

        assert_eq!(messages, vec!["middle", "new"]);
    }

    #[test]
    fn only_claude_thinking_token_markers_are_free() {
        let thinking = r#"{"type":"system","subtype":"thinking_tokens","estimated_tokens":150,"estimated_tokens_delta":50,"session_id":"01890000-0000-7000-8000-000000000001","uuid":"01890000-0000-7000-8000-000000000002"}"#;

        assert!(!counts_toward_render_limit(thinking));
        assert!(counts_toward_render_limit(
            r#"{"type":"system","subtype":"init","session_id":"s"}"#
        ));
        assert!(counts_toward_render_limit("not json"));
    }

    #[test]
    fn insert_turn_metrics_sorted_preserves_started_at_order() {
        let mut buffer = vec![metric(None, 20, 20), metric(None, 40, 40)];

        insert_turn_metrics_sorted(&mut buffer, metric(None, 30, 30));

        let starts: Vec<_> = buffer.iter().map(|m| m.started_at.timestamp()).collect();
        assert_eq!(starts, vec![20, 30, 40]);
    }

    #[test]
    fn insert_turn_metrics_sorted_replaces_matching_id() {
        let id = Uuid::new_v4();
        let mut buffer = vec![metric(Some(id), 20, 20)];

        insert_turn_metrics_sorted(&mut buffer, metric(Some(id), 30, 99));

        assert_eq!(buffer.len(), 1);
        assert_eq!(buffer[0].started_at.timestamp(), 30);
        assert_eq!(buffer[0].output_tokens, 99);
    }

    #[test]
    fn insert_turn_metrics_sorted_keeps_none_id_rows_distinct() {
        let mut buffer = vec![metric(None, 20, 20)];

        insert_turn_metrics_sorted(&mut buffer, metric(None, 20, 99));

        assert_eq!(buffer.len(), 2);
        assert_eq!(
            buffer.iter().map(|m| m.output_tokens).collect::<Vec<_>>(),
            vec![99, 20]
        );
    }

    #[test]
    fn sort_turn_metrics_by_start_orders_hydrated_batch() {
        let mut metrics = vec![metric(None, 30, 30), metric(None, 10, 10)];

        sort_turn_metrics_by_start(&mut metrics);

        assert_eq!(
            metrics
                .iter()
                .map(|m| m.started_at.timestamp())
                .collect::<Vec<_>>(),
            vec![10, 30]
        );
    }
}
