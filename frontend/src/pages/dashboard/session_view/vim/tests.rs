use super::*;

fn chars(s: &str) -> Vec<char> {
    s.chars().collect()
}

fn s(v: &[char]) -> String {
    v.iter().collect()
}

#[test]
fn line_boundaries() {
    let t = chars("ab\ncd");
    assert_eq!(line_start(&t, 4), 3);
    assert_eq!(line_end(&t, 4), 5);
    assert_eq!(line_start(&t, 1), 0);
    assert_eq!(line_end(&t, 1), 2);
}

#[test]
fn first_non_blank_skips_leading_ws() {
    let t = chars("  hi\nx");
    assert_eq!(first_non_blank(&t, 3), 2);
    // All-blank line clamps to line end.
    let t2 = chars("   ");
    assert_eq!(first_non_blank(&t2, 1), 3);
}

#[test]
fn horizontal_motions() {
    let t = chars("hello");
    assert_eq!(line_start(&t, 3), 0);
    assert_eq!(line_end(&t, 3), 5);
}

#[test]
fn vertical_motions_preserve_column() {
    let t = chars("abcd\nef\nghij");
    assert_eq!(line_down(&t, 3), 7);
    assert_eq!(line_up(&t, 9), 6);
    assert_eq!(line_up(&t, 2), 2);
}

#[test]
fn word_motions() {
    let t = chars("foo bar  baz");
    assert_eq!(next_word(&t, 0), 4);
    assert_eq!(next_word(&t, 4), 9);
    assert_eq!(prev_word(&t, 9), 4);
    assert_eq!(prev_word(&t, 4), 0);
}

#[test]
fn end_of_word_motion() {
    let t = chars("foo bar");
    assert_eq!(end_of_word(&t, 0), 2); // -> last char of "foo"
    assert_eq!(end_of_word(&t, 2), 6); // -> last char of "bar"
    assert_eq!(end_of_word(&t, 6), 6); // at buffer end, stays
}

/// `x` deletes the range `[cursor, cursor+1)` via `remove_range` (the same
/// path `handle_normal` takes).
#[test]
fn x_deletes_char_under_cursor() {
    let (v, c) = remove_range(&chars("abc"), 1, 2);
    assert_eq!(s(&v), "ac");
    assert_eq!(c, 1);
    // At end of buffer the range is empty -> no-op.
    let (v, c) = remove_range(&chars("ab"), 2, 3);
    assert_eq!(s(&v), "ab");
    assert_eq!(c, 2);
}

#[test]
fn repeated_x_at_end_of_line_steps_left_and_keeps_deleting() {
    let mut text = chars("abcdef");
    let mut cursor = 5;
    for _ in 0..3 {
        (text, cursor) = remove_range(&text, cursor, cursor + 1);
        cursor = clamp_normal_cursor(&text, cursor);
    }
    assert_eq!(s(&text), "abc");
    assert_eq!(cursor, 2);
}

#[test]
fn normal_cursor_clamp_does_not_cross_a_line_boundary() {
    let (text, cursor) = remove_range(&chars("abc\ndef"), 2, 3);
    assert_eq!(s(&text), "ab\ndef");
    assert_eq!(clamp_normal_cursor(&text, cursor), 1);
    // The start of the next/empty line never steps into the prior line.
    assert_eq!(clamp_normal_cursor(&text, 3), 3);
}

#[test]
fn normal_cursor_clamp_handles_empty_buffer_and_empty_line() {
    let (empty, cursor) = remove_range(&chars("x"), 0, 1);
    assert!(empty.is_empty());
    assert_eq!(clamp_normal_cursor(&empty, cursor), 0);
    assert_eq!(clamp_normal_cursor(&chars("\nnext"), 0), 0);
}

#[test]
fn normal_cursor_clamp_keeps_dollar_motion_on_last_character() {
    let text = chars("ab\ncd");
    assert_eq!(clamp_normal_cursor(&text, line_end(&text, 0)), 1);
    assert_eq!(clamp_normal_cursor(&text, line_end(&text, 3)), 4);
}

#[test]
fn deleting_last_line_places_cursor_on_remaining_text() {
    let text = chars("first\nlast");
    let (remaining, cursor) = delete_lines(&text, 6, text.len());
    assert_eq!(s(&remaining), "first");
    assert_eq!(clamp_normal_cursor(&remaining, cursor), 0);
}

