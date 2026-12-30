//! Character-based cursor motions, ranges and edits.

use super::{FindKind, Register};

pub(super) fn char_idx_to_utf16(text: &[char], idx: usize) -> u32 {
    text[..idx.min(text.len())]
        .iter()
        .map(|c| c.len_utf16() as u32)
        .sum()
}

pub(super) fn utf16_to_char_idx(text: &[char], off: u32) -> usize {
    let mut acc = 0u32;
    for (i, c) in text.iter().enumerate() {
        if acc >= off {
            return i;
        }
        acc += c.len_utf16() as u32;
    }
    text.len()
}

// --- Pure motion / edit primitives (unit-tested below) ----------------------

/// Index of the first character of the line containing `cursor`.
pub(super) fn line_start(text: &[char], cursor: usize) -> usize {
    let mut i = cursor.min(text.len());
    while i > 0 && text[i - 1] != '\n' {
        i -= 1;
    }
    i
}

/// Index just past the last character of the line containing `cursor` (i.e. the
/// position of the terminating `\n`, or the end of the text).
pub(super) fn line_end(text: &[char], cursor: usize) -> usize {
    let mut i = cursor.min(text.len());
    while i < text.len() && text[i] != '\n' {
        i += 1;
    }
    i
}

/// First non-blank column of the line containing `cursor`.
pub(super) fn first_non_blank(text: &[char], cursor: usize) -> usize {
    let ls = line_start(text, cursor);
    let le = line_end(text, cursor);
    let mut i = ls;
    while i < le && text[i].is_whitespace() {
        i += 1;
    }
    i
}

pub(super) fn line_down(text: &[char], cursor: usize) -> usize {
    let ls = line_start(text, cursor);
    let col = cursor - ls;
    let le = line_end(text, cursor);
    if le >= text.len() {
        return cursor; // already on the last line
    }
    let next_ls = le + 1;
    let next_le = line_end(text, next_ls);
    (next_ls + col).min(next_le)
}

pub(super) fn line_up(text: &[char], cursor: usize) -> usize {
    let ls = line_start(text, cursor);
    if ls == 0 {
        return cursor; // already on the first line
    }
    let col = cursor - ls;
    let prev_le = ls - 1; // the '\n' ending the previous line
    let prev_ls = line_start(text, prev_le);
    (prev_ls + col).min(prev_le)
}

/// Start of the next word. Words are maximal runs of non-whitespace.
pub(super) fn next_word(text: &[char], cursor: usize) -> usize {
    let n = text.len();
    let mut i = cursor;
    if i >= n {
        return n;
    }
    while i < n && !text[i].is_whitespace() {
        i += 1;
    }
    while i < n && text[i].is_whitespace() {
        i += 1;
    }
    i
}

/// Start of the current or previous word.
pub(super) fn prev_word(text: &[char], cursor: usize) -> usize {
    let mut i = cursor;
    if i == 0 {
        return 0;
    }
    i -= 1;
    while i > 0 && text[i].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !text[i - 1].is_whitespace() {
        i -= 1;
    }
    i
}

/// Index of the last character of the current or next word (vim `e`).
pub(super) fn end_of_word(text: &[char], cursor: usize) -> usize {
    let n = text.len();
    if n == 0 {
        return 0;
    }
    let mut i = cursor + 1;
    while i < n && text[i].is_whitespace() {
        i += 1;
    }
    if i >= n {
        return cursor.min(n - 1);
    }
    while i + 1 < n && !text[i + 1].is_whitespace() {
        i += 1;
    }
    i
}

/// Target index for a plain motion key, or `None` if `key` isn't a motion.
// `h` is clamped to `line_start` so it never walks onto the previous line's
// last character (even though `place_block` later clamps, the target itself
// must stay on the current line — see #1617).
pub(super) fn simple_motion_target(key: &str, text: &[char], cursor: usize) -> Option<usize> {
    Some(match key {
        "h" => {
            let ls = line_start(text, cursor);
            if cursor > ls {
                cursor - 1
            } else {
                cursor
            }
        }
        "l" => (cursor + 1).min(text.len()),
        "j" => line_down(text, cursor),
        "k" => line_up(text, cursor),
        "w" => next_word(text, cursor),
        "b" => prev_word(text, cursor),
        "e" => end_of_word(text, cursor),
        "0" => line_start(text, cursor),
        "$" => line_end(text, cursor),
        _ => return None,
    })
}

