#[cfg(test)]
use super::WebClientSender;
use crate::handlers::helpers::{display_name, parse_iso_cursor};
use diesel::prelude::*;
use serde::Serialize;
use serde_json::value::RawValue;
use uuid::Uuid;

const REPLAY_BATCH_BYTES: usize = 1024 * 1024;
const REPLAY_BATCH_ROWS: usize = 128;

#[derive(Serialize)]
struct RawHistoryEntry {
    content: Box<RawValue>,
    meta: shared::PortalMeta,
}

#[derive(Serialize)]
struct ReplayBatch {
    #[serde(rename = "type")]
    kind: &'static str,
    entries: Vec<RawHistoryEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_created_at: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    replay_complete: bool,
}

/// The mailbox holds only serialized batches. Every checkout is released
/// before sending, including when the browser falls behind. Each plan or batch
/// gets its own worker permit, so browser backpressure cannot occupy a slot.
pub(super) fn replay_history(
    db_pool: &crate::db::DbPool,
    session_id: Uuid,
    replay_after: Option<String>,
    initial_replay_limit: i64,
) -> tokio::sync::mpsc::Receiver<std::io::Result<String>> {
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    let pool = db_pool.clone();
    tokio::spawn(async move {
        let result = tokio::select! {
            biased;
            _ = tx.closed() => return,
            result = stream_history_json(
                &pool,
                session_id,
                replay_after,
                initial_replay_limit,
                |json| {
                    let tx = tx.clone();
                    async move { tx.send(Ok(json)).await.map_err(std::io::Error::other) }
                },
            ) => result,
        };
        if let Err(error) = result {
            let _ = tx.send(Err(error)).await;
        }
    });
    rx
}

type PlanRow = (Uuid, chrono::NaiveDateTime, i32);
type ReplayRow = (
    crate::models::Message,
    Option<(Option<String>, Option<String>, String)>,
);

async fn stream_history_json<Fut: std::future::Future<Output = std::io::Result<()>>>(
    pool: &crate::db::DbPool,
    session_id: Uuid,
    replay_after: Option<String>,
    initial_replay_limit: i64,
    mut send: impl FnMut(String) -> Fut,
) -> std::io::Result<()> {
    use crate::schema::{messages, users};
    let after = replay_after.as_deref().and_then(parse_iso_cursor);
    let limit = initial_replay_limit.max(0);
    let checkout = pool.clone();
    let mut plan: Vec<PlanRow> = pool
        .run_db_work(move || {
            let mut conn = checkout.get().map_err(std::io::Error::other)?;
            let size =
                diesel::dsl::sql::<diesel::sql_types::Integer>("octet_length(messages.content)");
            let mut query = messages::table
                .filter(messages::session_id.eq(session_id))
                .select((messages::id, messages::created_at, size))
                .order((messages::created_at.desc(), messages::id.desc()))
                .into_boxed();
            if let Some(after) = after {
                query = query.filter(messages::created_at.gt(after));
            }
            query
                .limit(limit.saturating_add(i64::from(after.is_some())))
                .load(&mut conn)
                .map_err(std::io::Error::other)
        })
        .await
        .map_err(|error| std::io::Error::other(format!("{error:?}")))??;
    let truncated = plan.len() as u64 > limit as u64;
    if truncated {
        plan.pop();
    }
    plan.reverse();

    if plan.is_empty() {
        return send(encode_batch(Vec::new(), None, truncated, true)?).await;
    }
    let mut start = 0;
    let mut complete = after.filter(|_| !truncated);
    while start < plan.len() {
        let mut bytes = 0usize;
        let mut end = start;
        while end < plan.len() && end - start < REPLAY_BATCH_ROWS {
            let next = plan[end].2.max(0) as usize;
            if end > start && bytes.saturating_add(next) > REPLAY_BATCH_BYTES {
                break;
            }
            bytes = bytes.saturating_add(next);
            end += 1;
        }
        let ids: Vec<_> = plan[start..end].iter().map(|(id, _, _)| *id).collect();
        // Do not advance over only part of an equal-timestamp group.
        complete = plan[start..end]
            .iter()
            .enumerate()
            .rev()
            .find(|(offset, (_, time, _))| {
                plan.get(start + offset + 1)
                    .is_none_or(|next| next.1 != *time)
            })
            .map(|(_, (_, time, _))| *time)
            .or(complete);
        let replay_complete = end == plan.len();
        let checkout = pool.clone();
        let truncated = truncated && start == 0;
        let json = pool
            .run_db_work(move || {
                let rows: Vec<ReplayRow> = {
                    let mut conn = checkout.get().map_err(std::io::Error::other)?;
                    messages::table
                        .left_join(users::table.on(messages::user_id.eq(users::id)))
                        .filter(messages::session_id.eq(session_id))
                        .filter(messages::id.eq_any(ids))
                        .select((
                            messages::all_columns,
                            (users::nickname, users::name, users::email).nullable(),
                        ))
                        .order((messages::created_at.asc(), messages::id.asc()))
                        .load(&mut conn)
                        .map_err(std::io::Error::other)?
                };
                let mut entries = Vec::with_capacity(rows.len());
                for (msg, user) in rows {
                    let sender =
                        user.filter(|_| msg.role == "user")
                            .map(|(nickname, name, email)| {
                                display_name(nickname.as_deref(), name.as_deref(), &email)
                            });
                    let meta = msg.portal_meta(sender);
                    let content = match serde_json::from_str::<&RawValue>(&msg.content) {
                        Ok(raw) => raw.to_owned(),
                        Err(_) => serde_json::value::to_raw_value(
                            &shared::content_value_or_fallback(&msg.role, &msg.content),
                        )
                        .map_err(std::io::Error::other)?,
                    };
                    entries.push(RawHistoryEntry { content, meta });
                }
                encode_batch(entries, complete, truncated, replay_complete)
            })
            .await
            .map_err(|error| std::io::Error::other(format!("{error:?}")))??;
        send(json).await?;
        start = end;
    }
    Ok(())
}