/// `dw` = operator-motion range over `w`, then `remove_range`.
#[test]
fn dw_deletes_to_next_word() {
    let t = chars("foo bar");
    let (start, end) = operator_motion_range("w", &t, 0).unwrap();
    let (v, c) = remove_range(&t, start, end);
    assert_eq!(s(&v), "bar");
    assert_eq!(c, 0);
}

/// `dd` on a middle line drops the line and its trailing newline.
#[test]
fn dd_deletes_middle_line_with_trailing_newline() {
    let t = chars("a\nb\nc");
    let ls = line_start(&t, 2);
    let le = line_end(&t, 2);
    let (v, c) = delete_lines(&t, ls, le);
    assert_eq!(s(&v), "a\nc");
    assert_eq!(c, 2);
}

#[test]
fn dd_deletes_last_line_with_preceding_newline() {
    let t = chars("a\nb");
    let ls = line_start(&t, 2);
    let le = line_end(&t, 2);
    let (v, _c) = delete_lines(&t, ls, le);
    assert_eq!(s(&v), "a");
}

#[test]
fn dd_clears_only_line() {
    let t = chars("abc");
    let (v, c) = delete_lines(&t, line_start(&t, 1), line_end(&t, 1));
    assert_eq!(s(&v), "");
    assert_eq!(c, 0);
}

#[test]
fn delete_multiple_lines() {
    let t = chars("a\nb\nc\nd");
    // Delete 2 lines starting at line 0 (ls=0), le = end of 2nd line (=3).
    let ls = line_start(&t, 0);
    let mut le = line_end(&t, 0);
    le = line_end(&t, le + 1);
    let (v, c) = delete_lines(&t, ls, le);
    assert_eq!(s(&v), "c\nd");
    assert_eq!(c, 0);
}

#[test]
fn o_and_upper_o_insert_newlines() {
    let (v, c) = open_line_below(&chars("ab\ncd"), 1);
    assert_eq!(s(&v), "ab\n\ncd");
    assert_eq!(c, 3);
    let (v, c) = open_line_above(&chars("ab\ncd"), 4);
    assert_eq!(s(&v), "ab\n\ncd");
    assert_eq!(c, 3);
}

// --- text objects: word ---

#[test]
fn inner_word_selects_run_under_cursor() {
    let t = chars("foo bar baz");
    assert_eq!(word_object(&t, 5, false), (4, 7)); // "bar"
                                                   // on whitespace -> the whitespace run
    assert_eq!(word_object(&t, 3, false), (3, 4));
}

#[test]
fn around_word_includes_trailing_whitespace() {
    let t = chars("foo bar baz");
    // aw on "bar" includes the trailing space -> [4,8)
    assert_eq!(word_object(&t, 5, true), (4, 8));
}

#[test]
fn around_word_includes_leading_ws_when_no_trailing() {
    let t = chars("foo bar");
    // aw on "bar" (no trailing ws) grabs the leading space -> [3,7)
    assert_eq!(word_object(&t, 5, true), (3, 7));
}

#[test]
fn text_object_word_via_range() {
    let t = chars("foo bar");
    assert_eq!(
        text_object_range(&t, 5, TextObjectKind::Word, false),
        Some((4, 7))
    );
}

// --- text objects: delimiters ---

#[test]
fn find_pair_parens_simple() {
    let t = chars("a(bc)d");
    assert_eq!(find_pair(&t, 3, '(', ')'), Some((1, 4)));
    // cursor on the open delimiter
    assert_eq!(find_pair(&t, 1, '(', ')'), Some((1, 4)));
    // cursor on the close delimiter
    assert_eq!(find_pair(&t, 4, '(', ')'), Some((1, 4)));
}

#[test]
fn find_pair_respects_nesting() {
    let t = chars("(a(b)c)");
    // inner cursor at 'b' (index 3) -> innermost pair (2,4)
    assert_eq!(find_pair(&t, 3, '(', ')'), Some((2, 4)));
    // cursor at 'a' (index 1) -> outer pair (0,6)
    assert_eq!(find_pair(&t, 1, '(', ')'), Some((0, 6)));
}

#[test]
fn inside_vs_around_delimiters() {
    let t = chars("x{ab}y");
    // i{ -> "ab" = [2,4)
    assert_eq!(
        text_object_range(&t, 3, TextObjectKind::Delim('{', '}'), false),
        Some((2, 4))
    );
    // a{ -> "{ab}" = [1,5)
    assert_eq!(
        text_object_range(&t, 3, TextObjectKind::Delim('{', '}'), true),
        Some((1, 5))
    );
}

