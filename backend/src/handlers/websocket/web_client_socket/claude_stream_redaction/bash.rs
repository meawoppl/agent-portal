//! Extract only the top-level command string. Other Bash arguments never enter the preview.
use super::{append, OutboundRules, MAX_CHUNK_BYTES};
use shared::bash_command_preview::{command_offset, decode_fragment};
use zeroize::Zeroizing;

#[derive(Default)]
pub(super) struct Bash {
    raw: Zeroizing<String>,
    pending: Zeroizing<String>,
    in_command: bool,
    plain_text: bool,
    emitted: bool,
    done: bool,
}

impl Bash {
    /// Produce synthetic JSON argument fragments for the existing stream assembler.
    pub(super) fn push(&mut self, fragment: &str, rules: &OutboundRules) -> Option<String> {
        if self.done || self.raw.len() + fragment.len() > MAX_CHUNK_BYTES {
            return None;
        }
        self.raw.push_str(fragment);
        if !self.in_command {
            match command_offset(&self.raw) {
                Some(offset) => {
                    self.raw.drain(..offset);
                    self.in_command = true;
                }
                None if self.raw.len() <= 4096 => return Some(String::new()),
                _ => return None,
            }
        }
        let (decoded, end, closed) = decode_fragment(&self.raw)?;
        self.done = closed;
        self.raw.drain(..end);
        let safe = append(&mut self.pending, &mut self.plain_text, &decoded, rules)?;
        if safe.is_empty() && !self.emitted {
            return Some(String::new());
        }
        let mut delta = if self.emitted {
            String::new()
        } else {
            r#"{"command":""#.to_owned()
        };
        self.emitted = true;
        let escaped = serde_json::to_string(&safe).ok()?;
        delta.push_str(&escaped[1..escaped.len() - 1]);
        if self.done && self.pending.is_empty() {
            delta.push_str("\"}");
        }
        Some(delta)
    }
}