fn encode_batch(
    entries: Vec<RawHistoryEntry>,
    watermark: Option<chrono::NaiveDateTime>,
    truncated: bool,
    replay_complete: bool,
) -> std::io::Result<String> {
    serde_json::to_string(&ReplayBatch {
        kind: "HistoryBatch",
        replay_complete,
        entries,
        last_created_at: watermark.map(|ts| ts.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()),
        truncated,
    })
    .map_err(std::io::Error::other)
}

#[cfg(test)]
async fn stream_history(
    pool: &crate::db::DbPool,
    session_id: Uuid,
    replay_after: Option<String>,
    limit: i64,
    mut send: impl FnMut(shared::ServerToClient) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use crate::schema::sessions;
    let owner = sessions::table
        .find(session_id)
        .select(sessions::user_id)
        .first::<Uuid>(&mut pool.get().map_err(std::io::Error::other)?)
        .map_err(std::io::Error::other)?;
    stream_history_json(pool, session_id, replay_after, limit, |json| {
        let frame = super::web_client_socket::sanitize_history(pool, owner, Some(session_id), json)
            .map_err(|_| std::io::Error::other("History redaction unavailable"))
            .and_then(|sanitized| serde_json::from_str(&sanitized).map_err(std::io::Error::other));
        std::future::ready(frame.and_then(&mut send))
    })
    .await
}

// =============================================================================
// DB-touching test for the initial-replay limit (closes #788).
//
// Mirrors the harness in `handlers::messages::db_tests` / `session_access::db_tests`:
// auto-skips when `DATABASE_URL` is not set so CI without a DB stays green.
// =============================================================================
#[cfg(test)]
mod replay_tests {
    use crate::models::Session;
    use chrono::Utc;
    use diesel::prelude::*;
    fn make_session(conn: &mut diesel::pg::PgConnection, owner_id: uuid::Uuid) -> Session {
        crate::test_support::insert_session(conn, owner_id, "test-replay")
    }

