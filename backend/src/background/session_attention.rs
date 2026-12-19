use super::*;
use shared::api::SessionAttention;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// How often connected users' attention is read again. A snapshot is sent
/// only when it differs from the last one that user was sent.
const ATTENTION_SWEEP: std::time::Duration = std::time::Duration::from_secs(2);

/// Push each connected user's attention rows over their user channel, so
/// browsers need not poll `GET /api/session-attention`.
///
/// This task is the only sender of `ServerToClient::SessionAttention`. A
/// socket therefore receives snapshots in the order they were read, and the
/// newest one it holds is always current. A socket that sends `Hello` asks for
/// a snapshot through `SessionManager::request_attention_snapshot`, which
/// wakes this task early.
pub async fn watch_session_attention(state: Arc<AppState>) {
    let mut previous: HashMap<Uuid, Vec<SessionAttention>> = HashMap::new();
    let mut owed: HashSet<Uuid> = HashSet::new();
    let mut interval = tokio::time::interval(ATTENTION_SWEEP);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = state.session_manager.attention_requested() => {}
        }
        // Take requests before reading, so a request made during the read is
        // answered by the next sweep rather than lost.
        owed.extend(state.session_manager.take_attention_resyncs());
        let users = state.session_manager.get_all_user_ids();
        previous.retain(|user, _| users.contains(user));
        owed.retain(|user| users.contains(user));
        if users.is_empty() {
            continue;
        }
        let reader = state.clone();
        let result = state
            .with_db(move |conn| {
                users
                    .into_iter()
                    .map(|user| {
                        crate::handlers::attention::attention_for_user(&reader, conn, user)
                            .map(|rows| (user, rows))
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .await;
        match result {
            Ok(current) => {
                for (user, sessions) in snapshots_to_send(&mut previous, current, &owed) {
                    state.session_manager.broadcast_to_user(
                        &user,
                        shared::ServerToClient::SessionAttention { sessions },
                    );
                }
                owed.clear();
            }
            Err(error) => tracing::warn!(
                "{}: attention query failed: {error:?}",
                crate::markers::SESSION_ATTENTION_WATCH_FAILED
            ),
        }
    }
}

/// The snapshots to send after a sweep: users whose rows changed, and users
/// owed one after connecting. Records what was sent in `previous`.
fn snapshots_to_send(
    previous: &mut HashMap<Uuid, Vec<SessionAttention>>,
    current: Vec<(Uuid, Vec<SessionAttention>)>,
    owed: &HashSet<Uuid>,
) -> Vec<(Uuid, Vec<SessionAttention>)> {
    let mut send = Vec::new();
    for (user, rows) in current {
        if owed.contains(&user) || previous.get(&user) != Some(&rows) {
            previous.insert(user, rows.clone());
            send.push((user, rows));
        }
    }
    send
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(session_id: Uuid, unread: bool) -> SessionAttention {
        SessionAttention {
            session_id,
            unread,
            ..Default::default()
        }
    }

    #[test]
    fn only_changed_or_owed_users_are_sent_a_snapshot() {
        let (alice, bob) = (Uuid::new_v4(), Uuid::new_v4());
        let session = Uuid::new_v4();
        let mut previous = HashMap::new();
        let none = HashSet::new();

        let first = snapshots_to_send(
            &mut previous,
            vec![(alice, vec![row(session, false)]), (bob, vec![])],
            &none,
        );
        assert_eq!(first.len(), 2, "a user's first snapshot is always sent");

        let unchanged = snapshots_to_send(
            &mut previous,
            vec![(alice, vec![row(session, false)]), (bob, vec![])],
            &none,
        );
        assert!(unchanged.is_empty());

        let changed = snapshots_to_send(
            &mut previous,
            vec![(alice, vec![row(session, true)]), (bob, vec![])],
            &none,
        );
        assert_eq!(changed, vec![(alice, vec![row(session, true)])]);

        let owed = HashSet::from([bob]);
        let reconnected = snapshots_to_send(
            &mut previous,
            vec![(alice, vec![row(session, true)]), (bob, vec![])],
            &owed,
        );
        assert_eq!(
            reconnected,
            vec![(bob, vec![])],
            "a reconnecting socket gets a snapshot even when nothing changed"
        );
    }
}
