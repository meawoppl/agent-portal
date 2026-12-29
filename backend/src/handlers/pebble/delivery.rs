//! Prepare outside the receipt transaction; stage the user's input and optional
//! playback card inside it; publish only after commit.
use axum::{
    body::Bytes,
    http::{header, HeaderMap, HeaderValue},
};
use diesel::{prelude::*, PgConnection};
use shared::{media::MediaKind, MessageRole, PortalMessage, ServerToClient};
use uuid::Uuid;

use super::require_target;
use crate::{
    errors::AppError,
    handlers::{
        media_archive::{self, MediaWriteThrough},
        media_store::MediaStore,
        stt,
        websocket::{EnqueueInput, StoredInput},
    },
    models::NewMessage,
    schema::sessions,
    AppState,
};

const CONTENT_TYPE: &str = "audio/mp4";
const FILENAME: &str = "Pebble Index.m4a";

pub(super) struct Prepared {
    text: String,
    audio: Option<Bytes>,
}

fn nonempty_transcript(text: Option<String>) -> Option<String> {
    text.filter(|s| !s.trim().is_empty())
}

fn validate_recording(audio: &[u8], max_mb: u32) -> Result<(), AppError> {
    if audio.len() as u64 > u64::from(max_mb) * 1024 * 1024 {
        return Err(AppError::PayloadTooLarge(format!(
            "Recording exceeds the {max_mb} MB audio limit"
        )));
    }
    // Android and Apple M4A encoders may use different ISO base media brands.
    if audio.len() < 12 || &audio[4..8] != b"ftyp" {
        return Err(AppError::BadRequest("Expected an M4A recording"));
    }
    Ok(())
}

pub(super) async fn prepare(
    state: &AppState,
    user: Uuid,
    target: Uuid,
    transcript: Option<String>,
    audio: Option<Bytes>,
) -> Result<Prepared, AppError> {
    if let Some(bytes) = &audio {
        validate_recording(bytes, state.max_audio_mb)?;
    }
    let text = match nonempty_transcript(transcript) {
        Some(text) => text,
        None => {
            let bytes = audio.clone().ok_or(AppError::BadRequest(
                "Recording contains no speech or audio",
            ))?;
            // Verify the destination before sending any audio to a configured
            // speech provider. Final authorization is locked again at enqueue.
            state
                .with_db(move |conn| require_target(conn, user, target))
                .await?;
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE));
            let result =
                stt::transcribe_audio(state, user, Some(target), None, &headers, bytes).await?;
            nonempty_transcript(Some(result.text))
                .ok_or(AppError::BadRequest("No speech detected in recording"))?
        }
    };
    Ok(Prepared { text, audio })
}

pub(super) struct Staged {
    sender: Uuid,
    target: Uuid,
    input: StoredInput,
    playback: Option<Playback>,
}

// Filesystem writes cannot participate in the database transaction. A
// rollback (including a failed outer commit) drops the staged blob. Following
// commit the ordinary media store's TTL and archive retention take over.
struct StagedBlob {
    store: MediaStore,
    id: Uuid,
    committed: bool,
}

impl Drop for StagedBlob {
    fn drop(&mut self) {
        if !self.committed {
            self.store.remove(&self.id);
        }
    }
}

struct Playback {
    session_id: Uuid,
    blob: StagedBlob,
    frame: ServerToClient,
    archive_copy: Option<MediaWriteThrough>,
}

pub(super) fn stage(
    state: &AppState,
    conn: &mut PgConnection,
    user: Uuid,
    target: Uuid,
    prepared: Prepared,
) -> Result<Staged, AppError> {
    require_target(conn, user, target)?;
    let input = state.session_manager.store_input(
        conn,
        target,
        EnqueueInput {
            content: serde_json::Value::String(
                shared::system_reminder::VoiceSource::PebbleIndex.prompt(prepared.text.trim()),
            ),
            send_mode: None,
            reasoning_effort: None,
            client_msg_id: None,
        },
        None,
    )?;
    let playback = prepared
        .audio
        .map(|bytes| stage_playback(state, conn, target, bytes, &prepared.text))
        .transpose()?
        .flatten();
    Ok(Staged {
        sender: user,
        target,
        input,
        playback,
    })
}