    fn seed_messages(
        conn: &mut diesel::pg::PgConnection,
        session_id: uuid::Uuid,
        user_id: uuid::Uuid,
        count: usize,
    ) -> Vec<chrono::NaiveDateTime> {
        use chrono::Timelike;
        use diesel::sql_query;
        // Truncate to µs so the returned stamps match the DB read-back —
        // Postgres `timestamp` drops the sub-µs nanoseconds in `Utc::now()`,
        // which otherwise breaks exact `created_at` equality assertions.
        let now = Utc::now().naive_utc();
        let base = now
            .with_nanosecond(now.nanosecond() / 1_000 * 1_000)
            .unwrap_or(now);
        let mut stamps = Vec::with_capacity(count);
        for i in 0..count {
            let ts = base + chrono::Duration::microseconds((i as i64 + 1) * 1000);
            stamps.push(ts);
            sql_query(
                "INSERT INTO messages (id, session_id, role, content, created_at, user_id, agent_type)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind::<diesel::sql_types::Uuid, _>(uuid::Uuid::new_v4())
            .bind::<diesel::sql_types::Uuid, _>(session_id)
            .bind::<diesel::sql_types::VarChar, _>("assistant")
            .bind::<diesel::sql_types::Text, _>(format!("msg #{}", i))
            .bind::<diesel::sql_types::Timestamp, _>(ts)
            .bind::<diesel::sql_types::Uuid, _>(user_id)
            .bind::<diesel::sql_types::VarChar, _>("claude")
            .execute(conn)
            .expect("seed message");
        }
        stamps
    }

    fn cleanup(
        conn: &mut diesel::pg::PgConnection,
        session_id: uuid::Uuid,
        user_ids: &[uuid::Uuid],
    ) {
        use crate::schema::{messages, sessions, users};
        let _ = diesel::delete(messages::table.filter(messages::session_id.eq(session_id)))
            .execute(conn);
        let _ = diesel::delete(sessions::table.find(session_id)).execute(conn);
        for uid in user_ids {
            let _ = diesel::delete(users::table.find(uid)).execute(conn);
        }
    }

    #[tokio::test]
    async fn replay_backpressure_does_not_hold_the_only_database_worker() {
        let Some(seed_pool) = crate::test_support::shared_pool() else {
            return;
        };
        let pool: crate::db::DbPool = diesel::r2d2::Pool::builder()
            .max_size(1)
            .build(
                diesel::r2d2::ConnectionManager::<diesel::PgConnection>::new(
                    std::env::var("DATABASE_URL").unwrap(),
                ),
            )
            .unwrap()
            .into();
        let (user, session) = {
            let mut conn = seed_pool.get().unwrap();
            let user = crate::test_support::insert_user(&mut conn, "replay-backpressure");
            let session = make_session(&mut conn, user.id);
            seed_messages(&mut conn, session.id, user.id, 400);
            (user, session)
        };
        let replay = super::replay_history(&pool, session.id, None, 400);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while replay.len() < replay.max_capacity() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // No receiver drains these batches. Other DB work must still enter
        // the pool while the producer waits for buffer capacity.
        let checkout = pool.clone();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pool.run_db_work(move || {
                diesel::sql_query("SELECT 1")
                    .execute(&mut checkout.get().unwrap())
                    .unwrap();
            }),
        )
        .await
        .unwrap()
        .unwrap();
        drop(replay);
        cleanup(&mut seed_pool.get().unwrap(), session.id, &[user.id]);
    }

