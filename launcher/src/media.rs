//! `agent-portal show <file>` (alias `display`): display media or a Markdown
//! document in the calling session's transcript. A thin client over the
//! backend's `POST /api/agent/sessions/{id}/media` and `/document` endpoints,
//! authenticated with the launcher's stored proxy token and attributed to the
//! session the CLI is running inside — the same identity plumbing as
//! `agent-portal message`.
//!
//! Media content type is detected from the file extension AND verified against
//! the file's magic bytes, so a misnamed file fails fast with a clear message
//! rather than rendering as a broken element in the transcript. A document
//! must be UTF-8 text; its body is sent, never printed, so it stays out of the
//! agent's context.

use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};

use shared::api::{
    ShowDocumentRequest, ShowDocumentResponse, ShowMediaResponse, MAX_SHOW_DOCUMENT_BYTES,
};
use shared::media::{
    has_adts_magic, has_flac_magic, has_gif_magic, has_jpeg_magic, has_mp3_magic, has_mp4_magic,
    has_ogg_magic, has_png_magic, has_wav_magic, has_webm_magic, has_webp_magic, looks_like_svg,
    media_kind, MediaKind, SUPPORTED_FORMATS_HINT,
};

/// Detect a supported media content type from `path`'s extension, verified
/// against `bytes`' magic. Returns the canonical content type (e.g.
/// `image/png`, `video/mp4`) or a caller-facing error message.
///
/// Pure function (no I/O) so it can be unit-tested with byte fixtures.
pub(crate) fn detect_content_type(path: &Path, bytes: &[u8]) -> Result<&'static str, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    let (content_type, magic_ok) = match ext.as_deref() {
        Some("png") => ("image/png", has_png_magic(bytes)),
        Some("jpg" | "jpeg") => ("image/jpeg", has_jpeg_magic(bytes)),
        Some("gif") => ("image/gif", has_gif_magic(bytes)),
        Some("webp") => ("image/webp", has_webp_magic(bytes)),
        Some("svg") => ("image/svg+xml", looks_like_svg(bytes)),
        Some("mp4") => ("video/mp4", has_mp4_magic(bytes)),
        Some("webm") => ("video/webm", has_webm_magic(bytes)),
        Some("weba") => ("audio/webm", has_webm_magic(bytes)),
        Some("mp3") => ("audio/mpeg", has_mp3_magic(bytes)),
        Some("wav") => ("audio/wav", has_wav_magic(bytes)),
        Some("ogg" | "oga" | "opus") => ("audio/ogg", has_ogg_magic(bytes)),
        Some("m4a") => ("audio/mp4", has_mp4_magic(bytes)),
        // `.aac` is raw ADTS, or AAC in an MP4 container under the wrong name.
        Some("aac") if has_mp4_magic(bytes) => ("audio/mp4", true),
        Some("aac") => ("audio/aac", has_adts_magic(bytes)),
        Some("flac") => ("audio/flac", has_flac_magic(bytes)),
        other => {
            let what = match other {
                Some(ext) => format!("`.{ext}` files"),
                None => "files without an extension".to_string(),
            };
            return Err(format!(
                "unsupported file type: {what} can't be shown; supported formats: \
                 {SUPPORTED_FORMATS_HINT}"
            ));
        }
    };

    if !magic_ok {
        return Err(format!(
            "file contents don't match its extension (expected {content_type}); \
             refusing to display a possibly-corrupt or misnamed file"
        ));
    }
    Ok(content_type)
}

/// Per-format byte cap. The backend is authoritative; this is a fast local
/// pre-flight.
fn cap_bytes(kind: MediaKind) -> u64 {
    let (var, default) = match kind {
        MediaKind::Image => ("PORTAL_MAX_IMAGE_MB", 10),
        // Audio shares video's on-disk store and cap. (`PORTAL_MAX_AUDIO_MB`
        // is the unrelated speech-to-text recording cap.)
        MediaKind::Video | MediaKind::Audio => ("PORTAL_MAX_VIDEO_MB", 100),
    };
    std::env::var(var)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
        * 1024
        * 1024
}

