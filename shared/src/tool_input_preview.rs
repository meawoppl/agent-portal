//! Decode a streaming preview of selected string fields from a Claude tool's
//! partial JSON arguments.
//!
//! Only the paths [`preview_shape`] names for a tool can enter a preview:
//! string fields, objects and arrays of a fixed schema. Everything else,
//! including a same-named key at another depth, is parsed as a whole value
//! and skipped.
use serde::de::IgnoredAny;
use serde_json::{Deserializer, Map, Value};
use zeroize::Zeroizing;

/// The schema of a previewed value.
pub enum Shape {
    Text,
    Object(&'static [Field]),
    Array(&'static Shape),
}

/// A previewed object member. `required` members are filled with an empty
/// value until they arrive, so typed renderers accept a partial object.
pub struct Field {
    pub name: &'static str,
    pub shape: Shape,
    pub required: bool,
}

const fn text(name: &'static str) -> Field {
    Field {
        name,
        shape: Shape::Text,
        required: true,
    }
}

const fn optional(name: &'static str) -> Field {
    Field {
        name,
        shape: Shape::Text,
        required: false,
    }
}

const fn list(name: &'static str, item: &'static Shape) -> Field {
    Field {
        name,
        shape: Shape::Array(item),
        required: true,
    }
}

const QUESTION_OPTION: Shape = Shape::Object(&[text("label"), optional("description")]);
const QUESTION: Shape = Shape::Object(&[
    text("question"),
    text("header"),
    list("options", &QUESTION_OPTION),
]);
const TODO: Shape = Shape::Object(&[text("content"), text("status"), text("activeForm")]);
const EDIT: Shape = Shape::Object(&[text("old_string"), text("new_string")]);

/// The display fields a live card may show for `tool`. Arbitrary (MCP)
/// tools have no display-safe schema and are never previewed.
pub fn preview_shape(tool: &str) -> Option<&'static Shape> {
    const BASH: Shape = Shape::Object(&[text("command")]);
    const READ: Shape = Shape::Object(&[text("file_path")]);
    const WRITE: Shape = Shape::Object(&[text("file_path"), text("content")]);
    const EDIT_TOOL: Shape =
        Shape::Object(&[text("file_path"), text("old_string"), text("new_string")]);
    const MULTI_EDIT: Shape = Shape::Object(&[text("file_path"), list("edits", &EDIT)]);
    const NOTEBOOK: Shape = Shape::Object(&[text("notebook_path"), text("new_source")]);
    const GLOB: Shape = Shape::Object(&[text("pattern"), optional("path")]);
    const GREP: Shape = Shape::Object(&[text("pattern"), optional("path"), optional("glob")]);
    const SEARCH: Shape = Shape::Object(&[text("query")]);
    const FETCH: Shape = Shape::Object(&[text("url"), text("prompt")]);
    const TASK: Shape =
        Shape::Object(&[text("description"), text("subagent_type"), text("prompt")]);
    const TODOS: Shape = Shape::Object(&[list("todos", &TODO)]);
    const QUESTIONS: Shape = Shape::Object(&[list("questions", &QUESTION)]);
    Some(match tool {
        "Bash" => &BASH,
        "Read" => &READ,
        "Write" => &WRITE,
        "Edit" => &EDIT_TOOL,
        "MultiEdit" => &MULTI_EDIT,
        "NotebookEdit" => &NOTEBOOK,
        "Glob" => &GLOB,
        "Grep" => &GREP,
        "WebSearch" => &SEARCH,
        "WebFetch" => &FETCH,
        "Task" | "Agent" => &TASK,
        "TodoWrite" => &TODOS,
        "AskUserQuestion" => &QUESTIONS,
        _ => return None,
    })
}

/// One step of a preview, produced as argument bytes arrive. Every value
/// starts in the same step as its key, so no key is ever left dangling.
#[derive(Debug, PartialEq)]
pub enum Piece {
    Key(&'static str),
    BeginObject,
    EndObject,
    BeginArray,
    EndArray,
    BeginString,
    /// Decoded characters of the open string.
    Text(Zeroizing<String>),
    EndString,
}

enum Frame {
    Object(&'static [Field]),
    Array(&'static Shape),
}

enum State {
    Start,
    /// Inside the innermost frame, before a member/element or its close.
    Next {
        first: bool,
    },
    InString,
    Done,
}

/// Incremental walker over a tool's argument object.
pub struct ArgumentWalker {
    root: &'static Shape,
    frames: Vec<Frame>,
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
    pub fn new(root: &'static Shape, max_pending: usize) -> Self {
        Self {
            root,
            frames: Vec::new(),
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
                        let Shape::Object(fields) = self.root else {
                            return None;
                        };
                        rest.strip_prefix('{')?;
                        pieces.push(Piece::BeginObject);
                        self.frames.push(Frame::Object(fields));
                        self.state = State::Next { first: true };
                        Step::Consumed(self.raw.len() - rest.len() + 1)
                    }
                }
                State::Next { first } => match self.next(first, &mut pieces)? {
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
                        pieces.push(Piece::EndString);
                        self.state = State::Next { first: false };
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

    /// Parse the next member or element of the innermost frame (or its
    /// close), entering a previewed value or skipping a whole one.
    fn next(&mut self, first: bool, pieces: &mut Vec<Piece>) -> Option<Step> {
        let raw = self.raw.as_str();
        let mut rest = raw.trim_start_matches(whitespace);
        if rest.is_empty() {
            return Some(Step::Wait);
        }
        let frame = self.frames.last()?;
        let close = match frame {
            Frame::Object(_) => ('}', Piece::EndObject),
            Frame::Array(_) => (']', Piece::EndArray),
        };
        if let Some(after) = rest.strip_prefix(close.0) {
            pieces.push(close.1);
            self.frames.pop();
            self.state = if self.frames.is_empty() {
                State::Done
            } else {
                State::Next { first: false }
            };
            return Some(Step::Consumed(raw.len() - after.len()));
        }
        if !first {
            rest = rest.strip_prefix(',')?.trim_start_matches(whitespace);
        }
        let (key, shape) = match frame {
            Frame::Object(fields) => {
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
                match fields.iter().find(|f| f.name == key) {
                    Some(field) => (Some(field.name), Some(&field.shape)),
                    None => (None, None),
                }
            }
            Frame::Array(item) => (None, Some(*item)),
        };
        if rest.is_empty() {
            return Some(Step::Wait);
        }
        let entered = match (shape, rest.as_bytes()[0]) {
            (Some(Shape::Text), b'"') => Some((Piece::BeginString, None)),
            (Some(Shape::Object(fields)), b'{') => {
                Some((Piece::BeginObject, Some(Frame::Object(fields))))
            }
            (Some(Shape::Array(item)), b'[') => Some((Piece::BeginArray, Some(Frame::Array(item)))),
            _ => None,
        };
        if let Some((begin, frame)) = entered {
            pieces.extend(key.map(Piece::Key));
            let string = begin == Piece::BeginString;
            pieces.push(begin);
            let first = frame.is_some();
            self.frames.extend(frame);
            self.state = if string {
                State::InString
            } else {
                State::Next { first }
            };
            return Some(Step::Consumed(raw.len() - rest.len() + 1));
        }
        let mut values = Deserializer::from_str(rest).into_iter::<IgnoredAny>();
        match values.next() {
            None => Some(Step::Wait),
            Some(Err(e)) if e.is_eof() => Some(Step::Wait),
            Some(Err(_)) => None,
            Some(Ok(_)) => {
                let after = &rest[values.byte_offset()..];
                if after.trim_start_matches(whitespace).is_empty() {
                    // A number may continue in the next fragment.
                    return Some(Step::Wait);
                }
                self.state = State::Next { first: false };
                Some(Step::Consumed(raw.len() - after.len()))
            }
        }
    }
}

/// Writes pieces back out as JSON text: the synthetic argument stream that
/// carries only previewed values.
#[derive(Default)]
pub struct Emitter {
    /// Per open container: its closing byte and whether it has an entry.
    open: Vec<(char, bool)>,
    after_key: bool,
    in_string: bool,
}

impl Emitter {
    /// Append `piece`. Text is escaped as a JSON string body.
    pub fn emit(&mut self, piece: &Piece, out: &mut String) {
        match piece {
            Piece::Key(key) => {
                self.separate(out);
                out.push('"');
                push_escaped(out, key);
                out.push_str("\":");
                self.after_key = true;
            }
            Piece::BeginObject | Piece::BeginArray | Piece::BeginString => {
                if !self.after_key {
                    self.separate(out);
                }
                self.after_key = false;
                match piece {
                    Piece::BeginObject => {
                        out.push('{');
                        self.open.push(('}', false));
                    }
                    Piece::BeginArray => {
                        out.push('[');
                        self.open.push((']', false));
                    }
                    _ => {
                        out.push('"');
                        self.in_string = true;
                    }
                }
            }
            Piece::EndObject | Piece::EndArray => {
                if let Some((close, _)) = self.open.pop() {
                    out.push(close);
                }
            }
            Piece::Text(text) => push_escaped(out, text),
            Piece::EndString => {
                out.push('"');
                self.in_string = false;
            }
        }
    }

    /// Close everything still open, making `out` a complete document.
    pub fn finish(&self, out: &mut String) {
        if self.in_string {
            out.push('"');
        }
        out.extend(self.open.iter().rev().map(|(close, _)| *close));
    }

    fn separate(&mut self, out: &mut String) {
        if let Some((_, any)) = self.open.last_mut() {
            if *any {
                out.push(',');
            }
            *any = true;
        }
    }
}

/// Append `text` escaped as the body of a JSON string.
pub fn push_escaped(out: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    let escaped = Zeroizing::new(serde_json::to_string(text).unwrap_or_default());
    out.push_str(&escaped[1..escaped.len() - 1]);
}

/// The previewed values decoded so far from a (possibly partial) argument
/// string, with required fields filled so typed tool renderers accept the
/// object. `None` when no text has arrived.
pub fn decode_preview(tool: &str, partial_json: &str) -> Option<Value> {
    let shape = preview_shape(tool)?;
    let mut walker = ArgumentWalker::new(shape, usize::MAX);
    let pieces = walker.push(partial_json).unwrap_or_default();
    if !pieces.iter().any(|p| matches!(p, Piece::Text(_))) {
        return None;
    }
    let (mut emitter, mut json) = (Emitter::default(), Zeroizing::new(String::new()));
    for piece in &pieces {
        emitter.emit(piece, &mut json);
    }
    emitter.finish(&mut json);
    let mut value = serde_json::from_str(&json).ok()?;
    fill(shape, &mut value);
    Some(value)
}

fn fill(shape: &Shape, value: &mut Value) {
    match (shape, value) {
        (Shape::Object(fields), Value::Object(object)) => {
            for field in *fields {
                match object.get_mut(field.name) {
                    Some(value) => fill(&field.shape, value),
                    None if field.required => {
                        object.insert(field.name.to_owned(), empty(&field.shape));
                    }
                    None => {}
                }
            }
        }
        (Shape::Array(item), Value::Array(items)) => {
            items.iter_mut().for_each(|value| fill(item, value));
        }
        _ => {}
    }
}

fn empty(shape: &Shape) -> Value {
    match shape {
        Shape::Text => Value::String(String::new()),
        Shape::Array(_) => Value::Array(Vec::new()),
        Shape::Object(_) => {
            let mut value = Value::Object(Map::new());
            fill(shape, &mut value);
            value
        }
    }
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

    /// Walk `raw` split at `split` and return the synthetic document.
    fn walk_split(tool: &str, raw: &str, split: usize) -> Value {
        let mut walker = ArgumentWalker::new(preview_shape(tool).unwrap(), usize::MAX);
        let mut pieces = walker.push(&raw[..split]).unwrap();
        pieces.extend(walker.push(&raw[split..]).unwrap());
        let (mut emitter, mut out) = (Emitter::default(), String::new());
        for piece in &pieces {
            emitter.emit(piece, &mut out);
        }
        assert_eq!(pieces.last(), Some(&Piece::EndObject), "split {split}");
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("split {split}: {e}: {out}"))
    }

    fn every_split(tool: &str, raw: &str, expected: Value) {
        for split in (0..=raw.len()).filter(|s| raw.is_char_boundary(*s)) {
            assert_eq!(walk_split(tool, raw, split), expected, "split {split}");
        }
    }

    #[test]
    fn previews_only_named_top_level_strings_across_every_split() {
        every_split(
            "Edit",
            r#"{"replace_all":false,"file_path":"/src/a.rs","extra":{"old_string":"nested"},"count":123,"old_string":"fn a() {\n}","new_string":"fn b() { \"é😃\" }"}"#,
            json!({"file_path":"/src/a.rs","old_string":"fn a() {\n}","new_string":"fn b() { \"é😃\" }"}),
        );
    }

    #[test]
    fn previews_schema_paths_by_array_index_across_every_split() {
        every_split(
            "AskUserQuestion",
            r#"{"questions":[{"question":"Pick one?","header":"Mode","multiSelect":true,"options":[{"label":"Fast","description":"quick","secret":"x"},{"label":"Safe","extra":[{"label":"nested"}]}]},{"question":"Second","header":"Q2","options":[]}],"answers":{"Pick one?":"Fast"},"metadata":{"source":"x"}}"#,
            json!({"questions":[
                {"question":"Pick one?","header":"Mode","options":[{"label":"Fast","description":"quick"},{"label":"Safe"}]},
                {"question":"Second","header":"Q2","options":[]}
            ]}),
        );
        every_split(
            "TodoWrite",
            r#"{"todos":[{"content":"Build","status":"in_progress","activeForm":"Building","id":7},{"content":"Ship","status":"pending","activeForm":"Shipping"}]}"#,
            json!({"todos":[
                {"content":"Build","status":"in_progress","activeForm":"Building"},
                {"content":"Ship","status":"pending","activeForm":"Shipping"}
            ]}),
        );
        every_split(
            "MultiEdit",
            r#"{"file_path":"/a","edits":[{"old_string":"a","new_string":"b","replace_all":true},{"new_string":"d","old_string":"c"}]}"#,
            json!({"file_path":"/a","edits":[{"old_string":"a","new_string":"b"},{"new_string":"d","old_string":"c"}]}),
        );
    }

    #[test]
    fn mismatched_types_are_skipped_whole() {
        every_split(
            "MultiEdit",
            r#"{"edits":"not a list","file_path":{"x":"y"},"edits":[7,{"old_string":["a"],"new_string":"b"}]}"#,
            json!({"edits":[{"new_string":"b"}]}),
        );
    }

    #[test]
    fn a_number_at_the_buffer_end_waits_for_its_delimiter() {
        let mut walker = ArgumentWalker::new(preview_shape("Read").unwrap(), usize::MAX);
        assert_eq!(
            walker.push(r#"{"limit":12"#).unwrap(),
            vec![Piece::BeginObject]
        );
        let pieces = walker.push(r#"3,"file_path":"x"}"#).unwrap();
        assert_eq!(
            pieces,
            vec![
                Piece::Key("file_path"),
                Piece::BeginString,
                Piece::Text(Zeroizing::new("x".into())),
                Piece::EndString,
                Piece::EndObject
            ]
        );
    }

    #[test]
    fn non_objects_and_oversized_skips_stop_the_preview() {
        let shape = preview_shape("Read").unwrap();
        assert!(ArgumentWalker::new(shape, 64).push("[1]").is_none());
        let mut walker = ArgumentWalker::new(shape, 16);
        assert!(walker.push(r#"{"other":"#).is_some());
        assert!(walker.push(&format!("\"{}", "x".repeat(32))).is_none());
    }

    #[test]
    fn decode_preview_fills_required_fields_for_typed_renderers() {
        assert_eq!(
            decode_preview("Edit", r#"{"file_path":"/a"#),
            Some(json!({"file_path":"/a","old_string":"","new_string":""}))
        );
        assert_eq!(decode_preview("Edit", r#"{"file_path":""#), None);
        assert_eq!(
            decode_preview("Grep", r#"{"pattern":"fn ","path":""#),
            Some(json!({"pattern":"fn ","path":""}))
        );
        assert_eq!(
            decode_preview("AskUserQuestion", r#"{"questions":[{"header":"Mo"#),
            Some(json!({"questions":[{"header":"Mo","question":"","options":[]}]}))
        );
        assert_eq!(decode_preview("mcp__x__y", r#"{"a":"b"}"#), None);
    }

    /// Every partial preview must satisfy the typed input its card renderer
    /// parses, or the live card falls back to an empty placeholder.
    #[test]
    fn every_partial_preview_parses_as_the_typed_input() {
        use claude_codes::tool_inputs::*;
        fn check<T: serde::de::DeserializeOwned>(tool: &str, raw: &str) {
            for end in (1..=raw.len()).filter(|e| raw.is_char_boundary(*e)) {
                if let Some(value) = decode_preview(tool, &raw[..end]) {
                    serde_json::from_value::<T>(value.clone())
                        .unwrap_or_else(|e| panic!("{tool} at {end}: {e}: {value}"));
                }
            }
        }
        check::<BashInput>("Bash", r#"{"command":"ls","timeout":5}"#);
        check::<ReadInput>("Read", r#"{"file_path":"/a","limit":3}"#);
        check::<WriteInput>("Write", r#"{"file_path":"/a","content":"x"}"#);
        check::<EditInput>(
            "Edit",
            r#"{"file_path":"/a","old_string":"x","new_string":"y"}"#,
        );
        check::<MultiEditInput>(
            "MultiEdit",
            r#"{"file_path":"/a","edits":[{"old_string":"x","new_string":"y"}]}"#,
        );
        check::<GlobInput>("Glob", r#"{"pattern":"*.rs","path":"/a"}"#);
        check::<GrepInput>("Grep", r#"{"pattern":"fn","path":"/a","glob":"*.rs"}"#);
        check::<WebSearchInput>("WebSearch", r#"{"query":"rust"}"#);
        check::<WebFetchInput>("WebFetch", r#"{"url":"https://a","prompt":"p"}"#);
        check::<TaskInput>(
            "Task",
            r#"{"description":"d","subagent_type":"Explore","prompt":"p"}"#,
        );
        check::<TodoWriteInput>(
            "TodoWrite",
            r#"{"todos":[{"content":"a","status":"in_progress","activeForm":"b"}]}"#,
        );
        check::<AskUserQuestionInput>(
            "AskUserQuestion",
            r#"{"questions":[{"question":"q","header":"h","options":[{"label":"l","description":"d"}],"multiSelect":true}]}"#,
        );
    }
}
