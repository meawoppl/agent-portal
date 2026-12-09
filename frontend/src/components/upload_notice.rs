//! The upload-notice message, built and parsed under one roof.
//!
//! When files are uploaded, the input bar composes an agent-facing sentence
//! ("I've uploaded the following files to your working directory: …") because
//! the agent genuinely needs to be told — the files just appeared on disk.
//! But the transcript used to render that machine boilerplate as if the user
//! typed it, most gratingly on agents with no inline media preview (muse).
//!
//! [`build_upload_message`] composes the wire text; [`split_upload_notice`]
//! recovers its structure so the transcript renders the user's own words plus
//! compact attachment chips instead of the prose. They live in one module with
//! a round-trip test so the builder and parser cannot drift.

use crate::utils;
use shared::fmt::format_file_size;

/// The fixed header line of the agent-facing notice. The wire format is
/// `[user text\n\n]HEADER\n- <name> (<size>)[ saved as <stored>]…`, one file
/// per line.
const UPLOAD_NOTICE_HEADER: &str = "I've uploaded the following files to your working directory:";

/// Joins a file's original name to the name it was stored under.
const SAVED_AS: &str = " saved as ";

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

/// The image media type for an uploaded file's name, when the transcript can
/// preview it inline. By extension only: the notice carries just a name and a
/// size, and a wrong guess degrades to the plain chip when the pull fails.
pub fn uploaded_image_media_type(name: &str) -> Option<&'static str> {
    let (_, ext) = name.rsplit_once('.')?;
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// A parsed upload notice: what the user actually said, and the attachments.
pub struct UploadNotice<'a> {
    /// The user's own words, if they sent any alongside the upload.
    pub user_text: Option<&'a str>,
    /// The attachments in upload order.
    pub files: Vec<NoticeFile<'a>>,
}

/// One attachment parsed from a notice.
#[derive(Debug, PartialEq)]
pub struct NoticeFile<'a> {
    /// The name the user picked, shown on the chip.
    pub name: &'a str,
    /// Human-readable size.
    pub size: &'a str,
    /// The file's name in the workspace.
    pub path: &'a str,
}

