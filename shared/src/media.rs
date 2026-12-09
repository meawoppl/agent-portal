//! Shared media-type policy for `agent-portal show <file>`.
//!
//! The CLI detects a file's content type (by extension + magic bytes) and the
//! backend validates the declared `Content-Type`. Both agree on the supported
//! set and the image/video split through this one module, so the allow-list
//! never drifts between the two sides.

/// Kind of supported transcript media. Drives storage and rendering without
/// making callers infer behavior from a MIME string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Audio,
}

/// Supported image content types (stored in the in-memory image store).
pub const SUPPORTED_IMAGE_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/svg+xml",
];

/// Supported video content types (stored on disk, served with Range support).
pub const SUPPORTED_VIDEO_TYPES: &[&str] = &["video/mp4", "video/webm"];

/// Supported audio content types (stored on disk and served with Range
/// support, like video).
pub const SUPPORTED_AUDIO_TYPES: &[&str] = &[
    "audio/mpeg",
    "audio/wav",
    "audio/ogg",
    "audio/mp4",
    "audio/aac",
    "audio/flac",
    "audio/webm",
];

/// Legacy content type for archived/transcript rows produced before the portal
/// stopped hosting local portable-figure runtimes. Kept for inert serving and
/// deserializing old messages; new uploads no longer accept it.
pub const PORTABLE_FIGURE_TYPE: &str = "application/vnd.rizzma.figure";

/// Classify a supported content type, or return `None`.
#[must_use]
pub fn media_kind(content_type: &str) -> Option<MediaKind> {
    let ct = content_type.trim();
    if SUPPORTED_IMAGE_TYPES.contains(&ct) {
        Some(MediaKind::Image)
    } else if SUPPORTED_VIDEO_TYPES.contains(&ct) {
        Some(MediaKind::Video)
    } else if SUPPORTED_AUDIO_TYPES.contains(&ct) {
        Some(MediaKind::Audio)
    } else {
        None
    }
}

/// Human-readable list of supported formats, for CLI/backend error messages.
pub const SUPPORTED_FORMATS_HINT: &str =
    "png, jpg, jpeg, gif, webp, svg (images); mp4, webm (video); \
     mp3, wav, ogg, opus, m4a, aac, flac, weba (audio); md, markdown (documents)";

// --- Format probes ---
//
// Shape checks for the supported formats, used two ways: the CLI verifies a
// file's bytes against its extension before upload, and the archive read path
// recovers a content type when a blob's sidecar is missing. Both live here so
// the two can't drift (see the module docs).

#[must_use]
pub fn has_png_magic(b: &[u8]) -> bool {
    b.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
}

#[must_use]
pub fn has_jpeg_magic(b: &[u8]) -> bool {
    b.starts_with(&[0xFF, 0xD8, 0xFF])
}

#[must_use]
pub fn has_gif_magic(b: &[u8]) -> bool {
    b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a")
}

#[must_use]
pub fn has_webp_magic(b: &[u8]) -> bool {
    b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP"
}

#[must_use]
pub fn has_mp4_magic(b: &[u8]) -> bool {
    // ISO Base Media: an `ftyp` box at offset 4.
    b.len() >= 12 && &b[4..8] == b"ftyp"
}

/// An ISO Base Media file whose major brand marks it as audio-only (`M4A `,
/// `M4B `, `M4P `). Those are what `.m4a`/`.aac` files from encoders carry;
/// other brands (`isom`, `mp42`, …) are left to the video path.
#[must_use]
pub fn has_m4a_magic(b: &[u8]) -> bool {
    has_mp4_magic(b) && matches!(&b[8..12], b"M4A " | b"M4B " | b"M4P ")
}

/// MP3: an `ID3` tag, or a bare MPEG audio frame sync (11 set bits) with a
/// valid layer.
#[must_use]
pub fn has_mp3_magic(b: &[u8]) -> bool {
    b.starts_with(b"ID3")
        || (b.len() >= 2 && b[0] == 0xFF && b[1] & 0xE0 == 0xE0 && b[1] & 0x06 != 0)
}

/// Raw ADTS AAC: frame sync with layer bits `00`.
#[must_use]
pub fn has_adts_magic(b: &[u8]) -> bool {
    b.len() >= 2 && b[0] == 0xFF && b[1] & 0xF6 == 0xF0
}

#[must_use]
pub fn has_wav_magic(b: &[u8]) -> bool {
    b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WAVE"
}

/// Ogg container (Vorbis or Opus).
#[must_use]
pub fn has_ogg_magic(b: &[u8]) -> bool {
    b.starts_with(b"OggS")
}

#[must_use]
pub fn has_flac_magic(b: &[u8]) -> bool {
    b.starts_with(b"fLaC")
}

#[must_use]
pub fn has_webm_magic(b: &[u8]) -> bool {
    // EBML header (Matroska/WebM).
    b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3])
}

/// SVG is XML text, so there's no single magic number. Skip a UTF-8 BOM and
/// leading whitespace, then look for an `<svg` (or `<?xml` prolog) near the
/// start.
#[must_use]
pub fn looks_like_svg(b: &[u8]) -> bool {
    let b = b.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(b);
    let head = &b[..b.len().min(1024)];
    let text = String::from_utf8_lossy(head).to_ascii_lowercase();
    let trimmed = text.trim_start();
    trimmed.starts_with("<svg") || trimmed.starts_with("<?xml") || text.contains("<svg")
}