/// Range for a counted `x`/`s` in NORMAL mode, clamped to `line_end` so it
/// never spans the newline and joins the next line (see #1617).
pub(super) fn counted_delete_range(text: &[char], cursor: usize, count: usize) -> (usize, usize) {
    let le = line_end(text, cursor);
    let end = (cursor + count).min(le).min(text.len());
    (cursor, end)
}

/// Charwise `[start, end)` range spanned by an operator motion (`dw`, `d$`, …).
// `h` is clamped to `line_start` for the same reason as `simple_motion_target`
// (see #1617) — `dh` at column zero must be a no-op, not a delete of the
// previous line's last character.
pub(super) fn operator_motion_range(
    key: &str,
    text: &[char],
    cursor: usize,
) -> Option<(usize, usize)> {
    let n = text.len();
    Some(match key {
        "w" => (cursor, next_word(text, cursor)),
        "b" => (prev_word(text, cursor), cursor),
        "e" => (cursor, (end_of_word(text, cursor) + 1).min(n)),
        "0" => (line_start(text, cursor), cursor),
        "$" => (cursor, line_end(text, cursor)),
        "h" => {
            let ls = line_start(text, cursor);
            let start = if cursor > ls { cursor - 1 } else { cursor };
            (start, cursor)
        }
        "l" => (cursor, (cursor + 1).min(n)),
        _ => return None,
    })
}

/// Char index of the `count`-th occurrence of `ch` from the cursor, searching
/// only the current line, in the direction implied by `kind`. Forward search
/// starts one cell past the cursor; backward search starts one cell before.
/// `None` if there aren't `count` occurrences on the line.
pub(super) fn find_char_match(
    text: &[char],
    cursor: usize,
    ch: char,
    kind: FindKind,
    count: usize,
) -> Option<usize> {
    let forward = matches!(kind, FindKind::Find | FindKind::Till);
    let mut found = 0;
    if forward {
        let le = line_end(text, cursor);
        let mut i = cursor + 1;
        while i < le {
            if text[i] == ch {
                found += 1;
                if found == count {
                    return Some(i);
                }
            }
            i += 1;
        }
    } else {
        let ls = line_start(text, cursor);
        let mut i = cursor;
        while i > ls {
            i -= 1;
            if text[i] == ch {
                found += 1;
                if found == count {
                    return Some(i);
                }
            }
        }
    }
    None
}

/// Where a *bare* find motion parks the caret given the matched char index `m`.
/// `f`/`F` land on the char; `t`/`T` stop one cell short of it.
pub(super) fn find_motion_target(m: usize, kind: FindKind) -> usize {
    match kind {
        FindKind::Find | FindKind::FindBack => m,
        FindKind::Till => m.saturating_sub(1),
        FindKind::TillBack => m + 1,
    }
}

/// Charwise `[start, end)` an operator spans for a find motion to matched char
/// index `m`. Forward motions (`f`/`t`) are *inclusive* of the landing cell, so
/// `df` covers the char and `dt` stops before it; backward motions run up to
/// (not including) the cursor cell.
pub(super) fn find_operator_range(cursor: usize, m: usize, kind: FindKind) -> (usize, usize) {
    match kind {
        FindKind::Find => (cursor, m + 1),
        FindKind::Till => (cursor, m),
        FindKind::FindBack => (m, cursor),
        FindKind::TillBack => (m + 1, cursor),
    }
}

/// Text-object selectors and their delimiter geometry.
#[derive(Clone, Copy)]
pub(super) enum TextObjectKind {
    Word,
    /// Distinct open/close delimiter pair.
    Delim(char, char),
    /// Symmetric quote (`"`, `'`, `` ` ``).
    Quote(char),
}

/// Map a text-object selector key to its kind. `b`/`B` alias the round/curly
/// pairs (vim convention).
pub(super) fn text_object_kind(key: &str) -> Option<TextObjectKind> {
    Some(match key {
        "w" => TextObjectKind::Word,
        "(" | ")" | "b" => TextObjectKind::Delim('(', ')'),
        "{" | "}" | "B" => TextObjectKind::Delim('{', '}'),
        "[" | "]" => TextObjectKind::Delim('[', ']'),
        "<" | ">" => TextObjectKind::Delim('<', '>'),
        "\"" => TextObjectKind::Quote('"'),
        "'" => TextObjectKind::Quote('\''),
        "`" => TextObjectKind::Quote('`'),
        _ => return None,
    })
}

