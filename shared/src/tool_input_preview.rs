//! Decode a streaming preview of selected top-level string fields from a
//! Claude tool's partial JSON arguments.
//!
//! Only the fields [`preview_fields`] names for a tool can enter a preview.
//! Everything else, including nested objects that happen to contain a key of
//! the same name, is parsed as a whole value and skipped.
use serde::de::IgnoredAny;
use serde_json::{Deserializer, Map, Value};
use zeroize::Zeroizing;

/// The top-level string fields a live card may show for `tool`, in the
/// order Claude emits them.
pub fn preview_fields(tool: &str) -> Option<&'static [&'static str]> {
    Some(match tool {
        "Bash" => &["command"],
        "Read" => &["file_path"],
        "Write" => &["file_path", "content"],
        "Edit" => &["file_path", "old_string", "new_string"],
        "NotebookEdit" => &["notebook_path", "new_source"],
        "Glob" => &["pattern", "path"],
        "Grep" => &["pattern", "path", "glob"],
        "WebSearch" => &["query"],
        "WebFetch" => &["url", "prompt"],
        "Task" | "Agent" => &["description", "subagent_type", "prompt"],
        _ => return None,
    })
}

/// One step of a preview, produced as argument bytes arrive.
#[derive(Debug, PartialEq)]
pub enum Piece {
    /// A previewed field's string value starts.
    Open(&'static str),
    /// Decoded characters of the open field.
    Text(Zeroizing<String>),
    /// The open field's string closed.
    Close,
    /// The argument object closed.
    End,
}

enum State {
    Start,
    Member { first: bool },
    InString,
    Done,
}

/// Incremental walker over a tool's argument object.
pub struct ArgumentWalker {
    fields: &'static [&'static str],
    raw: Zeroizing<String>,
    state: State,
    max_pending: usize,
}

fn whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

enum Step {
    /// Need more bytes.
    Wait,
    /// Consumed this many bytes.
    Consumed(usize),
}

impl ArgumentWalker {
    /// `max_pending` bounds the bytes held while a header or a skipped value
    /// is incomplete.
    pub fn new(fields: &'static [&'static str], max_pending: usize) -> Self {
        Self {
            fields,
            raw: Zeroizing::new(String::new()),
            state: State::Start,
            max_pending,
        }
    }

    /// Feed the next argument fragment. `None` means the arguments are not a
    /// previewable object (or exceeded the hold limit); stop previewing.
    pub fn push(&mut self, fragment: &str) -> Option<Vec<Piece>> {
        self.raw.push_str(fragment);
        let mut pieces = Vec::new();
        loop {
            let step = match self.state {
                State::Done => {
                    self.raw.clear();
                    return Some(pieces);
                }
                State::Start => {
                    let rest = self.raw.trim_start_matches(whitespace);
                    if rest.is_empty() {
                        Step::Wait
                    } else {
                        rest.strip_prefix('{')?;
                        self.state = State::Member { first: true };
                        Step::Consumed(self.raw.len() - rest.len() + 1)
                    }
                }
                State::Member { first } => match self.member(first, &mut pieces)? {
                    step @ Step::Consumed(_) => step,
                    Step::Wait if self.raw.len() > self.max_pending => return None,
                    Step::Wait => Step::Wait,
                },
                State::InString => {
                    let (text, end, closed) = decode_fragment(&self.raw)?;
                    if !text.is_empty() {
                        pieces.push(Piece::Text(text));
                    }
                    if closed {
                        pieces.push(Piece::Close);
                        self.state = State::Member { first: false };
                        Step::Consumed(end + 1)
                    } else if end == 0 {
                        Step::Wait
                    } else {
                        Step::Consumed(end)
                    }
                }
            };
            match step {
                Step::Wait => return Some(pieces),
                Step::Consumed(n) => {
                    self.raw.drain(..n);
                }
            }
        }
    }

    /// Parse one member header, entering a previewed string or skipping a
    /// whole value. Values are only skipped once a following byte proves
    /// they are complete (a number at the end of the buffer may continue).
    fn member(&mut self, first: bool, pieces: &mut Vec<Piece>) -> Option<Step> {
        let raw = self.raw.as_str();
        let mut rest = raw.trim_start_matches(whitespace);
        if rest.is_empty() {
            return Some(Step::Wait);
        }
        if let Some(after) = rest.strip_prefix('}') {
            pieces.push(Piece::End);
            self.state = State::Done;
            return Some(Step::Consumed(raw.len() - after.len()));
        }
        if !first {
            rest = rest.strip_prefix(',')?.trim_start_matches(whitespace);
        }
        let mut keys = Deserializer::from_str(rest).into_iter::<String>();
        let key = match keys.next() {
            None => return Some(Step::Wait),
            Some(Err(e)) if e.is_eof() => return Some(Step::Wait),
            Some(Err(_)) => return None,
            Some(Ok(key)) => key,
        };
        rest = rest[keys.byte_offset()..].trim_start_matches(whitespace);
        if rest.is_empty() {
            return Some(Step::Wait);
        }
        rest = rest.strip_prefix(':')?.trim_start_matches(whitespace);
        if rest.is_empty() {
            return Some(Step::Wait);
        }
        if let Some(field) = self.fields.iter().copied().find(|f| *f == key) {
            if let Some(after) = rest.strip_prefix('"') {
                pieces.push(Piece::Open(field));
                self.state = State::InString;
                return Some(Step::Consumed(raw.len() - after.len()));
            }
        }
        let mut values = Deserializer::from_str(rest).into_iter::<IgnoredAny>();
        match values.next() {
            None => Some(Step::Wait),
            Some(Err(e)) if e.is_eof() => Some(Step::Wait),
            Some(Err(_)) => None,
            Some(Ok(_)) => {
                let after = &rest[values.byte_offset()..];
                if after.trim_start_matches(whitespace).is_empty() {
                    return Some(Step::Wait);
                }
                self.state = State::Member { first: false };
                Some(Step::Consumed(raw.len() - after.len()))
            }
        }
    }
}