/// Recognize a [`build_upload_message`] product and recover its parts.
///
/// Deliberately strict: the header must open the text or follow the exact
/// `\n\n` separator, and every subsequent line must parse as a `- name (size)`
/// row — anything else returns `None` and renders as ordinary prose, so a
/// user who merely *mentions* the header sentence never gets their message
/// rewritten into chips.
pub fn split_upload_notice(text: &str) -> Option<UploadNotice<'_>> {
    let separator = format!("\n\n{UPLOAD_NOTICE_HEADER}");
    let (user_text, list) = if let Some(rest) = text.strip_prefix(UPLOAD_NOTICE_HEADER) {
        (None, rest)
    } else {
        let at = text.find(&separator)?;
        let rest = &text[at + separator.len()..];
        (Some(&text[..at]), rest)
    };

    let mut files = Vec::new();
    for line in list.lines() {
        if line.is_empty() {
            continue;
        }
        let entry = line.strip_prefix("- ")?;
        // The stored name is generated and never ends in `)`, so a user's
        // file name that merely contains the separator still parses whole.
        let (entry, stored) = match entry.rfind(SAVED_AS) {
            Some(at) if entry[..at].ends_with(')') && !entry.ends_with(')') => {
                (&entry[..at], Some(&entry[at + SAVED_AS.len()..]))
            }
            _ => (entry, None),
        };
        let open = entry.rfind(" (")?;
        let size = entry[open + 2..].strip_suffix(')')?;
        let name = &entry[..open];
        files.push(NoticeFile {
            name,
            size,
            path: stored.unwrap_or(name),
        });
    }
    if files.is_empty() {
        return None;
    }
    Some(UploadNotice {
        user_text: user_text.filter(|t| utils::is_non_blank(t)),
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_with_user_text_prepends_text_and_blank_line() {
        let files = vec![UploadedFile::new("a.txt", 100)];
        let out = build_upload_message("hello", &files);
        assert_eq!(
            out,
            "hello\n\nI've uploaded the following files to your working directory:\n- a.txt (100 B)"
        );
    }

    #[test]
    fn build_without_user_text_omits_blank_line_and_header() {
        let files = vec![UploadedFile::new("a.txt", 100)];
        let out = build_upload_message("", &files);
        assert_eq!(
            out,
            "I've uploaded the following files to your working directory:\n- a.txt (100 B)"
        );
    }

    #[test]
    fn image_uploads_are_recognised_by_extension_case_insensitively() {
        for (name, expected) in [
            ("portal_pasted_image_260909_093931.png", Some("image/png")),
            ("photo.JPG", Some("image/jpeg")),
            ("photo.jpeg", Some("image/jpeg")),
            ("anim.gif", Some("image/gif")),
            ("shot.WebP", Some("image/webp")),
            ("notes.txt", None),
            ("archive.png.zip", None),
            ("noextension", None),
            ("diagram.svg", None),
        ] {
            assert_eq!(uploaded_image_media_type(name), expected, "{name}");
        }
    }

    #[test]
    fn build_lists_one_file_per_line_in_input_order() {
        let files = vec![
            UploadedFile::new("first.png", 1024),
            UploadedFile::new("second.jpg", 2 * 1024 * 1024),
            UploadedFile::new("third.txt", 42),
        ];
        let out = build_upload_message("ship it", &files);
        let expected = "ship it\n\nI've uploaded the following files to your working directory:\n- first.png (1.0 KB)\n- second.jpg (2.0 MB)\n- third.txt (42 B)";
        assert_eq!(out, expected);
    }

    #[test]
    fn build_with_empty_file_list_still_renders_header() {
        // Defensive: the upload pipeline always supplies at least one file,
        // and the parser refuses a file-less notice (renders as prose).
        let out = build_upload_message("", &[]);
        assert_eq!(
            out,
            "I've uploaded the following files to your working directory:\n"
        );
        assert!(split_upload_notice(&out).is_none());
    }

    /// The invariant this module exists for: anything the builder emits, the
    /// parser recovers — names, sizes, order, and the user's own words.
    #[test]
    fn parser_round_trips_the_builder() {
        let item = uuid::Uuid::from_u128(0x3f2a_1c9e_0b4d_7788_99aa_bbcc_ddee_ff00);
        let files = vec![
            UploadedFile::new("portal_pasted_image_260909_093931.png", 34_406),
            UploadedFile::new("notes (final).txt", 42),
            UploadedFile {
                stored_as: Some(queued_upload_name("plot.png", item, 2)),
                ..UploadedFile::new("plot.png", 2048)
            },
            UploadedFile::new("odd (1) saved as x (2).txt", 1),
        ];
        for user_text in ["", "look at this"] {
            let wire = build_upload_message(user_text, &files);
            let notice = split_upload_notice(&wire).expect("builder output must parse");
            assert_eq!(
                notice.user_text,
                (!user_text.is_empty()).then_some(user_text)
            );
            let file = |name, size, path| NoticeFile { name, size, path };
            assert_eq!(
                notice.files,
                vec![
                    file(
                        "portal_pasted_image_260909_093931.png",
                        "33.6 KB",
                        "portal_pasted_image_260909_093931.png"
                    ),
                    file("notes (final).txt", "42 B", "notes (final).txt"),
                    file("plot.png", "2.0 KB", "plot.3f2a1c9e0b4d-2.png"),
                    file(
                        "odd (1) saved as x (2).txt",
                        "1 B",
                        "odd (1) saved as x (2).txt"
                    ),
                ]
            );
        }
    }

    #[test]
    fn queued_names_are_unique_per_item_and_attachment() {
        let first = uuid::Uuid::from_u128(1 << 100);
        let second = uuid::Uuid::from_u128(2 << 100);
        assert_eq!(
            queued_upload_name("plot.png", first, 0),
            queued_upload_name("plot.png", first, 0),
            "a retry of the same item writes the same file"
        );
        assert_ne!(
            queued_upload_name("plot.png", first, 0),
            queued_upload_name("plot.png", second, 0)
        );
        assert_ne!(
            queued_upload_name("plot.png", first, 0),
            queued_upload_name("plot.png", first, 1)
        );
        assert!(queued_upload_name("plot.png", first, 0).ends_with("-0.png"));
        assert!(queued_upload_name("Makefile", first, 0).starts_with("Makefile."));
        assert!(queued_upload_name(".env", first, 0).starts_with(".env."));
    }

    #[test]
    fn prose_that_mentions_the_header_stays_prose() {
        assert!(split_upload_notice("what does \"I've uploaded the following files to your working directory:\" mean?\nnothing follows").is_none());
        assert!(split_upload_notice("plain message").is_none());
        // Header present but a malformed list row: prose, not chips.
        assert!(split_upload_notice(
            "I've uploaded the following files to your working directory:\nnot a list row"
        )
        .is_none());
    }
}