/// Compute the charwise `[start, end)` range for a text object. `around`
/// includes the delimiters / trailing whitespace; otherwise "inside" only.
pub(super) fn text_object_range(
    text: &[char],
    cursor: usize,
    kind: TextObjectKind,
    around: bool,
) -> Option<(usize, usize)> {
    match kind {
        TextObjectKind::Word => Some(word_object(text, cursor, around)),
        TextObjectKind::Delim(open, close) => {
            let (op, cp) = find_pair(text, cursor, open, close)?;
            Some(if around { (op, cp + 1) } else { (op + 1, cp) })
        }
        TextObjectKind::Quote(q) => {
            let (a, b) = find_quote(text, cursor, q)?;
            Some(if around { (a, b + 1) } else { (a + 1, b) })
        }
    }
}

/// `iw`/`aw` range. Inner = the run (whitespace or non-whitespace) under the
/// cursor. Around = plus trailing whitespace, or leading whitespace if there's
/// no trailing.
pub(super) fn word_object(text: &[char], cursor: usize, around: bool) -> (usize, usize) {
    let n = text.len();
    if n == 0 {
        return (0, 0);
    }
    let cur = cursor.min(n - 1);
    let ws = text[cur].is_whitespace();
    let mut start = cur;
    while start > 0 && text[start - 1].is_whitespace() == ws {
        start -= 1;
    }
    let mut last = cur;
    while last + 1 < n && text[last + 1].is_whitespace() == ws {
        last += 1;
    }
    let mut end = last + 1;
    if around {
        let mut te = end;
        while te < n && text[te].is_whitespace() {
            te += 1;
        }
        if te > end {
            end = te;
        } else {
            while start > 0 && text[start - 1].is_whitespace() {
                start -= 1;
            }
        }
    }
    (start, end)
}

/// Find the delimiter pair enclosing (or touching) `cursor`. Returns the
/// inclusive char indices of the matching open and close delimiters, honoring
/// nesting.
pub(super) fn find_pair(
    text: &[char],
    cursor: usize,
    open: char,
    close: char,
) -> Option<(usize, usize)> {
    let n = text.len();
    if n == 0 {
        return None;
    }
    let cur = cursor.min(n - 1);
    let open_pos = if text[cur] == open {
        cur
    } else {
        // Walk left, matching nested pairs, to find the enclosing open.
        let mut depth = 0i32;
        let mut i = cur;
        let mut found = None;
        while i > 0 {
            i -= 1;
            if text[i] == close {
                depth += 1;
            } else if text[i] == open {
                if depth == 0 {
                    found = Some(i);
                    break;
                }
                depth -= 1;
            }
        }
        found?
    };
    // Walk right for the matching close.
    let mut depth = 0i32;
    let mut j = open_pos + 1;
    while j < n {
        if text[j] == open {
            depth += 1;
        } else if text[j] == close {
            if depth == 0 {
                return Some((open_pos, j));
            }
            depth -= 1;
        }
        j += 1;
    }
    None
}

/// Find the quote pair on the cursor's line. Quotes are matched sequentially
/// left-to-right; returns the first pair whose closing quote is at/after the
/// cursor (so the cursor is inside it, or it's the next quoted span).
pub(super) fn find_quote(text: &[char], cursor: usize, q: char) -> Option<(usize, usize)> {
    let ls = line_start(text, cursor);
    let le = line_end(text, cursor);
    let positions: Vec<usize> = (ls..le).filter(|&i| text[i] == q).collect();
    for pair in positions.chunks(2) {
        if let [a, b] = *pair {
            if cursor <= b {
                return Some((a, b));
            }
        }
    }
    None
}

/// Remove `[start, end)`, returning the new buffer and the resting cursor
/// (clamped to the range start).
pub(super) fn remove_range(text: &[char], start: usize, end: usize) -> (Vec<char>, usize) {
    let mut v = text.to_vec();
    let start = start.min(v.len());
    let end = end.min(v.len());
    if start < end {
        v.drain(start..end);
    }
    let c = start.min(v.len());
    (v, c)
}

