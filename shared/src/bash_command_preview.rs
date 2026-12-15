//! Decode the visible prefix of Claude's top-level Bash command argument.
use serde::de::IgnoredAny;
use serde_json::Deserializer;
use zeroize::Zeroizing;

// Parse any preceding fields as whole JSON values, so nested or quoted "command"
// keys cannot select the preview. A partial header may be retried within the cap.
pub fn command_offset(raw: &str) -> Option<usize> {
    let whitespace = |c| matches!(c, ' ' | '\t' | '\r' | '\n');
    let mut rest = raw.trim_start_matches(whitespace).strip_prefix('{')?;
    loop {
        rest = rest.trim_start_matches(whitespace);
        let mut keys = Deserializer::from_str(rest).into_iter::<String>();
        let key = keys.next()?.ok()?;
        rest = rest[keys.byte_offset()..]
            .trim_start_matches(whitespace)
            .strip_prefix(':')?
            .trim_start_matches(whitespace);
        if key == "command" {
            return rest.starts_with('"').then_some(raw.len() - rest.len() + 1);
        }
        let mut values = Deserializer::from_str(rest).into_iter::<IgnoredAny>();
        values.next()?.ok()?;
        rest = rest[values.byte_offset()..]
            .trim_start_matches(whitespace)
            .strip_prefix(',')?;
    }
}

/// Decode complete characters up to the closing quote or first incomplete escape.
/// Returns the prefix, the number of raw bytes consumed, and whether the string closed.
pub fn decode_fragment(raw: &str) -> Option<(Zeroizing<String>, usize, bool)> {
    let mut closed = false;
    // Only decode complete JSON escapes. Retain any unfinished escape (including
    // a UTF-16 surrogate pair) until the next fragment.
    let bytes = raw.as_bytes();
    let mut end = 0;
    while end < bytes.len() {
        match bytes[end] {
            b'"' => {
                closed = true;
                break;
            }
            b'\\' => {
                let Some(&kind) = bytes.get(end + 1) else {
                    break;
                };
                let width = if kind == b'u' {
                    let Some(digits) = raw.get(end + 2..end + 6) else {
                        break;
                    };
                    let unit = u16::from_str_radix(digits, 16).ok()?;
                    if (0xd800..=0xdbff).contains(&unit) {
                        12
                    } else {
                        6
                    }
                } else {
                    2
                };
                if end + width > bytes.len() {
                    break;
                }
                end += width;
            }
            _ => end += 1,
        }
    }
    let encoded = Zeroizing::new(format!("\"{}\"", raw.get(..end)?));
    let decoded = Zeroizing::new(serde_json::from_str::<String>(&encoded).ok()?);
    Some((decoded, end, closed))
}
