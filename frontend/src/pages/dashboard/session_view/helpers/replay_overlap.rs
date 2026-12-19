//! Replay/live overlap.
//!
//! The server registers a view for live frames before it reads the history it
//! replays, so a row persisted in between arrives twice: once live and once
//! in the replay batch, in either order. Frames carry no row id, but a
//! persisted row's server timestamp (microseconds) together with its content
//! identifies it. Rows without a server timestamp (optimistic sends, error
//! envelopes) are never treated as duplicates.

use crate::components::message_renderer::RenderedMessage;

/// How far back from the newest row a duplicate is looked for. The overlap
/// spans only the frames persisted while the replay was being read.
const OVERLAP_WINDOW: usize = 256;

/// Whether `message` is a persisted row already present near the end of
/// `rendered`.
pub(crate) fn already_rendered<'a>(
    rendered: impl DoubleEndedIterator<Item = &'a RenderedMessage>,
    message: &RenderedMessage,
) -> bool {
    let Some(at) = message.raw_iso() else {
        return false;
    };
    rendered
        .rev()
        .take(OVERLAP_WINDOW)
        .any(|seen| seen.raw_iso() == Some(at) && seen.content() == message.content())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::PortalMeta;

    fn row(content: &str, at: Option<&str>) -> RenderedMessage {
        RenderedMessage::new(
            content.to_string(),
            at.map(|at| PortalMeta {
                created_at: Some(at.to_string()),
                ..Default::default()
            }),
        )
    }

    #[test]
    fn a_persisted_row_seen_live_is_dropped_from_replay_and_vice_versa() {
        let reply = r#"{"type":"assistant"}"#;
        let at = "2026-12-19T12:00:00.000001";
        let rendered = [row(reply, Some(at))];
        assert!(already_rendered(rendered.iter(), &row(reply, Some(at))));
        // A different row at the same instant, or the same text later, is new.
        assert!(!already_rendered(
            rendered.iter(),
            &row(r#"{"type":"result"}"#, Some(at))
        ));
        assert!(!already_rendered(
            rendered.iter(),
            &row(reply, Some("2026-12-19T12:00:00.000002"))
        ));
        // Without a server timestamp nothing identifies the row.
        let unstamped = [row(reply, None)];
        assert!(!already_rendered(unstamped.iter(), &row(reply, None)));
    }
}