#[test]
fn brackets_and_angles() {
    let t = chars("[hi] <yo>");
    assert_eq!(find_pair(&t, 2, '[', ']'), Some((0, 3)));
    assert_eq!(find_pair(&t, 6, '<', '>'), Some((5, 8)));
}

#[test]
fn delimiter_aliases_b_and_upper_b() {
    assert!(matches!(
        text_object_kind("b"),
        Some(TextObjectKind::Delim('(', ')'))
    ));
    assert!(matches!(
        text_object_kind("B"),
        Some(TextObjectKind::Delim('{', '}'))
    ));
}

// --- text objects: quotes ---

#[test]
fn find_quote_on_line() {
    let t = chars("say \"hi there\" ok");
    // cursor inside the quotes
    assert_eq!(find_quote(&t, 7, '"'), Some((4, 13)));
}

#[test]
fn inside_vs_around_quotes() {
    let t = chars("a'bc'd");
    assert_eq!(
        text_object_range(&t, 2, TextObjectKind::Quote('\''), false),
        Some((2, 4))
    );
    assert_eq!(
        text_object_range(&t, 2, TextObjectKind::Quote('\''), true),
        Some((1, 5))
    );
}

#[test]
fn quote_before_cursor_picks_next_pair() {
    let t = chars("x \"y\"");
    // cursor before the quotes -> next pair
    assert_eq!(find_quote(&t, 0, '"'), Some((2, 4)));
}

// --- operators over ranges (remove_range mirrors edit_range's math) ---

#[test]
fn remove_range_deletes_and_rests_cursor_at_start() {
    let (v, c) = remove_range(&chars("hello world"), 0, 6);
    assert_eq!(s(&v), "world");
    assert_eq!(c, 0);
}

#[test]
fn diw_removes_inner_word() {
    let t = chars("foo bar baz");
    let (start, end) = text_object_range(&t, 5, TextObjectKind::Word, false).unwrap();
    let (v, c) = remove_range(&t, start, end);
    assert_eq!(s(&v), "foo  baz");
    assert_eq!(c, 4);
}

#[test]
fn ci_paren_removes_inner() {
    let t = chars("f(arg)");
    let (start, end) = text_object_range(&t, 3, TextObjectKind::Delim('(', ')'), false).unwrap();
    let (v, c) = remove_range(&t, start, end);
    assert_eq!(s(&v), "f()");
    assert_eq!(c, 2);
}

#[test]
fn operator_motion_ranges() {
    let t = chars("foo bar");
    assert_eq!(operator_motion_range("w", &t, 0), Some((0, 4)));
    assert_eq!(operator_motion_range("$", &t, 0), Some((0, 7)));
    assert_eq!(operator_motion_range("e", &t, 0), Some((0, 3)));
}

// --- find-character motions (f/F/t/T) ---

#[test]
fn find_char_forward_and_backward() {
    let t = chars("a.b.c");
    // forward from 0: first '.' at 1, second '.' at 3
    assert_eq!(find_char_match(&t, 0, '.', FindKind::Find, 1), Some(1));
    assert_eq!(find_char_match(&t, 0, '.', FindKind::Find, 2), Some(3));
    // backward from end: first '.' going left is at 3
    assert_eq!(find_char_match(&t, 4, '.', FindKind::FindBack, 1), Some(3));
    assert_eq!(find_char_match(&t, 4, '.', FindKind::FindBack, 2), Some(1));
}

#[test]
fn find_char_is_line_local() {
    let t = chars("ab\nx.y");
    // searching forward from line 1's start must not cross into line 2
    assert_eq!(find_char_match(&t, 0, '.', FindKind::Find, 1), None);
    // but within line 2 it finds it
    assert_eq!(find_char_match(&t, 3, '.', FindKind::Find, 1), Some(4));
}

#[test]
fn find_char_excludes_cursor_cell() {
    // `f` on the char under the cursor must skip it and find the *next* one.
    let t = chars(".a.");
    assert_eq!(find_char_match(&t, 0, '.', FindKind::Find, 1), Some(2));
    assert_eq!(find_char_match(&t, 0, '.', FindKind::Find, 2), None);
}

#[test]
fn find_motion_targets() {
    // matched char at index 5
    assert_eq!(find_motion_target(5, FindKind::Find), 5);
    assert_eq!(find_motion_target(5, FindKind::Till), 4);
    assert_eq!(find_motion_target(5, FindKind::FindBack), 5);
    assert_eq!(find_motion_target(5, FindKind::TillBack), 6);
}