fn can_share_recording(
    rules: &crate::secrets::redaction::Redactor,
    transcript: &str,
    audio: &[u8],
) -> bool {
    rules.redact_str(transcript) == transcript && !rules.contains_bytes(audio)
}

fn stage_playback(
    state: &AppState,
    conn: &mut PgConnection,
    target: Uuid,
    bytes: Bytes,
    transcript: &str,
) -> Result<Option<Playback>, AppError> {
    let (owner, agent_type) = sessions::table
        .find(target)
        .select((sessions::user_id, sessions::agent_type))
        .first::<(Uuid, String)>(conn)?;
    // store_input already holds the session owner's redaction generation.
    // Suppress the original recording if it would reveal masked speech.
    let rules = crate::secrets::redaction::snapshot_for_user(conn, owner)?;
    if !can_share_recording(&rules, transcript, &bytes) {
        return Ok(None);
    }
    let id = state
        .media_store
        .store_bytes(CONTENT_TYPE, &bytes, owner, Some(target))
        .map_err(|_| AppError::ServiceUnavailable("Recording storage unavailable"))?;
    let blob = StagedBlob {
        store: state.media_store.clone(),
        id,
        committed: false,
    };
    let card = PortalMessage::audio_with_info(
        CONTENT_TYPE.into(),
        format!("/api/media/{id}"),
        Some(FILENAME.into()),
        Some(bytes.len() as u64),
    );
    let row = crate::secrets::redaction::insert_message(
        conn,
        NewMessage {
            session_id: target,
            role: MessageRole::Portal.to_string(),
            content: card.to_json().to_string(),
            user_id: owner,
            agent_type,
            provenance_kind: None,
            provenance_session_id: None,
            provenance_agent_type: None,
        },
    )?;
    let frame = ServerToClient::AgentOutput {
        content: serde_json::from_str(&row.content)
            .map_err(|_| AppError::Internal("Cannot decode stored audio card".into()))?,
        agent_type: row.agent_type.parse().unwrap_or_default(),
        meta: Some(row.portal_meta(None)),
    };
    let archive_copy =
        state
            .archive
            .as_ref()
            .filter(|r| r.config.media)
            .map(|_| MediaWriteThrough {
                owner_user_id: owner,
                session_id: target,
                media_id: id,
                kind: MediaKind::Audio,
                content_type: CONTENT_TYPE.into(),
                filename: Some(FILENAME.into()),
                bytes: bytes.to_vec(),
            });
    Ok(Some(Playback {
        session_id: target,
        blob,
        frame,
        archive_copy,
    }))
}

