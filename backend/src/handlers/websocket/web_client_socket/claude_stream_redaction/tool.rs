//! Preview a tool's display fields. Values outside the tool's schema never
//! enter the preview; see `shared::tool_input_preview::preview_shape`.
use super::{append, OutboundRules, MAX_CHUNK_BYTES};
use shared::tool_input_preview::{push_escaped, ArgumentWalker, Emitter, Piece, Shape};
use zeroize::Zeroizing;

/// Bytes held while a member header or a skipped value is incomplete.
const MAX_HELD_BYTES: usize = 16 * 1024;

pub(super) struct Tool {
    walker: ArgumentWalker,
    emitter: Emitter,
    pending: Zeroizing<String>,
    plain_text: bool,
}

impl Tool {
    pub(super) fn new(shape: &'static Shape) -> Self {
        Self {
            walker: ArgumentWalker::new(shape, MAX_HELD_BYTES),
            emitter: Emitter::default(),
            pending: Zeroizing::new(String::new()),
            plain_text: false,
        }
    }

    /// Produce synthetic JSON argument fragments for the browser's stream
    /// assembler. `None` stops the preview for the rest of the block.
    pub(super) fn push(&mut self, fragment: &str, rules: &OutboundRules) -> Option<String> {
        if fragment.len() > MAX_CHUNK_BYTES {
            return None;
        }
        let mut out = Zeroizing::new(String::new());
        for piece in self.walker.push(fragment)? {
            match &piece {
                // Every string value is checked from its own start.
                Piece::BeginString => {
                    self.pending.clear();
                    self.plain_text = false;
                }
                Piece::Text(text) => {
                    let safe = append(&mut self.pending, &mut self.plain_text, text, rules)?;
                    push_escaped(&mut out, &safe);
                    continue;
                }
                // The value is complete, so a held suffix can no longer grow
                // into a protected value; it already passed the prefix check.
                Piece::EndString => {
                    push_escaped(&mut out, &self.pending);
                    self.pending.clear();
                }
                _ => {}
            }
            self.emitter.emit(&piece, &mut out);
        }
        Some(out.to_string())
    }
}