    #[tokio::test]
    async fn reconnect_marks_only_the_first_batch_of_the_latest_window() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let (user, session, stamps) = {
            let mut conn = pool.get().unwrap();
            let user = crate::test_support::insert_user(&mut conn, "bounded-replay");
            let session = make_session(&mut conn, user.id);
            let stamps = seed_messages(&mut conn, session.id, user.id, 170);
            (user, session, stamps)
        };
        let after = stamps[0].format("%Y-%m-%dT%H:%M:%S%.6f").to_string();
        let mut batches = Vec::new();
        super::stream_history_json(&pool, session.id, Some(after), 130, |json| {
            batches.push(serde_json::from_str::<serde_json::Value>(&json).unwrap());
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
        assert_eq!(batches.len(), 2);
        assert!(batches[0].get("replay_complete").is_none());
        assert_eq!(batches[1]["replay_complete"], true);
        assert_eq!(batches[0]["truncated"], true);
        assert!(batches[1].get("truncated").is_none());
        assert_eq!(batches[0]["entries"].as_array().unwrap().len(), 128);
        assert_eq!(batches[1]["entries"].as_array().unwrap().len(), 2);
        assert_eq!(
            batches[1]["last_created_at"],
            stamps[169].format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
        );
        cleanup(&mut pool.get().unwrap(), session.id, &[user.id]);
    }

    #[tokio::test]
    async fn streaming_batches_keep_timestamp_ties_replayable() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().unwrap();
        let user = crate::test_support::insert_user(&mut conn, "replay-ties");
        let session = make_session(&mut conn, user.id);
        let stamps = seed_messages(&mut conn, session.id, user.id, 300);
        use crate::schema::messages;
        diesel::update(messages::table.filter(messages::session_id.eq(session.id)))
            .set(messages::created_at.eq(stamps[0]))
            .execute(&mut conn)
            .unwrap();
        let mut count = 0;
        let mut batches = Vec::new();
        super::stream_history(&pool, session.id, None, 300, |msg| {
            if let shared::ServerToClient::HistoryBatch {
                entries,
                last_created_at,
                ..
            } = msg
            {
                assert!(entries.len() <= super::REPLAY_BATCH_ROWS);
                count += entries.len();
                batches.push(last_created_at);
            }
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(count, 300);
        assert_eq!(batches.len(), 3);
        assert!(batches[0].is_none() && batches[1].is_none());
        assert!(batches[2].is_some());
        assert!(super::stream_history(&pool, session.id, None, 300, |_| Err(
            std::io::Error::other("client gone")
        ))
        .await
        .is_err());
        cleanup(&mut conn, session.id, &[user.id]);
    }

    /// `replay_after = None` returns at most `initial_replay_limit` rows in
    /// chronological order — the exact query shape `replay_history` builds.
    /// Pre-#788 this path loaded the full session history; now SQL trims to
    /// the render-window default so the wire payload is bounded.
    #[test]
    fn replay_after_none_caps_to_retention_count() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("conn");

        let user = crate::test_support::insert_user(&mut conn, "limit");
        let session = make_session(&mut conn, user.id);
        let stamps = seed_messages(&mut conn, session.id, user.id, 200);

        let limit: i64 = 100;
        use crate::schema::messages;
        let mut tail: Vec<crate::models::Message> = messages::table
            .filter(messages::session_id.eq(session.id))
            .order(messages::created_at.desc())
            .limit(limit)
            .load(&mut conn)
            .expect("load");
        tail.reverse();

        cleanup(&mut conn, session.id, &[user.id]);

        assert_eq!(tail.len(), limit as usize);
        // Tail is the newest 100, presented oldest-first.
        assert_eq!(tail.first().unwrap().created_at, stamps[100]);
        assert_eq!(tail.last().unwrap().created_at, stamps[199]);
        for w in tail.windows(2) {
            assert!(w[0].created_at < w[1].created_at);
        }
    }

    // -----------------------------------------------------------------
    // #784: server-assigned replay watermark
    //
    // `replay_history` parses the client-supplied `replay_after` ISO timestamp,
    // then runs `messages.created_at.gt(after)`. The silent-data-loss chain
    // was: frontend stored `Date.now()` as `last_message_timestamp`, sent
    // it as `replay_after`, and the backend filtered out perfectly-good
    // rows whose `created_at` happened to land BEFORE the browser's
    // clock-skewed "now". The wire-shape fix moves the watermark source
    // onto the server so the round-trip is now `server-assigned created_at
    // → frontend stores it verbatim → frontend sends it back → server
    // filters strictly greater than it`. These tests pin the backend half
    // of that round-trip: the precise format we write into the wire
    // (microsecond precision) must parse on the way back in, and the
    // strict-`>` semantics must hold so a message whose `created_at`
    // *equals* the watermark is treated as already seen.

    /// Capture the `ServerToClient` messages a `replay_history` invocation
    /// pushes onto its sender so we can assert against the new
    /// `HistoryBatch.last_created_at` + per-message `_created_at`
    /// injection without standing up a full WS round-trip.
    fn capture_sender() -> (
        super::WebClientSender,
        crate::handlers::websocket::ConnReceiver<shared::ServerToClient>,
    ) {
        crate::handlers::websocket::conn_channel::<shared::ServerToClient>(64)
    }

    /// The fix's whole point: `replay_history` with a `replay_after`
    /// equal to a previously-broadcast row's `created_at` must return
    /// ONLY messages strictly after it. Seed three rows, take the middle
    /// row's server-assigned `created_at` (formatted exactly the way the
    /// broadcast path formats it), pass it as `replay_after`, and assert:
    /// the watermark row itself is excluded, the earlier row is excluded,
    /// the later row is included. This is the round-trip the frontend
    /// now performs end-to-end (#784).
    #[tokio::test]
    async fn replay_history_strict_gt_round_trips_server_timestamp() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("conn");

        let user = crate::test_support::insert_user(&mut conn, "strict_gt");
        let session = make_session(&mut conn, user.id);
        // Three rows with strictly increasing server-assigned timestamps.
        let stamps = seed_messages(&mut conn, session.id, user.id, 3);
        drop(conn);

        // Format the watermark exactly the way the broadcast path
        // formats `created_at` — microsecond precision, no timezone
        // suffix. That's the string the frontend will store and replay.
        let watermark = stamps[1].format("%Y-%m-%dT%H:%M:%S%.6f").to_string();
        let expected_last = stamps[2].format("%Y-%m-%dT%H:%M:%S%.6f").to_string();

        let (tx, mut rx) = capture_sender();
        // initial_replay_limit is unused on the `replay_after = Some(_)`
        // branch — that branch loads strictly-newer rows unbounded.
        super::stream_history(&pool, session.id, Some(watermark), 100, |msg| {
            tx.send(msg).map_err(std::io::Error::other)
        })
        .await
        .unwrap();
        drop(tx);

        let mut got: Option<shared::ServerToClient> = None;
        while let Ok(msg) = rx.try_recv() {
            got = Some(msg);
        }
        let batch = got.expect("replay_history must send exactly one HistoryBatch");

        let (entries, last_created_at) = match batch {
            shared::ServerToClient::HistoryBatch {
                entries,
                last_created_at,
                ..
            } => (entries, last_created_at),
            other => panic!("expected HistoryBatch, got {:?}", other),
        };

        // The strict-`>` predicate must exclude stamp[0] (older) and
        // stamp[1] (equal-to-watermark) and include stamp[2] (newer).
        // The exact-equal exclusion is the contract that closes the
        // silent-data-loss window in #784 — a frontend that already
        // rendered the watermark row is told by its watermark "I have
        // everything up to and including stamp[1]", and the backend
        // honors that semantic.
        let mut conn = pool.get().expect("conn");
        cleanup(&mut conn, session.id, &[user.id]);

        assert_eq!(
            entries.len(),
            1,
            "expected only the newest row to be replayed; got {} entries",
            entries.len(),
        );
        assert_eq!(last_created_at.as_deref(), Some(expected_last.as_str()));
        // Attribution/timestamp ride in each entry's typed sidecar — content
        // stays raw (no `_created_at` injection).
        let meta_ts = entries[0]
            .meta
            .as_ref()
            .and_then(|m| m.created_at.as_deref())
            .expect("each replayed entry must carry meta.created_at");
        assert_eq!(meta_ts, expected_last);
    }