fn human_size(bytes: u64) -> String {
    shared::fmt::format_file_size(bytes)
}

/// `agent-portal show <file>` — upload and display media in this session.
/// Whether `path` names a Markdown document (`.md` / `.markdown`).
fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
}

/// Read at most `limit + 1` bytes of a regular file. The extra byte lets the
/// caller tell "at the limit" from "over it" without loading a huge file, and
/// the regular-file check keeps a FIFO or device from blocking the CLI.
fn read_bounded(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // Opening a FIFO for reading blocks until a writer appears, before the
    // regular-file check below could refuse it. O_NONBLOCK makes the open
    // return at once; it has no effect on reading a regular file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A document's text, checked before it is sent: not empty, within the size
/// limit, and UTF-8. Pure, so it is unit-testable.
fn document_text(filename: &str, bytes: Vec<u8>) -> Result<String> {
    if bytes.len() > MAX_SHOW_DOCUMENT_BYTES {
        bail!(
            "{filename} is larger than the {} KB limit for documents",
            MAX_SHOW_DOCUMENT_BYTES / 1024
        );
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow!("{filename} is not UTF-8 text, so it can't be shown as Markdown"))?;
    if text.trim().is_empty() {
        bail!("{filename} is empty");
    }
    Ok(text)
}

pub async fn show(path_str: &str, title: Option<String>, collapsed: bool) -> Result<()> {
    let path = Path::new(path_str);
    if !is_markdown(path) && (title.is_some() || collapsed) {
        bail!("--title and --collapsed apply only to Markdown documents (.md, .markdown)");
    }
    let client = reqwest::Client::new();
    let (base, token) = crate::message::api_base()?;
    let session_id = crate::message::current_session_id(&client, &base, &token)
        .await
        .context("could not determine the calling session for `agent-portal show`")?;

    if is_markdown(path) {
        return show_document(&client, &base, &token, &session_id, path, title, collapsed).await;
    }

    let (data, filename, size, kind) = upload_media(&session_id, path).await?;
    let kind_word = match kind {
        MediaKind::Image => "image",
        MediaKind::Video => "video",
        MediaKind::Audio => "audio",
    };
    println!(
        "Displayed {kind_word} {filename} ({}) in session {}.",
        human_size(size),
        data.session_name
    );
    if !data.persisted {
        println!("warning: media was shown live but not durably persisted for replay");
    }
    Ok(())
}

/// Send a Markdown file as a document card. Prints only a summary line: the
/// point of the command is that the text never passes through the agent.
async fn show_document(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    session_id: &str,
    path: &Path,
    title: Option<String>,
    collapsed: bool,
) -> Result<()> {
    let path_str = path.display().to_string();
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("document.md")
        .to_string();
    let bytes = read_bounded(path, MAX_SHOW_DOCUMENT_BYTES)
        .with_context(|| format!("could not read file `{path_str}`"))?;
    let markdown = document_text(&filename, bytes)?;
    let size = markdown.len() as u64;
    let lines = markdown.lines().count();

    let resp = client
        .post(format!("{base}/api/agent/sessions/{session_id}/document"))
        .bearer_auth(token)
        .json(&ShowDocumentRequest {
            markdown,
            file_path: Some(filename.clone()),
            title,
            collapsed,
        })
        .send()
        .await
        .context("request to backend failed")?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(crate::message::backend_http_error(status, &body));
    }
    let data: ShowDocumentResponse = resp.json().await.context("malformed response")?;
    println!(
        "Displayed document {filename} ({}, {lines} lines) in session {}.",
        human_size(size),
        data.session_name
    );
    if !data.persisted {
        println!("warning: document was shown live but not durably persisted for replay");
    }
    Ok(())
}

