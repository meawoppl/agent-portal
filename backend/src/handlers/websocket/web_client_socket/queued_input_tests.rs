use super::*;
use crate::models::NewPendingInput;
use crate::schema::{pending_inputs, sessions};
use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};

fn send_input(
    state: &AppState,
    tx: &WebClientSender,
    user_id: Uuid,
    session: Uuid,
    client_msg_id: Uuid,
) {
    let ctx = WebClientCtx {
        app_state: state,
        session_manager: &state.session_manager,
        db_pool: &state.db_pool,
        tx,
        user_id,
        initial_replay_limit: 0,
        browser_consent_until: None,
    };
    handle_web_client_message(
        ClientToServer::AgentInput {
            content: serde_json::json!("while you were away"),
            send_mode: None,
            reasoning_effort: None,
            client_msg_id: Some(client_msg_id),
        },
        ctx,
        &mut Some(SessionId::from(session.to_string())),
        &mut Some(session),
        &mut HashMap::new(),
        &mut None,
    );
}

/// The stages the sender saw for one input, with whether each was queued.
fn stages(
    rx: &mut crate::handlers::websocket::ConnReceiver<ServerToClient>,
) -> Vec<(shared::InputDeliveryStage, bool)> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|frame| match frame {
            ServerToClient::InputProgress { stage, queued, .. } => Some((stage, queued)),
            _ => None,
        })
        .collect()
}

/// With the agent offline, an input says it is queued only once it is
/// durably stored; a row that fails to persist after a valid sequence
/// bump never claims it.
#[test]
fn offline_input_is_queued_only_when_durably_stored() {
    use shared::InputDeliveryStage::{Failed, ServerReceived};
    let Some(pool) = shared_pool() else { return };
    let state = test_app_state(pool);
    let mut conn = state.conn().unwrap();
    let owner = insert_user(&mut conn, "queued-owner");
    let session = insert_session(&mut conn, owner.id, "queued");
    let (tx, mut rx) = super::super::conn_channel(64);
    let (other_tx, mut other_rx) = super::super::conn_channel(64);
    state
        .session_manager
        .add_web_client(SessionId::from(session.id.to_string()), other_tx);

    send_input(&state, &tx, owner.id, session.id, Uuid::new_v4());
    assert_eq!(stages(&mut rx), [(ServerReceived, true)]);
    // The queued notice is the sender's alone.
    assert!(!std::iter::from_fn(|| other_rx.try_recv().ok())
        .any(|frame| matches!(frame, ServerToClient::InputProgress { queued: true, .. })));

    // Occupy the next sequence: a conflicting insert must roll back its
    // sequence bump and explicitly reject the input, never claim delivery.
    let next: i64 = sessions::table
        .find(session.id)
        .select(sessions::input_seq)
        .first(&mut conn)
        .unwrap();
    diesel::insert_into(pending_inputs::table)
        .values(NewPendingInput {
            session_id: session.id,
            seq_num: next + 1,
            content: "\"squatter\"".into(),
            send_mode: "normal".into(),
            client_msg_id: None,
            reasoning_effort: None,
        })
        .execute(&mut conn)
        .unwrap();
    let rejected_id = Uuid::new_v4();
    send_input(&state, &tx, owner.id, session.id, rejected_id);
    assert_eq!(stages(&mut rx), [(Failed, false)]);
    // A reconnect that missed the rejection must receive a terminal
    // verdict rather than leave the browser outbox waiting forever.
    send_input(&state, &tx, owner.id, session.id, rejected_id);
    assert_eq!(stages(&mut rx), [(Failed, false)]);
    assert_eq!(
        sessions::table
            .find(session.id)
            .select(sessions::input_seq)
            .first::<i64>(&mut conn)
            .unwrap(),
        next
    );
    assert_eq!(
        pending_inputs::table
            .filter(pending_inputs::session_id.eq(session.id))
            .count()
            .get_result::<i64>(&mut conn)
            .unwrap(),
        2
    );
    assert_eq!(
        pending_inputs::table
            .filter(pending_inputs::session_id.eq(session.id))
            .filter(pending_inputs::client_msg_id.eq(Some(rejected_id)))
            .count()
            .get_result::<i64>(&mut conn)
            .unwrap(),
        0
    );
}
#[test]
fn sequence_overflow_rejects_the_matching_input_without_dispatch() {
    let Some(pool) = shared_pool() else { return };
    let state = test_app_state(pool);
    let mut conn = state.conn().unwrap();
    let owner = insert_user(&mut conn, "sequence-fault");
    let session = insert_session(&mut conn, owner.id, "sequence-fault");
    diesel::update(sessions::table.find(session.id))
        .set(sessions::input_seq.eq(i64::MAX))
        .execute(&mut conn)
        .unwrap();
    let (tx, mut rx) = super::super::conn_channel(8);
    let id = Uuid::new_v4();
    send_input(&state, &tx, owner.id, session.id, id);
    assert!(
        matches!(rx.try_recv().unwrap(), ServerToClient::InputProgress {client_msg_id, stage: shared::InputDeliveryStage::Failed, ..} if client_msg_id == id)
    );
    assert!(rx.try_recv().is_err());
    assert_eq!(
        pending_inputs::table
            .filter(pending_inputs::session_id.eq(session.id))
            .count()
            .get_result::<i64>(&mut conn)
            .unwrap(),
        0
    );
}

#[test]
fn exhausted_pool_returns_correlated_failure() {
    use diesel::r2d2::{ConnectionManager, Pool};
    let Ok(url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let pool = Pool::builder()
        .max_size(1)
        .connection_timeout(std::time::Duration::from_millis(250))
        .build(ConnectionManager::<PgConnection>::new(url))
        .unwrap();
    let state = test_app_state(pool.into());
    let _held = state.conn().unwrap();
    let (tx, mut rx) = super::super::conn_channel(8);
    let id = Uuid::new_v4();
    send_input(&state, &tx, Uuid::new_v4(), Uuid::new_v4(), id);
    assert!(
        matches!(rx.try_recv().unwrap(), ServerToClient::InputProgress {client_msg_id, stage: shared::InputDeliveryStage::Failed, message:Some(reason), ..} if client_msg_id == id && reason.contains("temporarily unavailable"))
    );
    assert!(rx.try_recv().is_err());
}
