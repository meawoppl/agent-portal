//! Preview a tool's named top-level string arguments. Other arguments never
//! enter the preview; see `shared::tool_input_preview::preview_fields`.
use super::{append, OutboundRules, MAX_CHUNK_BYTES};
use shared::tool_input_preview::{ArgumentWalker, Piece};
use zeroize::Zeroizing;

/// Bytes held while a member header or a skipped value is incomplete.
const MAX_HELD_BYTES: usize = 16 * 1024;

pub(super) struct Tool {
    walker: ArgumentWalker,
    pending: Zeroizing<String>,
    plain_text: bool,
    started: bool,
}

impl Tool {
    pub(super) fn new(fields: &'static [&'static str]) -> Self {
        Self {
            walker: ArgumentWalker::new(fields, MAX_HELD_BYTES),
            pending: Zeroizing::new(String::new()),
            plain_text: false,
            started: false,
        }
    }

    /// Produce synthetic JSON argument fragments for the browser's stream
    /// assembler. `None` stops the preview for the rest of the block.
    pub(super) fn push(&mut self, fragment: &str, rules: &OutboundRules) -> Option<String> {
        if fragment.len() > MAX_CHUNK_BYTES {
            return None;
        }
        let mut out = String::new();
        for piece in self.walker.push(fragment)? {
            match piece {
                Piece::Open(field) => {
                    out.push(if self.started { ',' } else { '{' });
                    self.started = true;
                    out.push('"');
                    out.push_str(field);
                    out.push_str("\":\"");
                    self.pending.clear();
                    self.plain_text = false;
                }
                Piece::Text(text) => {
                    let safe = append(&mut self.pending, &mut self.plain_text, &text, rules)?;
                    push_escaped(&mut out, &safe);
                }
                Piece::Close => {
                    // The value is complete, so a held suffix can no longer
                    // grow into a protected value; it already passed the
                    // prefix check. It is only ever a short tail.
                    push_escaped(&mut out, &self.pending);
                    self.pending.clear();
                    out.push('"');
                }
                Piece::End => {
                    if !self.started {
                        out.push('{');
                        self.started = true;
                    }
                    out.push('}');
                }
            }
        }
        Some(out)
    }
}

fn push_escaped(out: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    let escaped = Zeroizing::new(serde_json::to_string(text).unwrap_or_default());
    out.push_str(&escaped[1..escaped.len() - 1]);
}