/// `dt.` deletes up to (not including) the '.'; `df.` includes it.
#[test]
fn find_operator_ranges_forward() {
    let t = chars("foo.bar");
    // cursor at 0, match '.' at 3
    let m = find_char_match(&t, 0, '.', FindKind::Till, 1).unwrap();
    let (s0, e0) = find_operator_range(0, m, FindKind::Till);
    let (v, _) = remove_range(&t, s0, e0);
    assert_eq!(s(&v), ".bar"); // dt. leaves the '.'

    let m = find_char_match(&t, 0, '.', FindKind::Find, 1).unwrap();
    let (s1, e1) = find_operator_range(0, m, FindKind::Find);
    let (v, _) = remove_range(&t, s1, e1);
    assert_eq!(s(&v), "bar"); // df. eats the '.'
}

/// `dT`/`dF` delete backward from the cursor.
#[test]
fn find_operator_ranges_backward() {
    let t = chars("foo.bar");
    // cursor at 6 (the trailing 'r'), match '.' at 3
    let m = find_char_match(&t, 6, '.', FindKind::FindBack, 1).unwrap();
    assert_eq!(m, 3);
    let (s0, e0) = find_operator_range(6, m, FindKind::FindBack);
    let (v, _) = remove_range(&t, s0, e0);
    assert_eq!(s(&v), "foor"); // dF. removes ".ba"

    let (s1, e1) = find_operator_range(6, m, FindKind::TillBack);
    let (v, _) = remove_range(&t, s1, e1);
    assert_eq!(s(&v), "foo.r"); // dT. removes "ba", keeps the '.'
}

#[test]
fn find_char_no_match_returns_none() {
    let t = chars("hello");
    assert_eq!(find_char_match(&t, 0, 'z', FindKind::Find, 1), None);
    assert_eq!(find_char_match(&t, 4, 'z', FindKind::FindBack, 1), None);
}

// --- replace / toggle-case ---

#[test]
fn replace_char_swaps_one() {
    let v = replace_char(&chars("cat"), 0, 'b');
    assert_eq!(s(&v), "bat");
    // never replaces a newline
    let v = replace_char(&chars("a\nb"), 1, 'x');
    assert_eq!(s(&v), "a\nb");
}

#[test]
fn toggle_case_advances() {
    let (v, c) = toggle_case(&chars("aBc"), 0);
    assert_eq!(s(&v), "ABc");
    assert_eq!(c, 1);
    let (v, c) = toggle_case(&chars("aBc"), 1);
    assert_eq!(s(&v), "abc");
    assert_eq!(c, 2);
}

#[test]
fn toggle_case_at_line_end_stays() {
    let (v, c) = toggle_case(&chars("ab"), 1);
    assert_eq!(s(&v), "aB");
    assert_eq!(c, 2); // advanced to line end
}

// --- paste ---

#[test]
fn charwise_paste_after_and_before() {
    let reg = Register {
        text: "XY".into(),
        linewise: false,
    };
    let (v, c) = paste(&chars("ab"), 0, &reg, true);
    assert_eq!(s(&v), "aXYb");
    assert_eq!(c, 2); // on last pasted char 'Y'
    let (v, c) = paste(&chars("ab"), 0, &reg, false);
    assert_eq!(s(&v), "XYab");
    assert_eq!(c, 1);
}

#[test]
fn linewise_paste_below_and_above() {
    let reg = Register {
        text: "new".into(),
        linewise: true,
    };
    let (v, c) = paste(&chars("a\nb"), 0, &reg, true);
    assert_eq!(s(&v), "a\nnew\nb");
    assert_eq!(c, 2); // start of pasted line
    let (v, c) = paste(&chars("a\nb"), 0, &reg, false);
    assert_eq!(s(&v), "new\na\nb");
    assert_eq!(c, 0);
}

#[test]
fn empty_register_paste_is_noop() {
    let reg = Register::default();
    let (v, c) = paste(&chars("ab"), 1, &reg, true);
    assert_eq!(s(&v), "ab");
    assert_eq!(c, 1);
}

// --- undo stack ---

#[test]
fn undo_stack_push_pop_lifo() {
    let mut st = VimState::default();
    st.push_undo("one", 0);
    st.push_undo("two", 1);
    assert_eq!(st.pop_undo(), Some(("two".to_string(), 1)));
    assert_eq!(st.pop_undo(), Some(("one".to_string(), 0)));
    assert_eq!(st.pop_undo(), None);
}