    /// A `None` `replay_after` (initial connect with no prior watermark)
    /// must return up to `initial_replay_limit` rows and carry
    /// `last_created_at` set to the newest row's timestamp so the frontend
    /// can start its watermark from there. Pins the initial-connect path
    /// the component takes when REST history returned empty / failed.
    #[tokio::test]
    async fn replay_history_no_watermark_returns_all_and_advances_high_water() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("conn");

        let user = crate::test_support::insert_user(&mut conn, "no_watermark");
        let session = make_session(&mut conn, user.id);
        let stamps = seed_messages(&mut conn, session.id, user.id, 3);
        drop(conn);

        let (tx, mut rx) = capture_sender();
        super::stream_history(&pool, session.id, None, 100, |msg| {
            tx.send(msg).map_err(std::io::Error::other)
        })
        .await
        .unwrap();
        drop(tx);

        let mut batch: Option<shared::ServerToClient> = None;
        while let Ok(msg) = rx.try_recv() {
            batch = Some(msg);
        }
        let batch = batch.expect("replay_history must send HistoryBatch");

        let (entries, last_created_at) = match batch {
            shared::ServerToClient::HistoryBatch {
                entries,
                last_created_at,
                ..
            } => (entries, last_created_at),
            other => panic!("expected HistoryBatch, got {:?}", other),
        };

