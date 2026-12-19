//! Composer controls rendered alongside the textarea.

use super::{supported_reasoning_effort, InputBar, InputBarMsg};
use crate::components::VoiceInput;
use crate::utils::format_file_size;
use shared::ReasoningEffort;
use yew::prelude::*;

impl InputBar {
    /// Small NORMAL/INSERT badge shown beside the prompt when vim mode is on.
    pub(super) fn render_vim_indicator(&self) -> Html {
        if !self.vim_enabled {
            return html! {};
        }
        let mode = self.vim.borrow().mode;
        html! {
            <span
                class={mode.css_class()}
                title="Vim mode (toggle in Settings → Appearance)"
            >
                { mode.label() }
            </span>
        }
    }

    pub(super) fn render_interim_transcription(&self) -> Html {
        let Some(ref interim) = self.interim_transcription else {
            return html! {};
        };
        let current = self.get_input_text();
        let preview = if current.is_empty() {
            interim.clone()
        } else {
            format!("{} {}", current, interim)
        };
        html! { <div class="interim-transcription">{ preview }</div> }
    }

    pub(super) fn effective_reasoning_effort(
        &self,
        ctx: &Context<Self>,
    ) -> Option<ReasoningEffort> {
        supported_reasoning_effort(
            ctx.props().agent_type,
            &ctx.props().claude_effort,
            self.reasoning_effort,
        )
    }

    pub(super) fn render_reasoning_effort_select(
        &self,
        ctx: &Context<Self>,
        onchange: Callback<Event>,
    ) -> Html {
        let agent = ctx.props().agent_type;
        let claude = &ctx.props().claude_effort;
        if agent != shared::AgentType::Codex && agent != shared::AgentType::Claude {
            return Html::default();
        }
        let selected = self
            .effective_reasoning_effort(ctx)
            .map(|effort| effort.as_str())
            .unwrap_or("auto");
        // A select has no HTML value attribute. Yew inserts options in reverse
        // order, so leaving selection implicit can display XHigh even on Auto.
        // Set selected on each option, as in the model picker.
        let actual_effort = if agent == shared::AgentType::Claude {
            claude.reported_effort.as_ref().map(|effort| html! {
                <span class="reasoning-effort-reported" title="Last effort reported by Claude after model and organization limits">
                    {format!("Effort: {effort}")}
                </span>
            }).unwrap_or_default()
        } else {
            Html::default()
        };
        html! {
            <span class="reasoning-effort-control">
            { actual_effort }
            if agent == shared::AgentType::Codex || claude.control_supported {
            <select
                class="reasoning-effort-select"
                title="Reasoning effort for the next turn"
                aria-label="Reasoning effort"
                {onchange}
            >
                <option value="auto" selected={selected == "auto"}>{ "Auto" }</option>
                if agent == shared::AgentType::Codex {
                    <option value="minimal" selected={selected == "minimal"}>{ "Minimal" }</option>
                }
                <option value="low" selected={selected == "low"}>{ "Low" }</option>
                <option value="medium" selected={selected == "medium"}>{ "Medium" }</option>
                <option value="high" selected={selected == "high"}>{ "High" }</option>
                <option value="xhigh" selected={selected == "xhigh"} disabled={agent == shared::AgentType::Claude && !claude.ultrathink_available}>{ "XHigh" }</option>
            </select>
            }
            </span>
        }
    }

    /// Chips for files waiting to go out with the next Send.
    pub(super) fn render_staged_attachments(&self, ctx: &Context<Self>) -> Html {
        if self.staged_files.is_empty() {
            return html! {};
        }
        let link = ctx.link();
        html! {
            <ul class="staged-attachments" aria-label="Attachments">
                { for self.staged_files.iter().enumerate().map(|(index, file)| {
                    let name = file.name();
                    let label = format!("{} ({})", name, format_file_size(file.size() as u64));
                    html! {
                        <li class="staged-attachment" key={format!("{index}-{name}")}>
                            <span class="staged-attachment-name" title={name.clone()}>{ label }</span>
                            <button
                                type="button"
                                class="staged-attachment-remove"
                                aria-label={format!("Remove {name}")}
                                onclick={link.callback(move |_| InputBarMsg::RemoveAttachment(index))}
                            >
                                { "\u{2715}" }
                            </button>
                        </li>
                    }
                }) }
            </ul>
        }
    }

    pub(super) fn render_upload_bar(&self) -> Html {
        let Some(progress) = self.upload_progress else {
            return html! {};
        };

        let complete = progress >= 1.0;
        let file_count = self.upload_files.len();
        let header = if self.awaiting_confirm {
            "Sent. Waiting for the agent's computer to save it...".to_string()
        } else if complete {
            "Upload complete".to_string()
        } else if file_count == 1 {
            "Uploading 1 file...".to_string()
        } else {
            format!("Uploading {} files...", file_count)
        };

        let files_html = self
            .upload_files
            .iter()
            .map(|(name, size)| {
                let label = format!("{} ({})", name, format_file_size(*size));
                html! { <div class="upload-bar-file">{ label }</div> }
            })
            .collect::<Html>();

        let pct = (progress * 100.0) as u32;
        let fill_style = format!("width: {}%", pct);

        let bar_class = if self.upload_departing {
            "upload-bar departing"
        } else {
            "upload-bar"
        };

        html! {
            <div class={bar_class}>
                <div class="upload-bar-header">{ header }</div>
                { files_html }
                <div class="upload-bar-track">
                    <div class="upload-bar-fill" style={fill_style} />
                </div>
            </div>
        }
    }

