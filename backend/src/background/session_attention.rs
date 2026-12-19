use super::*;
use shared::api::SessionAttention;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use std::time::Duration;

/// How long to gather further invalidations after the first one wakes the
/// watcher, so a burst of frames costs one read.
const ATTENTION_COALESCE: Duration = Duration::from_millis(250);

/// The least time between two invalidation-driven reads. A session in a busy
/// turn persists frames continuously, and its members are re-read at most
/// this often.
const ATTENTION_MIN_INTERVAL: Duration = Duration::from_secs(2);

/// How often every connected user is re-read regardless of invalidations.
/// This catches changes no write announces (an approval request expiring, a
/// session paused) and any invalidation a future write path forgets.
const ATTENTION_RECOVERY: Duration = Duration::from_secs(30);

/// Push each connected user's attention rows over their user channel, so
/// browsers need not poll `GET /api/session-attention`.
///
/// Reads are driven by writes. `SessionManager::invalidate_attention` marks a
/// session dirty (every persisted session frame, proxy connect and disconnect,
/// and read receipts do), and only that session's connected members are read
/// again. A user with no activity costs one read per `ATTENTION_RECOVERY`.
///
/// This task is the only sender of `ServerToClient::SessionAttention`. A
/// socket therefore receives snapshots in the order they were read, and the
/// newest one it holds is always current. A socket that sends `Hello` asks for
/// a snapshot through `SessionManager::request_attention_snapshot`.
pub async fn watch_session_attention(state: Arc<AppState>) {
    let mut previous: HashMap<Uuid, Vec<SessionAttention>> = HashMap::new();
    let mut owed: HashSet<Uuid> = HashSet::new();
    let mut dirty: HashSet<Uuid> = HashSet::new();
    let mut recovery = tokio::time::interval(ATTENTION_RECOVERY);
    recovery.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let full = tokio::select! {
            _ = recovery.tick() => true,
            _ = state.session_manager.attention_requested() => false,
        };
        if !full {
            tokio::time::sleep(ATTENTION_COALESCE).await;
        }
        // Take queued work before reading, so work queued during the read is
        // answered by the next pass rather than lost.
        owed.extend(state.session_manager.take_attention_resyncs());
        dirty.extend(state.session_manager.take_attention_invalidations());
        let users = state.session_manager.get_all_user_ids();
        previous.retain(|user, _| users.contains(user));
        owed.retain(|user| users.contains(user));
        if users.is_empty() {
            dirty.clear();
            continue;
        }
        if !full && owed.is_empty() && dirty.is_empty() {
            continue;
        }
        let reader = state.clone();
        let (wanted, sessions) = (owed.clone(), dirty.iter().copied().collect::<Vec<_>>());
        let result = state
            .with_db(move |conn| {
                let targets = if full {
                    users
                } else {
                    affected_users(conn, users, wanted, sessions)?
                };
                targets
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
                dirty.clear();
            }
            Err(error) => tracing::warn!(
                "{}: attention query failed: {error:?}",
                crate::markers::SESSION_ATTENTION_WATCH_FAILED
            ),
        }
        if !full {
            tokio::time::sleep(ATTENTION_MIN_INTERVAL - ATTENTION_COALESCE).await;
        }
    }
}

/// The connected users to read again: those owed a snapshot, and connected
/// members of the dirty sessions.
fn affected_users(
    conn: &mut crate::db::DbConnection,
    connected: Vec<Uuid>,
    owed: HashSet<Uuid>,
    dirty: Vec<Uuid>,
) -> Result<Vec<Uuid>, crate::errors::AppError> {
    use crate::schema::session_members;
    use diesel::prelude::*;

    let mut users = owed;
    if !dirty.is_empty() {
        users.extend(
            session_members::table
                .filter(session_members::session_id.eq_any(dirty))
                .filter(session_members::user_id.eq_any(connected))
                .select(session_members::user_id)
                .distinct()
                .load::<Uuid>(conn)?,
        );
    }
    Ok(users.into_iter().collect())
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