/// Upload a local file as media for an explicit session.
///
/// Split out of [`show`] because the Read-triggered auto-display runs inside the
/// launcher daemon, which manages many sessions at once and therefore cannot use
/// `show`'s "resolve the calling session from my own environment" step.
pub(crate) async fn upload_media(
    session_id: &str,
    path: &Path,
) -> Result<(ShowMediaResponse, String, u64, MediaKind)> {
    let path_str = path.display().to_string();
    let bytes = std::fs::read(path).with_context(|| format!("could not read file `{path_str}`"))?;
    if bytes.is_empty() {
        return Err(anyhow!("`{path_str}` is empty"));
    }

    let content_type = detect_content_type(path, &bytes).map_err(|e| anyhow!(e))?;
    let kind = media_kind(content_type)
        .with_context(|| format!("unsupported media type {content_type}"))?;

    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();

    let size = bytes.len() as u64;
    let limit = cap_bytes(kind);
    if size > limit {
        return Err(anyhow!(
            "{filename} is {} — exceeds the {} MB transport limit for {}",
            human_size(size),
            limit / (1024 * 1024),
            match kind {
                MediaKind::Image => "images",
                MediaKind::Video => "videos",
                MediaKind::Audio => "audio files",
            },
        ));
    }

    let (base, token) = crate::message::api_base()?;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/api/agent/sessions/{session_id}/media"))
        .bearer_auth(&token)
        .query(&[("filename", &filename)])
        .header(reqwest::header::CONTENT_TYPE, content_type)
        .body(bytes)
        .send()
        .await
        .context("request to backend failed")?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(crate::message::backend_http_error(status, &body));
    }

    let data: ShowMediaResponse = resp.json().await.context("malformed response")?;
    Ok((data, filename, size, kind))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn png_bytes() -> Vec<u8> {
        let mut v = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        v.extend_from_slice(&[0u8; 16]);
        v
    }

    #[test]
    fn detects_png_by_extension_and_magic() {
        assert_eq!(
            detect_content_type(Path::new("plot.png"), &png_bytes()),
            Ok("image/png")
        );
    }

    #[test]
    fn detects_jpeg_and_gif_and_webp() {
        assert_eq!(
            detect_content_type(Path::new("a.jpg"), &[0xFF, 0xD8, 0xFF, 0x00]),
            Ok("image/jpeg")
        );
        assert_eq!(
            detect_content_type(Path::new("a.jpeg"), &[0xFF, 0xD8, 0xFF, 0x00]),
            Ok("image/jpeg")
        );
        assert_eq!(
            detect_content_type(Path::new("a.gif"), b"GIF89a....."),
            Ok("image/gif")
        );
        let webp = b"RIFF\x00\x00\x00\x00WEBPVP8 ";
        assert_eq!(
            detect_content_type(Path::new("a.webp"), webp),
            Ok("image/webp")
        );
    }

    #[test]
    fn detects_svg_text() {
        let svg = br#"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg"></svg>"#;
        assert_eq!(
            detect_content_type(Path::new("d.svg"), svg),
            Ok("image/svg+xml")
        );
        let bare = b"<svg viewBox=\"0 0 10 10\"></svg>";
        assert_eq!(
            detect_content_type(Path::new("d.svg"), bare),
            Ok("image/svg+xml")
        );
    }

    #[test]
    fn detects_mp4_and_webm() {
        let mp4 = b"\x00\x00\x00\x18ftypmp42";
        assert_eq!(
            detect_content_type(Path::new("clip.mp4"), mp4),
            Ok("video/mp4")
        );
        let webm = &[0x1A, 0x45, 0xDF, 0xA3, 0x00, 0x00];
        assert_eq!(
            detect_content_type(Path::new("clip.webm"), webm),
            Ok("video/webm")
        );
    }

    #[test]
    fn detects_audio_formats() {
        let cases: &[(&str, &[u8], &str)] = &[
            ("narration.mp3", b"ID3\x04\0\0\0\0\0\0", "audio/mpeg"),
            ("frame.mp3", &[0xFF, 0xFB, 0x90, 0x00], "audio/mpeg"),
            ("tone.wav", b"RIFF\0\0\0\0WAVEfmt ", "audio/wav"),
            ("clip.ogg", b"OggS\0\x02\0\0", "audio/ogg"),
            ("voice.opus", b"OggS\0\x02\0\0", "audio/ogg"),
            ("song.m4a", b"\0\0\0\x20ftypM4A ", "audio/mp4"),
            ("song.aac", b"\0\0\0\x20ftypM4A ", "audio/mp4"),
            ("raw.aac", &[0xFF, 0xF1, 0x50, 0x80], "audio/aac"),
            ("hi.flac", b"fLaC\0\0\0\x22", "audio/flac"),
            ("speech.weba", &[0x1A, 0x45, 0xDF, 0xA3, 0, 0], "audio/webm"),
        ];
        for (name, bytes, expected) in cases {
            assert_eq!(
                detect_content_type(Path::new(name), bytes),
                Ok(*expected),
                "{name}"
            );
            assert_eq!(media_kind(expected), Some(MediaKind::Audio), "{name}");
        }
    }

    #[test]
    fn rejects_audio_extension_magic_mismatch() {
        // A WAV renamed to .mp3, and a PNG renamed to .flac.
        for (name, bytes) in [
            ("fake.mp3", &b"RIFF\0\0\0\0WAVEfmt "[..]),
            ("fake.flac", &png_bytes()[..]),
        ] {
            let err = detect_content_type(Path::new(name), bytes).unwrap_err();
            assert!(err.contains("don't match its extension"), "{name}: {err}");
        }
    }

    #[test]
    fn rejects_unsupported_extension() {
        let err = detect_content_type(Path::new("doc.pdf"), b"%PDF-1.7").unwrap_err();
        assert!(err.contains("unsupported file type"), "{err}");
        assert!(err.contains("`.pdf` files"), "{err}");
        let err = detect_content_type(Path::new("plot.riz"), b"RZFG\x01\0\0\0").unwrap_err();
        assert!(err.contains("unsupported file type"), "{err}");
    }

    #[test]
    fn rejects_no_extension() {
        let err = detect_content_type(Path::new("noext"), &png_bytes()).unwrap_err();
        assert!(err.contains("unsupported file type"), "{err}");
        assert!(err.contains("without an extension"), "{err}");
    }

    #[test]
    fn rejects_extension_magic_mismatch() {
        // .png extension but JPEG magic — a misnamed/corrupt file.
        let err = detect_content_type(Path::new("fake.png"), &[0xFF, 0xD8, 0xFF]).unwrap_err();
        assert!(err.contains("don't match its extension"), "{err}");
    }

    #[test]
    fn human_size_formats() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(1024 * 1024 + 512 * 1024), "1.5 MB");
    }

    #[test]
    fn markdown_files_are_documents() {
        assert!(is_markdown(Path::new("report.md")));
        assert!(is_markdown(Path::new("docs/PLAN.Markdown")));
        assert!(!is_markdown(Path::new("plot.png")));
        assert!(!is_markdown(Path::new("md")));
    }

    #[test]
    fn document_text_accepts_utf8_and_rejects_empty_binary_and_oversized() {
        assert_eq!(document_text("a.md", "# Hi\n".into()).unwrap(), "# Hi\n");
        let empty = document_text("a.md", b"  \n".to_vec()).unwrap_err();
        assert!(empty.to_string().contains("empty"), "{empty}");
        let binary = document_text("a.md", vec![0xff, 0xfe, 0x00]).unwrap_err();
        assert!(binary.to_string().contains("not UTF-8"), "{binary}");
        let big = document_text("a.md", vec![b'x'; MAX_SHOW_DOCUMENT_BYTES + 1]).unwrap_err();
        assert!(big.to_string().contains("limit"), "{big}");
    }

    #[test]
    fn bounded_read_stops_past_the_limit_and_refuses_non_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.md");
        std::fs::write(&file, vec![b'x'; 100]).unwrap();
        assert_eq!(read_bounded(&file, 10).unwrap().len(), 11);
        assert_eq!(read_bounded(&file, 1000).unwrap().len(), 100);
        assert!(
            read_bounded(dir.path(), 10).is_err(),
            "a directory is not a document"
        );
        #[cfg(unix)]
        {
            let fifo = dir.path().join("pipe.md");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success());
            // No writer: a blocking open would hang here forever, so this
            // returning at all is the test that the open does not block.
            assert!(read_bounded(&fifo, 10).is_err(), "a FIFO is not a document");
        }
    }
}