/// Keep a NORMAL-mode block cursor on a real character after deletion. When a
/// deletion leaves the cursor at end-of-line/end-of-buffer, native Vim steps
/// left within that line; otherwise the collapsed EOL caret makes the next
/// repeated edit operate on an empty range forever.
pub(super) fn clamp_normal_cursor(text: &[char], cursor: usize) -> usize {
    let cursor = cursor.min(text.len());
    let at_eol = cursor >= text.len() || text[cursor] == '\n';
    if at_eol && cursor > line_start(text, cursor) {
        cursor - 1
    } else {
        cursor
    }
}

/// Delete whole lines `[ls, le]` where `le` is the end (exclusive of the final
/// newline) of the last line to remove. Mirrors vim `dd`/`Ndd`.
pub(super) fn delete_lines(text: &[char], ls: usize, le: usize) -> (Vec<char>, usize) {
    let mut v = text.to_vec();
    let le = le.min(v.len());
    if le < v.len() {
        // Include the trailing newline so the line fully disappears.
        v.drain(ls..=le);
    } else if ls > 0 {
        // Last line(s): also drop the newline that precedes the block.
        v.drain(ls - 1..le);
    } else {
        // Whole buffer: clear it.
        v.drain(ls..le);
    }
    let c = line_start(&v, ls.min(v.len()));
    (v, c)
}

pub(super) fn open_line_below(text: &[char], cursor: usize) -> (Vec<char>, usize) {
    let le = line_end(text, cursor);
    let mut v = text.to_vec();
    v.insert(le, '\n');
    (v, le + 1)
}

pub(super) fn open_line_above(text: &[char], cursor: usize) -> (Vec<char>, usize) {
    let ls = line_start(text, cursor);
    let mut v = text.to_vec();
    v.insert(ls, '\n');
    (v, ls)
}

/// Replace the char under the cursor (never a newline). Cursor stays.
pub(super) fn replace_char(text: &[char], cursor: usize, ch: char) -> Vec<char> {
    let mut v = text.to_vec();
    if cursor < v.len() && v[cursor] != '\n' {
        v[cursor] = ch;
    }
    v
}

/// Toggle the case of the char under the cursor and advance one cell (clamped
/// to the line). Non-letters are left unchanged but still advance.
pub(super) fn toggle_case(text: &[char], cursor: usize) -> (Vec<char>, usize) {
    let mut v = text.to_vec();
    if cursor < v.len() && v[cursor] != '\n' {
        let c = v[cursor];
        let swapped = if c.is_lowercase() {
            c.to_uppercase().next().unwrap_or(c)
        } else if c.is_uppercase() {
            c.to_lowercase().next().unwrap_or(c)
        } else {
            c
        };
        v[cursor] = swapped;
        let le = line_end(&v, cursor);
        let c = (cursor + 1).min(le);
        return (v, c);
    }
    (v, cursor)
}

/// Paste the register relative to the cursor. Charwise pastes after/before the
/// cursor cell; linewise inserts whole line(s) below/above. Returns the new
/// buffer and resting cursor.
pub(super) fn paste(
    text: &[char],
    cursor: usize,
    reg: &Register,
    after: bool,
) -> (Vec<char>, usize) {
    if reg.text.is_empty() {
        return (text.to_vec(), cursor);
    }
    let ins: Vec<char> = reg.text.chars().collect();
    let mut v = text.to_vec();
    if reg.linewise {
        if after {
            let le = line_end(&v, cursor);
            let mut seq = vec!['\n'];
            seq.extend(ins.iter().copied());
            v.splice(le..le, seq);
            // The splice always lengthens the buffer, so `le + 1` (start of the
            // pasted line) is in range.
            (v, le + 1)
        } else {
            let ls = line_start(&v, cursor);
            let mut seq = ins.clone();
            seq.push('\n');
            v.splice(ls..ls, seq);
            (v, ls)
        }
    } else {
        let at = if after {
            (cursor + 1).min(v.len())
        } else {
            cursor
        };
        v.splice(at..at, ins.iter().copied());
        let c = (at + ins.len()).saturating_sub(1).max(at);
        (v, c)
    }
}
