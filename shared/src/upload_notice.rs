use crate::fmt::format_file_size;

/// The fixed header line of the agent-facing notice. The wire format is
/// `[user text\n\n]HEADER\n- <name> (<size>)[ saved as <stored>]…`, one file
/// per line.
pub const UPLOAD_NOTICE_HEADER: &str =
    "I've uploaded the following files to your working directory:";

/// Joins a file's original name to the name it was stored under.
pub const SAVED_AS: &str = " saved as ";

/// One uploaded file as the notice reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct UploadedFile {
    /// The name the user picked.
    pub name: String,
    pub size: u64,
    /// The workspace file name, when it differs from `name`.
    pub stored_as: Option<String>,
}

impl UploadedFile {
    pub fn new(name: impl Into<String>, size: u64) -> Self {
        Self {
            name: name.into(),
            size,
            stored_as: None,
        }
    }
}

/// The workspace name for attachment `index` of the work-queue item
/// `item_id`. Every queued item gets its own files, so a later upload with
/// the same name can't replace what an earlier item refers to, and a retry
/// of the same item rewrites the same files.
pub fn queued_upload_name(name: &str, item_id: uuid::Uuid, index: usize) -> String {
    let token = &item_id.simple().to_string()[..12];
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}.{token}-{index}.{ext}"),
        _ => format!("{name}.{token}-{index}"),
    }
}

/// Compose the combined user-text + file-list message the upload pipeline
/// sends to the agent after the last chunk lands.
pub fn build_upload_message(user_input: &str, files: &[UploadedFile]) -> String {
    let file_list: Vec<String> = files
        .iter()
        .map(|file| {
            let line = format!("- {} ({})", file.name, format_file_size(file.size));
            match &file.stored_as {
                Some(stored) => format!("{line}{SAVED_AS}{stored}"),
                None => line,
            }
        })
        .collect();
    let list = file_list.join("\n");
    if user_input.is_empty() {
        format!("{UPLOAD_NOTICE_HEADER}\n{list}")
    } else {
        format!("{user_input}\n\n{UPLOAD_NOTICE_HEADER}\n{list}")
    }
}