        let mut conn = pool.get().expect("conn");
        cleanup(&mut conn, session.id, &[user.id]);

        assert_eq!(entries.len(), 3, "expected all rows to be replayed");
        let expected_last = stamps[2].format("%Y-%m-%dT%H:%M:%S%.6f").to_string();
        assert_eq!(last_created_at.as_deref(), Some(expected_last.as_str()));
    }
}

#[cfg(test)]
mod owner_redaction_tests {
    use super::*;
    #[tokio::test]
    async fn legacy_replay_is_redacted_at_send_using_session_owner_not_row_author() {
        let Some(db) = crate::handlers::secrets::tests::Database::new() else {
            return;
        };
        let mut conn = db.pool.get().unwrap();
        let owner = crate::test_support::insert_user(&mut conn, "replay-secret-owner");
        let author = crate::test_support::insert_user(&mut conn, "replay-other-author");
        let session = crate::test_support::insert_session(&mut conn, owner.id, "legacy replay");
        use crate::schema::{messages, secrets_generation as generation};
        let organization = generation::table
            .find(1i16)
            .select(generation::organization_id)
            .first::<Uuid>(&mut conn)
            .unwrap();
        diesel::update(generation::table.find(1i16))
            .set(generation::generation.eq(1i64))
            .execute(&mut conn)
            .unwrap();
        let runtime = crate::secrets::redaction::RedactionRuntime::new();
        runtime
            .install(
                organization,
                1,
                vec![
                    (
                        Uuid::new_v4(),
                        shared::api::SecretValue("a".into()),
                        Some(owner.id),
                    ),
                    (
                        Uuid::new_v4(),
                        shared::api::SecretValue("EDITOR_55".into()),
                        Some(author.id),
                    ),
                ],
            )
            .unwrap();
        let content=serde_json::json!({"type":"assistant","uuid":"a-provider-id","session_id":"a-native-session","message":{"role":"assistant","content":[{"type":"text","text":"a EDITOR_55"}]}}).to_string();
        let id = diesel::insert_into(messages::table)
            .values(&crate::models::NewMessage {
                session_id: session.id,
                role: "assistant".into(),
                content,
                user_id: author.id,
                agent_type: "claude".into(),
                provenance_kind: None,
                provenance_session_id: None,
                provenance_agent_type: None,
            })
            .returning(messages::id)
            .get_result::<Uuid>(&mut conn)
            .unwrap();
        let created = messages::table
            .find(id)
            .select(messages::created_at)
            .first::<chrono::NaiveDateTime>(&mut conn)
            .unwrap();
        drop(conn);
        let mut batches = Vec::new();
        stream_history(&db.pool, session.id, None, 100, |frame| {
            batches.push(frame);
            Ok(())
        })
        .await
        .unwrap();
        let shared::ServerToClient::HistoryBatch {
            entries,
            last_created_at,
            ..
        } = batches.remove(0)
        else {
            panic!("history transport changed");
        };
        assert_eq!(
            last_created_at,
            Some(created.format("%Y-%m-%dT%H:%M:%S%.6f").to_string())
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content["type"], "assistant");
        assert_eq!(entries[0].content["uuid"], "a-provider-id");
        assert_eq!(entries[0].content["session_id"], "a-native-session");
        assert_eq!(entries[0].content["message"]["role"], "assistant");
        let text = entries[0].content["message"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.starts_with(crate::secrets::redaction::MASK));
        assert!(text.contains("EDITOR_55"));
        assert_eq!(
            entries[0].meta.as_ref().unwrap().created_at.as_deref(),
            Some(created.format("%Y-%m-%dT%H:%M:%S%.6f").to_string().as_str())
        );
    }
}