    pub(super) fn render_voice_input(&self, ctx: &Context<Self>) -> Html {
        let link = ctx.link();
        let on_recording_change = link.callback(InputBarMsg::VoiceRecordingChanged);
        let on_transcription = link.callback(InputBarMsg::VoiceTranscription);
        let on_interim_transcription = link.callback(InputBarMsg::VoiceInterimTranscription);
        let on_error = link.callback(InputBarMsg::VoiceError);
        let button_ref = self.voice_button_ref.clone();
        html! {
            <VoiceInput
                {on_recording_change}
                {on_transcription}
                on_interim_transcription={Some(on_interim_transcription)}
                {on_error}
                disabled={!ctx.props().ws_connected}
                button_ref={Some(button_ref)}
                server_stt={ctx.props().stt_enabled}
                session_id={Some(ctx.props().session_id)}
            />
        }
    }

    pub(super) fn render_send_button(&self, ctx: &Context<Self>) -> Html {
        let link = ctx.link();
        let on_send = link.callback(|_| InputBarMsg::SendInput);
        let on_toggle_dropdown = link.callback(|e: MouseEvent| {
            e.stop_propagation();
            InputBarMsg::ToggleSendModeDropdown
        });
        let on_wiggum = link.callback(|_| InputBarMsg::SendWiggum);
        let on_secret_drop = link.callback(|_| InputBarMsg::SendSecretDrop);

        let file_input_ref = self.file_input_ref.clone();
        let on_attach_dropdown = Callback::from(move |_: MouseEvent| {
            if let Some(input) = file_input_ref.cast::<web_sys::HtmlInputElement>() {
                input.click();
            }
        });
        let on_file_change = link.callback(|e: Event| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            if let Some(files) = input.files() {
                if files.length() > 0 {
                    let mut file_list = Vec::new();
                    for i in 0..files.length() {
                        if let Some(file) = files.get(i) {
                            file_list.push(file);
                        }
                    }
                    input.set_value("");
                    if !file_list.is_empty() {
                        return InputBarMsg::FilesSelected(file_list);
                    }
                }
            }
            InputBarMsg::FileUploadError("No files selected".into())
        });

        let dropdown_class = if self.send_mode_dropdown_open {
            "send-mode-dropdown open"
        } else {
            "send-mode-dropdown"
        };

        let is_uploading = self.upload_progress.is_some_and(|p| p < 1.0) || self.awaiting_confirm;
        let ws_connected = ctx.props().ws_connected;

        html! {
            <div class="send-button-container">
                <input
                    ref={self.file_input_ref.clone()}
                    type="file"
                    multiple=true
                    class="hidden-file-input"
                    onchange={on_file_change}
                />
                <button
                    type="submit"
                    class="send-button"
                    disabled={is_uploading || !ws_connected}
                    title={if ws_connected { "" } else { "Waiting for the server connection" }}
                    onclick={on_send}
                >
                    { "Send" }
                </button>
                <button
                    type="button"
                    class="send-mode-toggle"
                    disabled={is_uploading || !ws_connected}
                    onclick={on_toggle_dropdown}
                >
                    { "\u{25bc}" }
                </button>
                <div class={dropdown_class}>
                    <button
                        type="button"
                        class="dropdown-option selected"
                        onclick={link.callback(|_| InputBarMsg::CloseSendModeDropdown)}
                    >
                        { "Send" }
                        <span class="option-hint">{ "Normal message" }</span>
                    </button>
                    <button
                        type="button"
                        class="dropdown-option wiggum"
                        onclick={on_wiggum}
                    >
                        <span class="wiggum-label">
                            <img src="wiggum.png" alt="" class="wiggum-icon" />
                            { "Wiggum" }
                        </span>
                        <span class="option-hint">{ "Loop until DONE" }</span>
                    </button>
                    <button
                        type="button"
                        class="dropdown-option"
                        disabled={self.queue_pending.is_some() || is_uploading}
                        onclick={link.callback(|_| InputBarMsg::QueueInput)}
                    >
                        { "Send to queue" }
                        <span class="option-hint">{ "Save for later in the work queue" }</span>
                    </button>
                    <button
                        type="button"
                        class="dropdown-option attachment"
                        disabled={!ws_connected}
                        title={if ws_connected { "" } else { "File uploads need the live connection" }}
                        onclick={on_attach_dropdown}
                    >
                        { "Attach files" }
                        <span class="option-hint">{ "Add files to this message" }</span>
                    </button>
                    <button
                        type="button"
                        class="dropdown-option secret-drop"
                        onclick={on_secret_drop}
                    >
                        { "Send as secret file" }
                        <span class="option-hint">{ "Ctrl+Shift+Enter · not stored in chat" }</span>
                    </button>
                </div>
            </div>
        }
    }
}
