//! Exercise the app's signed multipart contract through the real Axum router.
//! A retry after the target picker moves must never deliver the same utterance twice.
#![allow(clippy::unwrap_used)]
use std::sync::Arc;

use axum::{
    body::{to_bytes, Body},
    http::{header, Method, Request, StatusCode},
    Router,
};
use backend::{
    models::NewSessionMember,
    schema::{messages, pending_inputs, session_members},
    test_support::{insert_session, insert_user, shared_pool, test_app_state},
};
use diesel::prelude::*;
use hmac::{Hmac, Mac};
use shared::api::pebble::{PebbleConfig, UpdatePebbleConfig};
use tower::ServiceExt;
use tower_cookies::{Cookie, Cookies};
use uuid::Uuid;

const BOUNDARY: &str = "pebble-wire-test";
const AUDIO: &[u8] = b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00M4A isom";

async fn call(app: &Router, req: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    (
        status,
        to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
}

async fn settings(app: &Router, cookie: &str, target: Option<Uuid>) -> PebbleConfig {
    let mut req = Request::builder()
        .uri("/api/pebble")
        .header(header::COOKIE, cookie);
    let body = if let Some(session_id) = target {
        req = req
            .method(Method::PUT)
            .header(header::CONTENT_TYPE, "application/json");
        serde_json::to_vec(&UpdatePebbleConfig {
            enabled: true,
            target_session_id: Some(session_id),
        })
        .unwrap()
    } else {
        Vec::new()
    };
    let (status, bytes) = call(app, req.body(Body::from(body)).unwrap()).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

fn multipart(test: bool, audio: bool) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in [
        ("client", "ring"),
        ("recordedAt", "1700000000123"),
        ("transcription", "Read the build report"),
    ] {
        body.extend(format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").bytes());
    }
    if test {
        body.extend(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"test\"\r\n\r\ntrue\r\n"
            )
            .bytes(),
        );
    }
    if audio {
        body.extend(format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"audio\"; filename=\"voice.m4a\"\r\nContent-Type: audio/mp4\r\n\r\n").bytes());
        body.extend_from_slice(AUDIO);
        body.extend_from_slice(b"\r\n");
    }
    body.extend(format!("--{BOUNDARY}--\r\n").bytes());
    body
}

async fn phone(
    app: &Router,
    uri: &str,
    secret: &str,
    id: Uuid,
    test: bool,
    audio: bool,
) -> StatusCode {
    let body = multipart(test, audio);
    let timestamp = chrono::Utc::now().timestamp();
    let trigger = if test {
        "test-event"
    } else {
        "single-click-hold"
    };
    let mut signer = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    signer.update(format!("v1\n{timestamp}\n{id}\n{trigger}\n{}\n", u8::from(test)).as_bytes());
    signer.update(&body);
    let mut req = Request::post(uri)
        .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            4000,
        ))))
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("X-Index-Webhook-Version", "1")
        .header("X-Index-Timestamp", timestamp.to_string())
        .header("X-Index-Trigger", trigger)
        .header("X-Index-Delivery", id.to_string())
        .header(
            "X-Index-Signature",
            hex::encode(signer.finalize().into_bytes()),
        );
    if audio {
        req = req.header("X-Audio-Size", AUDIO.len());
    }
    if test {
        req = req.header("X-Index-Test", "true");
    }
    call(app, req.body(Body::from(body)).unwrap()).await.0
}

#[tokio::test]
async fn pairing_test_delivery_playback_and_retargeted_retry() {
    let Some(pool) = shared_pool() else { return };
    let mut state = test_app_state(pool.clone());
    state.public_url = "https://portal.example".into();
    let mut conn = pool.get().unwrap();
    let owner = insert_user(&mut conn, "pebble-pair");
    let alpha = insert_session(&mut conn, owner.id, "pebble-a").id;
    let beta = insert_session(&mut conn, owner.id, "pebble-b").id;
    for session_id in [alpha, beta] {
        diesel::insert_into(session_members::table)
            .values(NewSessionMember {
                session_id,
                user_id: owner.id,
                role: "owner".into(),
            })
            .execute(&mut conn)
            .unwrap();
    }
    let jar = Cookies::default();
    let name = shared::protocol::SESSION_COOKIE_NAME;
    jar.signed(&state.cookie_key).add(Cookie::new(
        name,
        format!("{}.{}", owner.id, chrono::Utc::now().timestamp()),
    ));
    let cookie = format!("{name}={}", jar.get(name).unwrap().value());
    let app = backend::routes::build_router(Arc::new(state)).unwrap();
    assert!(!settings(&app, &cookie, None).await.enabled);
    let paired = settings(&app, &cookie, Some(alpha)).await;
    let url = reqwest::Url::parse(paired.webhook_url.as_deref().unwrap()).unwrap();
    let secret = paired.signing_secret.unwrap();
    assert!(settings(&app, &cookie, None).await.signing_secret.is_none());
    let recording = Uuid::new_v4();
    assert!(
        !phone(&app, url.path(), "different key", recording, false, true)
            .await
            .is_success()
    );
    assert!(
        phone(&app, url.path(), &secret, Uuid::new_v4(), true, false)
            .await
            .is_success()
    );
    let status = settings(&app, &cookie, None).await;
    assert!(status.last_test_at.is_some());
    assert!(status.last_delivery_at.is_none());
    assert!(phone(&app, url.path(), &secret, recording, false, true)
        .await
        .is_success());
    assert!(settings(&app, &cookie, None)
        .await
        .last_delivery_at
        .is_some());
    let moved = settings(&app, &cookie, Some(beta)).await;
    assert_eq!(moved.webhook_url.as_deref(), Some(url.as_str()));
    assert!(phone(&app, url.path(), &secret, recording, false, true)
        .await
        .is_success());
    let inputs = pending_inputs::table
        .filter(pending_inputs::session_id.eq_any([alpha, beta]))
        .select((pending_inputs::session_id, pending_inputs::content))
        .load::<(Uuid, String)>(&mut conn)
        .unwrap();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].0, alpha);
    assert!(inputs[0].1.contains("Read the build report"));
    let cards = messages::table
        .filter(messages::session_id.eq(alpha))
        .filter(messages::content.like("%/api/media/%"))
        .select(messages::content)
        .load::<String>(&mut conn)
        .unwrap();
    assert_eq!(cards.len(), 1);
    let start = cards[0].find("/api/media/").unwrap();
    let media = &cards[0][start..start + "/api/media/".len() + 36];
    let (code, recording) = call(
        &app,
        Request::get(media)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(recording, AUDIO);
    assert!(
        !call(&app, Request::get(media).body(Body::empty()).unwrap())
            .await
            .0
            .is_success()
    );
}
