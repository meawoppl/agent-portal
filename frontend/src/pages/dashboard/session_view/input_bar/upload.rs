//! Secret-file and attachment upload dispatch.

use super::{InputBar, InputBarMsg, UploadDestination, UploadPrompt};
use crate::components::{build_upload_message, queued_upload_name, UploadedFile};
use futures_util::future::{select, Either};
use gloo::timers::future::TimeoutFuture;
use shared::{protocol::UPLOAD_CHUNK_SIZE, ClientToServer};
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use yew::Context;

impl InputBar {
    /// Drive the chunk-upload pipeline. Reads the current textarea as
    /// optional accompanying text, clears it, then spawns an async task
    /// that emits `FileUploadStart` / `FileUploadChunk` frames per file
    /// via `on_send_frame` and a final `ClaudeInput` carrying the combined
    /// message text.
    pub(super) fn start_secret_drop(&mut self, ctx: &Context<Self>) {
        self.send_mode_dropdown_open = false;
        let content = self.get_input_text();
        if content.is_empty() || self.refuse_upload(ctx) {
            return;
        }
        if content.len() as u64 > shared::protocol::MAX_SECRET_DROP_BYTES {
            ctx.link()
                .send_message(InputBarMsg::FileUploadError(format!(
                    "Secret file is too large (limit {} KiB)",
                    shared::protocol::MAX_SECRET_DROP_BYTES / 1024
                )));
            return;
        }

        self.upload_dismiss_timer = None;
        self.upload_departing = false;
        self.in_flight = Some((content.clone(), Vec::new()));
        let bytes = content.into_bytes();
        self.set_input_text("");
        self.input_text.clear();
        self.pending_suggestion = None;
        self.upload_progress = Some(0.0);
        self.upload_files = vec![("secret file".to_string(), bytes.len() as u64)];

        let upload_id = Uuid::new_v4().to_string();
        let total_size = bytes.len() as u64;
        let total_chunks = bytes.len().div_ceil(UPLOAD_CHUNK_SIZE).max(1) as u32;
        ctx.props()
            .on_send_frame
            .emit(ClientToServer::FileUploadStart(
                shared::FileUploadStartFields {
                    sha256: None,
                    upload_id: upload_id.clone(),
                    filename: "portal-secret".to_string(),
                    content_type: "application/octet-stream".to_string(),
                    total_chunks,
                    total_size,
                    disposition: shared::FileUploadDisposition::SecretDrop,
                },
            ));
        for i in 0..total_chunks {
            let start = i as usize * UPLOAD_CHUNK_SIZE;
            let end = ((i as usize + 1) * UPLOAD_CHUNK_SIZE).min(bytes.len());
            let encoded = base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                &bytes[start..end],
            );
            ctx.props()
                .on_send_frame
                .emit(ClientToServer::FileUploadChunk(
                    shared::FileUploadChunkFields {
                        upload_id: upload_id.clone(),
                        chunk_index: i,
                        data: encoded,
                    },
                ));
        }
        // Queue the waiting state before handing off, so a confirmation
        // that arrives straight away is not overwritten by it.
        ctx.link()
            .send_message(InputBarMsg::FileUploaded("secret file".to_string()));
        ctx.props().on_secret_drop.emit((
            upload_id,
            total_size,
            self.effective_reasoning_effort(ctx),
        ));
    }

    pub(super) fn start_upload(
        &mut self,
        ctx: &Context<Self>,
        files: Vec<web_sys::File>,
        destination: UploadDestination,
    ) {
        self.send_mode_dropdown_open = false;
        self.drag_hover = false;
        if let Some(empty) = files.iter().find(|f| f.size() == 0.0) {
            self.queue_notice = Some((
                true,
                format!(
                    "{} is empty. Try pasting or attaching it again.",
                    empty.name()
                ),
            ));
            self.staged_files
                .extend(files.into_iter().filter(|file| file.size() > 0.0));
            return;
        }
        self.queue_notice = None;
        self.in_flight = Some((self.get_input_text().trim().to_string(), files.clone()));
        self.upload_dismiss_timer = None;
        self.upload_departing = false;
        self.upload_progress = Some(0.0);
        self.upload_files = files.iter().map(|f| (f.name(), f.size() as u64)).collect();

        let user_input = self.get_input_text().trim().to_string();
        self.set_input_text("");
        self.input_text.clear();
        self.pending_suggestion = None;
        if !user_input.is_empty() {
            self.command_history.push(user_input.clone());
        }

        let link = ctx.link().clone();
        let on_send_frame = ctx.props().on_send_frame.clone();
        let on_upload_prompt = ctx.props().on_upload_prompt.clone();
        let reasoning_effort = self.effective_reasoning_effort(ctx);

        spawn_local(async move {
            let mut uploaded_files: Vec<UploadedFile> = Vec::new();
            let mut upload_ids: Vec<String> = Vec::new();
            let total_files = files.len();

            for (file_idx, file) in files.iter().enumerate() {
                let file_name = file.name();
                let content_type = file.type_();

                // The host commit timer starts after the browser hands off the
                // prompt. Bound the local read as well (e.g. cloud-backed files).
                let read = wasm_bindgen_futures::JsFuture::from(file.array_buffer());
                let array_buffer = match select(read, TimeoutFuture::new(60_000)).await {
                    Either::Left((Ok(buf), _)) => buf,
                    Either::Left((Err(_), _)) | Either::Right(_) => {
                        link.send_message(InputBarMsg::FileUploadError(format!(
                            "Could not read {file_name}. Check that the file is available locally and retry."
                        )));
                        return;
                    }
                };
                let uint8_array = js_sys::Uint8Array::new(&array_buffer);
                let bytes = uint8_array.to_vec();
                // `File::size()` was non-zero above, but the read can still
                // come back empty if the browser revoked the file meanwhile.
                if bytes.is_empty() {
                    link.send_message(InputBarMsg::FileUploadError(format!(
                        "{file_name} could not be read. Try pasting or attaching it again"
                    )));
                    return;
                }
                // Declare what was actually read, not `File::size()`, so the
                // receiver's completeness check compares like with like.
                let file_size = bytes.len() as u64;

                let total_chunks = bytes.len().div_ceil(UPLOAD_CHUNK_SIZE).max(1) as u32;
                let upload_id = Uuid::new_v4().to_string();

                let stored_as = match destination {
                    UploadDestination::Send => None,
                    UploadDestination::WorkQueue { item_id } => {
                        Some(queued_upload_name(&file_name, item_id, file_idx))
                    }
                };

                let ct = if content_type.is_empty() {
                    "application/octet-stream".to_string()
                } else {
                    content_type
                };

                on_send_frame.emit(ClientToServer::FileUploadStart(
                    shared::FileUploadStartFields {
                        sha256: None,
                        upload_id: upload_id.clone(),
                        filename: stored_as.clone().unwrap_or_else(|| file_name.clone()),
                        content_type: ct,
                        total_chunks,
                        total_size: file_size,
                        disposition: shared::FileUploadDisposition::Workspace,
                    },
                ));

                for i in 0..total_chunks {
                    let start = i as usize * UPLOAD_CHUNK_SIZE;
                    let end = ((i as usize + 1) * UPLOAD_CHUNK_SIZE).min(bytes.len());
                    let chunk = &bytes[start..end];
                    let encoded =
                        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, chunk);

                    on_send_frame.emit(ClientToServer::FileUploadChunk(
                        shared::FileUploadChunkFields {
                            upload_id: upload_id.clone(),
                            chunk_index: i,
                            data: encoded,
                        },
                    ));
                }

                uploaded_files.push(UploadedFile {
                    name: file_name,
                    size: file_size,
                    stored_as,
                });
                upload_ids.push(upload_id);

                let overall_progress = (file_idx + 1) as f32 / total_files as f32;
                link.send_message(InputBarMsg::FileUploadProgress(overall_progress));
            }

            // Hand the composed prompt to the parent instead of sending it:
            // the parent dispatches it only once every upload above has
            // committed on the proxy host (#939 phase 4).
            let combined = build_upload_message(&user_input, &uploaded_files);
            let total_bytes = uploaded_files.iter().map(|file| file.size).sum();
            // Queue the waiting state before handing off, so a confirmation
            // that arrives straight away is not overwritten by it.
            link.send_message(InputBarMsg::FileUploaded(
                uploaded_files
                    .iter()
                    .map(|file| file.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ));
            on_upload_prompt.emit(UploadPrompt {
                content: combined,
                upload_ids,
                reasoning_effort,
                total_bytes,
                destination,
            });
        });
    }
}