#[test]
fn undo_stack_is_bounded() {
    let mut st = VimState::default();
    for i in 0..(UNDO_LIMIT + 10) {
        st.push_undo(&format!("{i}"), i);
    }
    assert_eq!(st.undo.len(), UNDO_LIMIT);
    // Oldest entries were dropped; the most recent survives on top.
    assert_eq!(
        st.pop_undo(),
        Some(((UNDO_LIMIT + 9).to_string(), UNDO_LIMIT + 9))
    );
}

#[test]
fn count_accumulation_via_take() {
    let mut st = VimState {
        count: Some(2),
        ..Default::default()
    };
    assert_eq!(st.take_count(), 2);
    assert_eq!(st.take_count(), 1); // default after clear
}

#[test]
fn utf16_roundtrip_with_astral() {
    let t = chars("a😀b");
    assert_eq!(char_idx_to_utf16(&t, 0), 0);
    assert_eq!(char_idx_to_utf16(&t, 1), 1);
    assert_eq!(char_idx_to_utf16(&t, 2), 3);
    assert_eq!(char_idx_to_utf16(&t, 3), 4);
    assert_eq!(utf16_to_char_idx(&t, 3), 2);
    assert_eq!(utf16_to_char_idx(&t, 1), 1);
}

// --- #1617: counted x/s and h stay within the current line -------------

#[test]
fn counted_x_clamped_to_line_end() {
    // "ab\ncd", cursor at 1 (b), count 5 would reach past newline if not clamped.
    let t = chars("ab\ncd");
    // cursor 1, line_end 2, count 5 -> range [1,2) leaves "\ncd" intact.
    assert_eq!(counted_delete_range(&t, 1, 5), (1, 2));
    let (v, c) = remove_range(&t, 1, 2);
    assert_eq!(s(&v), "a\ncd");
    assert_eq!(c, 1);
    // Single-char `x` at end of line is still valid (deletes 'b').
    assert_eq!(counted_delete_range(&t, 1, 1), (1, 2));
    // At newline itself, nothing to delete on this line.
    assert_eq!(counted_delete_range(&t, 2, 3), (2, 2));
}

#[test]
fn counted_x_on_last_line_clamped_to_buffer_end() {
    let t = chars("hello");
    // cursor 3, no newline, count 10 -> clamps to buffer end, not past it.
    assert_eq!(counted_delete_range(&t, 3, 10), (3, 5));
    assert_eq!(counted_delete_range(&t, 3, 1), (3, 4));
}

#[test]
fn h_at_column_zero_stays() {
    let t = chars("ab\ncd");
    // Line 2 starts at 3.
    assert_eq!(simple_motion_target("h", &t, 3), Some(3));
    assert_eq!(simple_motion_target("h", &t, 0), Some(0));
    // One char in, h steps left within the line.
    assert_eq!(simple_motion_target("h", &t, 4), Some(3));
}

#[test]
fn h_with_count_stays_within_line() {
    let t = chars("ab\ncdef");
    // cursor at 5 (e on second line "cdef", ls=3), count 10 via repeated h
    let mut target = 5;
    for _ in 0..10 {
        target = simple_motion_target("h", &t, target).unwrap();
    }
    assert_eq!(target, 3); // floored at line_start, never -1 into "ab"
}

#[test]
fn dh_at_column_zero_is_noop() {
    let t = chars("ab\ncd");
    assert_eq!(operator_motion_range("h", &t, 3), Some((3, 3)));
    let (start, end) = operator_motion_range("h", &t, 3).unwrap();
    let (v, c) = remove_range(&t, start, end);
    assert_eq!(s(&v), "ab\ncd");
    assert_eq!(c, 3);
    // One char in, dh deletes the char before cursor.
    assert_eq!(operator_motion_range("h", &t, 4), Some((3, 4)));
    let (v, c) = remove_range(&t, 3, 4);
    assert_eq!(s(&v), "ab\nd");
    assert_eq!(c, 3);
}

#[test]
fn counted_h_via_operator_motion_never_crosses_line() {
    // Mirrors the simple-motion count loop but through the operator path:
    // `d3h` at column 1 of second line should only delete to line_start.
    let t = chars("ab\ncde");
    // cursor at 4 (d), ls=3, so h range is [3,4); repeated application
    // for count=3 should not walk into previous line's '\n'.
    let ls = line_start(&t, 4);
    assert_eq!(ls, 3);
    // Simulate counted `3h` as three h steps: h clamped each time.
    let mut cur = 4;
    for _ in 0..3 {
        cur = simple_motion_target("h", &t, cur).unwrap();
    }
    assert_eq!(cur, 3);
}