/// Recover a supported content type from bytes alone, with no filename to go on.
///
/// For serving stored blobs whose declared type went missing. Guessing beats
/// `application/octet-stream` there because of an asymmetry in how browsers
/// treat it: they content-sniff raster formats and render them anyway, but they
/// **never** sniff SVG. So an octet-stream fallback silently breaks only SVG
/// while PNG/JPEG keep working — a bug shaped to hide from casual testing.
///
/// Binary magics are checked first since they're unambiguous; the SVG text
/// heuristic goes last because it's the loosest. Returns `None` for anything
/// outside the supported set, leaving the caller to pick a fallback — never
/// invent a type for bytes we don't recognize.
#[must_use]
pub fn sniff_content_type(bytes: &[u8]) -> Option<&'static str> {
    if has_png_magic(bytes) {
        Some("image/png")
    } else if has_jpeg_magic(bytes) {
        Some("image/jpeg")
    } else if has_gif_magic(bytes) {
        Some("image/gif")
    } else if has_webp_magic(bytes) {
        Some("image/webp")
    } else if has_m4a_magic(bytes) {
        Some("audio/mp4")
    } else if has_mp4_magic(bytes) {
        Some("video/mp4")
    } else if has_webm_magic(bytes) {
        Some("video/webm")
    } else if has_wav_magic(bytes) {
        Some("audio/wav")
    } else if has_ogg_magic(bytes) {
        Some("audio/ogg")
    } else if has_flac_magic(bytes) {
        Some("audio/flac")
    } else if has_mp3_magic(bytes) {
        Some("audio/mpeg")
    } else if has_adts_magic(bytes) {
        Some("audio/aac")
    } else if looks_like_svg(bytes) {
        Some("image/svg+xml")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_supported_types() {
        assert_eq!(media_kind("image/png"), Some(MediaKind::Image));
        assert_eq!(media_kind("image/svg+xml"), Some(MediaKind::Image));
        assert_eq!(media_kind("video/mp4"), Some(MediaKind::Video));
        assert_eq!(media_kind("video/webm"), Some(MediaKind::Video));
        for audio in SUPPORTED_AUDIO_TYPES {
            assert_eq!(media_kind(audio), Some(MediaKind::Audio), "{audio}");
        }
    }

    #[test]
    fn audio_probes_do_not_claim_other_formats() {
        // JPEG and an ordinary MP4 share leading bytes with MPEG audio / M4A.
        assert!(!has_mp3_magic(&[0xFF, 0xD8, 0xFF, 0xE0]));
        assert!(!has_adts_magic(&[0xFF, 0xD8, 0xFF, 0xE0]));
        assert!(!has_m4a_magic(b"\0\0\0\x18ftypisom"));
        assert!(!has_wav_magic(b"RIFF____WEBPVP8 "));
        // ADTS (layer 00) is not MP3, and MP3 is not ADTS.
        assert!(!has_mp3_magic(&[0xFF, 0xF1]));
        assert!(!has_adts_magic(&[0xFF, 0xFB]));
    }

    #[test]
    fn rejects_unsupported_types() {
        assert_eq!(media_kind("application/pdf"), None);
        assert_eq!(media_kind("image/tiff"), None);
        assert_eq!(media_kind("video/quicktime"), None);
        assert_eq!(media_kind(""), None);
    }

    #[test]
    fn sniffs_every_supported_format_from_bytes() {
        let png = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
        assert_eq!(sniff_content_type(&png), Some("image/png"));
        assert_eq!(
            sniff_content_type(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_content_type(b"GIF89a...."), Some("image/gif"));
        assert_eq!(sniff_content_type(b"RIFF____WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_content_type(b"\0\0\0\x18ftypisom"), Some("video/mp4"));
        assert_eq!(
            sniff_content_type(&[0x1A, 0x45, 0xDF, 0xA3, 0, 0, 0, 0]),
            Some("video/webm")
        );
        assert_eq!(sniff_content_type(b"\0\0\0\x20ftypM4A "), Some("audio/mp4"));
        assert_eq!(sniff_content_type(b"ID3\x04\0\0\0\0"), Some("audio/mpeg"));
        assert_eq!(
            sniff_content_type(&[0xFF, 0xFB, 0x90, 0x00]),
            Some("audio/mpeg")
        );
        assert_eq!(
            sniff_content_type(&[0xFF, 0xF1, 0x50, 0x80]),
            Some("audio/aac")
        );
        assert_eq!(sniff_content_type(b"RIFF____WAVEfmt "), Some("audio/wav"));
        assert_eq!(sniff_content_type(b"OggS\0\x02\0\0"), Some("audio/ogg"));
        assert_eq!(sniff_content_type(b"fLaC\0\0\0\x22"), Some("audio/flac"));

        // Every sniffed type must be one the rest of the pipeline accepts.
        for bytes in [&png[..], &[0xFF, 0xD8, 0xFF, 0xE0][..]] {
            let ct = sniff_content_type(bytes).expect("sniffed");
            assert!(media_kind(ct).is_some(), "{ct} not in the supported set");
        }
    }

    #[test]
    fn sniffs_svg_in_its_common_shapes() {
        // The case that regressed: SVG is never content-sniffed by browsers, so
        // serving it as octet-stream renders nothing.
        for svg in [
            &b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"[..],
            &b"<?xml version=\"1.0\"?>\n<svg viewBox=\"0 0 1 1\"></svg>"[..],
            &b"\n  <svg/>"[..],
            &b"\xEF\xBB\xBF<svg/>"[..], // UTF-8 BOM
        ] {
            assert_eq!(sniff_content_type(svg), Some("image/svg+xml"));
        }
    }

    #[test]
    fn sniff_declines_unknown_bytes() {
        // Must not invent a type; the caller falls back deliberately.
        assert_eq!(sniff_content_type(b"%PDF-1.7"), None);
        assert_eq!(sniff_content_type(b""), None);
        assert_eq!(sniff_content_type(b"just some prose"), None);
    }
}