/// Preview fields a tool's typed input may omit.
const OPTIONAL_FIELDS: &[&str] = &["path", "glob"];

/// The preview fields decoded so far from a (possibly partial) argument
/// string. Required fields are present, empty until they arrive, so typed
/// tool renderers accept the object; optional ones appear once they start.
/// `None` when no text has arrived.
pub fn decode_preview(tool: &str, partial_json: &str) -> Option<Value> {
    let fields = preview_fields(tool)?;
    let mut walker = ArgumentWalker::new(fields, usize::MAX);
    let pieces = walker.push(partial_json).unwrap_or_default();
    let mut values: Map<String, Value> = fields
        .iter()
        .filter(|f| !OPTIONAL_FIELDS.contains(f))
        .map(|f| (f.to_string(), Value::String(String::new())))
        .collect();
    let mut open = None;
    let mut seen = false;
    for piece in pieces {
        match piece {
            Piece::Open(field) => {
                values.insert(field.to_owned(), Value::String(String::new()));
                open = Some(field);
            }
            Piece::Text(text) => {
                if let Some(Value::String(value)) = open.and_then(|f| values.get_mut(f)) {
                    value.push_str(&text);
                    seen = true;
                }
            }
            Piece::Close => open = None,
            Piece::End => {}
        }
    }
    seen.then_some(Value::Object(values))
}

/// Decode complete characters up to the closing quote or first incomplete escape.
/// Returns the prefix, the number of raw bytes consumed, and whether the string closed.
fn decode_fragment(raw: &str) -> Option<(Zeroizing<String>, usize, bool)> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn walk_split(tool: &str, raw: &str, split: usize) -> Value {
        let mut walker = ArgumentWalker::new(preview_fields(tool).unwrap(), usize::MAX);
        let mut pieces = walker.push(&raw[..split]).unwrap();
        pieces.extend(walker.push(&raw[split..]).unwrap());
        let mut out = Map::new();
        let mut open = None;
        let mut ended = false;
        for piece in pieces {
            match piece {
                Piece::Open(f) => {
                    out.insert(f.into(), Value::String(String::new()));
                    open = Some(f);
                }
                Piece::Text(t) => {
                    let Value::String(s) = out.get_mut(open.unwrap()).unwrap() else {
                        unreachable!()
                    };
                    s.push_str(&t);
                }
                Piece::Close => open = None,
                Piece::End => ended = true,
            }
        }
        assert!(ended, "split {split}");
        Value::Object(out)
    }

    #[test]
    fn previews_only_named_top_level_strings_across_every_split() {
        let raw = r#"{"replace_all":false,"file_path":"/src/a.rs","extra":{"old_string":"nested"},"count":123,"old_string":"fn a() {\n}","new_string":"fn b() { \"é😃\" }"}"#;
        for split in 0..=raw.len() {
            if !raw.is_char_boundary(split) {
                continue;
            }
            assert_eq!(
                walk_split("Edit", raw, split),
                json!({"file_path":"/src/a.rs","old_string":"fn a() {\n}","new_string":"fn b() { \"é😃\" }"}),
                "split {split}"
            );
        }
    }

    #[test]
    fn a_number_at_the_buffer_end_waits_for_its_delimiter() {
        let mut walker = ArgumentWalker::new(preview_fields("Read").unwrap(), usize::MAX);
        assert_eq!(walker.push(r#"{"limit":12"#).unwrap(), vec![]);
        let pieces = walker.push(r#"3,"file_path":"x"}"#).unwrap();
        assert_eq!(
            pieces,
            vec![
                Piece::Open("file_path"),
                Piece::Text(Zeroizing::new("x".into())),
                Piece::Close,
                Piece::End
            ]
        );
    }

    #[test]
    fn non_objects_and_oversized_skips_stop_the_preview() {
        let fields = preview_fields("Read").unwrap();
        assert!(ArgumentWalker::new(fields, 64).push("[1]").is_none());
        let mut walker = ArgumentWalker::new(fields, 16);
        assert!(walker.push(r#"{"other":"#).is_some());
        assert!(walker.push(&format!("\"{}", "x".repeat(32))).is_none());
    }

    #[test]
    fn decode_preview_fills_every_field_for_typed_renderers() {
        assert_eq!(
            decode_preview("Edit", r#"{"file_path":"/a"#),
            Some(json!({"file_path":"/a","old_string":"","new_string":""}))
        );
        assert_eq!(decode_preview("Edit", r#"{"file_path":""#), None);
        assert_eq!(
            decode_preview("Grep", r#"{"pattern":"fn ","path":""#),
            Some(json!({"pattern":"fn ","path":""}))
        );
        assert_eq!(decode_preview("mcp__x__y", r#"{"a":"b"}"#), None);
    }
}
