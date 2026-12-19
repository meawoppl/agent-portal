//! Upload prompts and secret drops held until the host commits the files.

use super::*;

/// How long to wait for the agent host to confirm an upload before giving up
/// on the message. The file is relayed browser → backend → host after the
/// browser has finished sending, so a fixed wait dropped large files that
/// were still arriving. Allow 45 s plus 32 KiB/s, capped at 15 minutes.
pub(super) fn upload_commit_timeout_ms(total_bytes: u64) -> u32 {
    const BASE_MS: u64 = 45_000;
    const MIN_BYTES_PER_SEC: u64 = 32 * 1024;
    const MAX_MS: u64 = 15 * 60 * 1000;
    let transfer_ms = total_bytes.saturating_mul(1000) / MIN_BYTES_PER_SEC;
    BASE_MS.saturating_add(transfer_ms).min(MAX_MS) as u32
}

impl SessionView {
    /// InputBar handed over the composed upload prompt: consume any commit
    /// results that raced ahead of the handoff, then either dispatch
    /// immediately, fail loudly, or hold for the outstanding ids (#939).
    pub(super) fn handle_upload_prompt(
        &mut self,
        ctx: &Context<Self>,
        prompt: UploadPrompt,
    ) -> bool {
        let UploadPrompt {
            content,
            upload_ids,
            reasoning_effort,
            total_bytes,
            destination,
        } = prompt;
        let mut remaining: std::collections::HashSet<String> = upload_ids.into_iter().collect();
        let mut early_failure: Option<String> = None;
        remaining.retain(|id| match self.early_upload_results.remove(id) {
            Some(fields) if fields.success => false,
            Some(fields) => {
                early_failure = Some(fields.error.unwrap_or_else(|| "upload failed".to_string()));
                true
            }
            None => true,
        });
        self.early_upload_results.clear();

        if let Some(err) = early_failure {
            self.push_upload_error(&err);
            return true;
        }
        if remaining.is_empty() {
            self.release_upload(content, reasoning_effort, destination);
            return true;
        }

        let link = ctx.link().clone();
        let timeout = Timeout::new(upload_commit_timeout_ms(total_bytes), move || {
            link.send_message(SessionViewMsg::UploadCommitTimeout);
        });
        self.pending_upload_prompt = Some(PendingUploadPrompt {
            remaining,
            content,
            reasoning_effort,
            destination,
            _timeout: timeout,
        });
        false
    }

    /// Every file of an upload is on the agent host: send its prompt, or hand
    /// it back to the bar to add to the work queue.
    pub(super) fn release_upload(
        &mut self,
        content: String,
        reasoning_effort: Option<ReasoningEffort>,
        destination: UploadDestination,
    ) {
        match destination {
            UploadDestination::Send => {
                self.dispatch_agent_input(
                    serde_json::Value::String(content),
                    None,
                    reasoning_effort,
                );
                self.notify_input_bar(InputBarInbound::UploadConfirmed);
            }
            UploadDestination::WorkQueue { item_id } => {
                self.notify_input_bar(InputBarInbound::QueueUpload { content, item_id });
            }
        }
    }

    /// A `FileUploadResult` arrived from the proxy (or was synthesized by
    /// the backend). Resolve the held prompt, or stash the result if the
    /// prompt handoff hasn't happened yet.
    pub(super) fn handle_upload_result(&mut self, fields: shared::FileUploadResultFields) -> bool {
        if self
            .pending_secret_drop
            .as_ref()
            .is_some_and(|pending| pending.upload_id == fields.upload_id)
        {
            let Some(pending) = self.pending_secret_drop.take() else {
                return false;
            };
            if fields.success {
                if let Some(path) = fields.path {
                    let message = shared::PortalMessage::with_content(vec![
                        shared::PortalContent::SecretDrop {
                            path,
                            file_size: pending.file_size,
                        },
                    ]);
                    self.dispatch_agent_input(message.to_json(), None, pending.reasoning_effort);
                    self.notify_input_bar(InputBarInbound::UploadConfirmed);
                } else {
                    self.push_upload_error("secret-drop result did not include a path");
                }
            } else {
                self.push_upload_error(
                    &fields
                        .error
                        .unwrap_or_else(|| "secret upload failed".to_string()),
                );
            }
            return true;
        }
        if let Some(ref mut pending) = self.pending_upload_prompt {
            if pending.remaining.contains(&fields.upload_id) {
                if fields.success {
                    pending.remaining.remove(&fields.upload_id);
                    if pending.remaining.is_empty() {
                        if let Some(done) = self.pending_upload_prompt.take() {
                            self.release_upload(
                                done.content,
                                done.reasoning_effort,
                                done.destination,
                            );
                        }
                    }
                } else {
                    self.pending_upload_prompt = None;
                    let err = fields.error.unwrap_or_else(|| "upload failed".to_string());
                    self.push_upload_error(&err);
                }
                return true;
            }
        }
        // Pre-handoff (or unrelated) result: stash for handle_upload_prompt.
        if self.early_upload_results.len() < 64 {
            self.early_upload_results
                .insert(fields.upload_id.clone(), fields);
        }
        false
    }

    pub(super) fn handle_secret_drop(
        &mut self,
        ctx: &Context<Self>,
        upload_id: String,
        file_size: u64,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> bool {
        let link = ctx.link().clone();
        let timeout = Timeout::new(45_000, move || {
            link.send_message(SessionViewMsg::UploadCommitTimeout);
        });
        self.pending_secret_drop = Some(PendingSecretDrop {
            upload_id: upload_id.clone(),
            file_size,
            reasoning_effort,
            _timeout: timeout,
        });
        if let Some(fields) = self.early_upload_results.remove(&upload_id) {
            return self.handle_upload_result(fields);
        }
        false
    }

    /// Surface a terminal upload failure in the transcript. The prompt
    /// referencing the file is deliberately NOT sent — the agent must never
    /// be told about a file that isn't fully on disk.
    pub(super) fn push_upload_error(&mut self, err: &str) {
        self.messages.edit().push(RenderedMessage::local(
            shared::LocalFrame::error(format!(
                "File upload failed: {err}. Your message was not sent; it is back in the message box."
            )),
            None,
        ));
        self.notify_input_bar(InputBarInbound::UploadFailed);
    }
}

#[cfg(test)]
mod upload_timeout_tests {
    use super::upload_commit_timeout_ms;

    #[test]
    fn small_uploads_keep_the_base_wait() {
        assert_eq!(upload_commit_timeout_ms(0), 45_000);
        assert_eq!(upload_commit_timeout_ms(32 * 1024), 46_000);
    }

    #[test]
    fn large_uploads_get_time_to_arrive() {
        // The 9.7 MB spreadsheet that timed out at 45 s gets over five minutes.
        assert!(upload_commit_timeout_ms(9_739_727) > 5 * 60 * 1000);
    }

    #[test]
    fn the_wait_is_capped() {
        assert_eq!(upload_commit_timeout_ms(u64::MAX), 15 * 60 * 1000);
    }
}