pub(super) fn publish(state: &AppState, staged: Staged) {
    if let Some(mut playback) = staged.playback {
        playback.blob.committed = true;
        state
            .session_manager
            .broadcast_to_web_clients(&playback.session_id, playback.frame);
        if let (Some(runtime), Some(copy)) = (&state.archive, playback.archive_copy) {
            let runtime = runtime.clone();
            tokio::task::spawn_blocking(move || media_archive::write_through(&runtime, copy));
        }
    }
    state.session_manager.set_last_input_sender(
        staged.target,
        staged.sender,
        "Pebble Index".into(),
    );
    state.session_manager.deliver_stored_input(staged.input);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_both_mobile_mp4_brands_and_rejects_unrelated_content() {
        for fixture in [b"\x00\x00\x00\x18ftypisom", b"\x00\x00\x00\x18ftypM4A "] {
            assert!(validate_recording(fixture, 1).is_ok());
        }
        assert!(validate_recording(b"<svg onload=...>", 1).is_err());
        assert!(validate_recording(b"", 1).is_err());
        assert!(matches!(
            validate_recording(b"\x00\x00\x00\x18ftypM4A ", 0),
            Err(AppError::PayloadTooLarge(_))
        ));
    }

    // Exercise all three modes using the production STT client against a
    // local provider. A delivery to an offline session still queues one turn.
    #[tokio::test]
    async fn three_modes_queue_human_input_and_scope_playback_to_the_session() {
        use crate::{
            auth::CurrentUserId,
            handlers::media_store::serve_media,
            schema::pending_inputs,
            test_support::{insert_session, insert_user, shared_pool, test_app_state},
        };
        use axum::{
            extract::{Path, State},
            routing::post,
            Router,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let Some(pool) = shared_pool() else { return };
        let mut state = test_app_state(pool);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::default());
        const AUDIO: &[u8] = b"\x00\x00\x00\x18ftypM4A ";
        let app = Router::new().route("/v1/listen", post({
            let calls = calls.clone();
            move |headers: HeaderMap, body: Bytes| async move {
                assert_eq!(body.as_ref(), AUDIO);
                assert_eq!(headers[header::CONTENT_TYPE], CONTENT_TYPE);
                calls.fetch_add(1, Ordering::Relaxed);
                axum::Json(serde_json::json!({"results":{"channels":[{"alternatives":[{"transcript":"from speech provider"}]}]}}))
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        state.stt = Some(
            portal_stt::SttProvider::build(
                "deepgram",
                &portal_stt::SttEnv {
                    api_key: Some("fixture".into()),
                    endpoint: Some(endpoint),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let state = Arc::new(state);
        let mut conn = state.conn().unwrap();
        let owner = insert_user(&mut conn, "pebble-voice");
        let other = insert_user(&mut conn, "pebble-stranger");
        let session = insert_session(&mut conn, owner.id, "ring");
        let recording = Bytes::from_static(AUDIO);
        for (transcript, audio) in [
            (Some("text only"), None),
            (Some("both"), Some(recording.clone())),
            (None, Some(recording.clone())),
        ] {
            let prepared = prepare(
                &state,
                owner.id,
                session.id,
                transcript.map(String::from),
                audio,
            )
            .await
            .unwrap();
            let staged = conn
                .transaction(|c| stage(&state, c, owner.id, session.id, prepared))
                .unwrap();
            if let Some(card) = staged.playback.as_ref() {
                let id = card.blob.id;
                let result = serve_media(
                    State(state.clone()),
                    CurrentUserId(other.id),
                    HeaderMap::new(),
                    Path(id),
                )
                .await;
                assert!(matches!(result, Err(AppError::NotFound(_))));
                let playable = serve_media(
                    State(state.clone()),
                    CurrentUserId(owner.id),
                    HeaderMap::new(),
                    Path(id),
                )
                .await
                .unwrap();
                assert_eq!(playable.headers()[header::CONTENT_TYPE], CONTENT_TYPE);
            }
            publish(&state, staged);
        }

        let queued = pending_inputs::table
            .filter(pending_inputs::session_id.eq(session.id))
            .select(pending_inputs::content)
            .order(pending_inputs::seq_num.asc())
            .load::<String>(&mut conn)
            .unwrap();
        let decoded: Vec<String> = queued
            .iter()
            .map(|text| serde_json::from_str(text).unwrap())
            .collect();
        assert_eq!(
            decoded,
            ["text only", "both", "from speech provider"]
                .map(|text| shared::system_reminder::VoiceSource::PebbleIndex.prompt(text))
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[test]
    fn a_redacted_transcript_or_encoded_metadata_cannot_be_recovered_from_playback() {
        let rules = crate::secrets::redaction::Redactor::build(
            7,
            vec![(
                Uuid::new_v4(),
                shared::api::SecretValue("private-phrase".into()),
                None,
            )],
        )
        .unwrap();
        assert!(can_share_recording(&rules, "ordinary note", b"recording"));
        assert!(!can_share_recording(
            &rules,
            "the password is private-phrase",
            b"recording"
        ));
        assert!(!can_share_recording(
            &rules,
            "ordinary note",
            b"metadata private-phrase"
        ));
    }

    #[test]
    fn failed_receipt_removes_staged_media() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MediaStore::new(
            tmp.path().to_owned(),
            1024,
            std::time::Duration::from_secs(60),
        )
        .unwrap();
        let id = store
            .store_bytes(
                CONTENT_TYPE,
                b"recording",
                Uuid::new_v4(),
                Some(Uuid::new_v4()),
            )
            .unwrap();
        let path = store.get(&id).unwrap().path;
        drop(StagedBlob {
            store: store.clone(),
            id,
            committed: false,
        });
        assert!(store.get(&id).is_none());
        assert!(!path.exists());
    }
}
