//! `agent-portal show <file>.md` through the real router: membership,
//! validation, and the persisted document card.
use std::sync::Arc;

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
};
use backend::{
    handlers::proxy_tokens::{issue_proxy_token, TokenPersist},
    models::NewSessionMember,
    schema::{messages, session_members},
    test_support::{insert_session, insert_user, shared_pool, test_app_state},
    AppState,
};
use diesel::prelude::*;
use shared::api::{ShowDocumentRequest, ShowDocumentResponse, MAX_SHOW_DOCUMENT_BYTES};
use shared::{PortalContent, PortalMessage};
use tower::ServiceExt;
use uuid::Uuid;

#[allow(clippy::unwrap_used)] // Test fixture setup.
fn token(state: &AppState, user: Uuid) -> String {
    issue_proxy_token(
        &mut state.conn().unwrap(),
        state.jwt_secret.as_bytes(),
        user,
        TokenPersist::Create {
            name: "show-document-test",
        },
        Some(1),
    )
    .unwrap()
    .token
}

#[allow(clippy::unwrap_used)] // Test request construction and response collection.
async fn show(
    state: &Arc<AppState>,
    bearer: Option<&str>,
    id: Uuid,
    request: &ShowDocumentRequest,
) -> (StatusCode, Vec<u8>) {
    let mut req = Request::builder()
        .method("POST")
        .uri(format!("/api/agent/sessions/{id}/document"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = bearer {
        req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = backend::routes::build_router(state.clone())
        .unwrap()
        .oneshot(
            req.body(Body::from(serde_json::to_vec(request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1_000_000)
        .await
        .unwrap()
        .to_vec();
    (status, bytes)
}

fn document(markdown: &str) -> ShowDocumentRequest {
    ShowDocumentRequest {
        markdown: markdown.into(),
        file_path: Some("report.md".into()),
        title: Some("  Perf triage  ".into()),
        collapsed: true,
    }
}

#[tokio::test]
#[allow(clippy::unwrap_used)] // Test assertions.
async fn show_document_persists_a_document_card_for_members_only() {
    let Some(pool) = shared_pool() else { return };
    let mut state = test_app_state(pool);
    state.dev_mode = false;
    let state = Arc::new(state);
    let mut conn = state.conn().unwrap();
    let owner = insert_user(&mut conn, "show-doc-owner");
    let stranger = insert_user(&mut conn, "show-doc-stranger");
    let session = insert_session(&mut conn, owner.id, "docs");
    diesel::insert_into(session_members::table)
        .values(NewSessionMember {
            session_id: session.id,
            user_id: owner.id,
            role: "owner".into(),
        })
        .execute(&mut conn)
        .unwrap();
    let owner_token = token(&state, owner.id);
    let stranger_token = token(&state, stranger.id);
    let markdown = "# Report\n\n- one\n- two\n";

    assert_eq!(
        show(&state, None, session.id, &document(markdown)).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        show(
            &state,
            Some(&stranger_token),
            session.id,
            &document(markdown)
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        show(&state, Some(&owner_token), session.id, &document(" \n "))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let too_big = "x".repeat(MAX_SHOW_DOCUMENT_BYTES + 1);
    assert_eq!(
        show(&state, Some(&owner_token), session.id, &document(&too_big))
            .await
            .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );

    let (status, body) = show(&state, Some(&owner_token), session.id, &document(markdown)).await;
    assert_eq!(status, StatusCode::OK);
    let response: ShowDocumentResponse = serde_json::from_slice(&body).unwrap();
    assert!(response.persisted);
    assert_eq!(response.session_name, "docs");

    let stored: Vec<String> = messages::table
        .filter(messages::session_id.eq(session.id))
        .select(messages::content)
        .load(&mut conn)
        .unwrap();
    assert_eq!(stored.len(), 1, "only the accepted request is stored");
    let portal: PortalMessage = serde_json::from_str(&stored[0]).unwrap();
    match portal.content.as_slice() {
        [PortalContent::Document {
            markdown: text,
            file_path,
            file_size,
            title,
            collapsed,
        }] => {
            assert_eq!(text, markdown);
            assert_eq!(file_path.as_deref(), Some("report.md"));
            assert_eq!(*file_size, markdown.len() as u64);
            assert_eq!(title.as_deref(), Some("Perf triage"));
            assert!(*collapsed);
        }
        other => panic!("expected one document, got {other:?}"),
    }
}
