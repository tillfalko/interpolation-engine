use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorState {
    pub row: usize,
    pub col: usize,
    pub wrap_pending: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstOutputAction {
    Printable,
    NewlineOrCarriageReturn,
    None,
}

pub fn first_output_action(text: &str) -> FirstOutputAction {
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' | '\r' => return FirstOutputAction::NewlineOrCarriageReturn,
            '\x1b' => skip_ansi_escape(&mut chars),
            _ => {
                if UnicodeWidthStr::width(ch.encode_utf8(&mut [0; 4])) > 0 {
                    return FirstOutputAction::Printable;
                }
            }
        }
    }
    FirstOutputAction::None
}

pub fn advance_output_cursor(
    initial: CursorState,
    text: &str,
    width: usize,
    bottom_row: usize,
) -> CursorState {
    let mut row = initial.row;
    let mut col = initial.col;
    let mut wrap_pending = initial.wrap_pending;
    let width = width.max(1);
    let advance_line = |row: &mut usize| {
        if *row < bottom_row {
            *row += 1;
        }
    };
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' => {
                advance_line(&mut row);
                col = 0;
                wrap_pending = false;
            }
            '\r' => {
                if matches!(chars.peek(), Some('\n')) {
                    chars.next();
                }
                advance_line(&mut row);
                col = 0;
                wrap_pending = false;
            }
            '\x1b' => skip_ansi_escape(&mut chars),
            _ => {
                let mut utf8 = [0u8; 4];
                let glyph = ch.encode_utf8(&mut utf8);
                let glyph_width = UnicodeWidthStr::width(glyph);
                if glyph_width == 0 {
                    continue;
                }
                if wrap_pending {
                    advance_line(&mut row);
                    col = 0;
                    wrap_pending = false;
                }
                if glyph_width > width {
                    col = 0;
                    wrap_pending = false;
                    continue;
                }
                if col + glyph_width > width {
                    advance_line(&mut row);
                    col = 0;
                }
                if col + glyph_width == width {
                    col = width.saturating_sub(1);
                    wrap_pending = true;
                } else {
                    col += glyph_width;
                }
            }
        }
    }
    CursorState {
        row,
        col: col.min(width.saturating_sub(1)),
        wrap_pending,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedLayout {
    rendered: String,
    cursor_positions: Vec<(usize, usize)>,
}

impl WrappedLayout {
    pub fn rendered(&self) -> &str {
        &self.rendered
    }

    pub fn cursor_position(&self, cursor: usize) -> (usize, usize) {
        let idx = cursor.min(self.cursor_positions.len().saturating_sub(1));
        self.cursor_positions[idx]
    }

    pub fn rows(&self) -> usize {
        self.cursor_position(self.cursor_positions.len().saturating_sub(1))
            .0
            .saturating_add(1)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WordWrapStream {
    pending_prefix: String,
    pending_word: String,
    pending_word_width: usize,
    col: usize,
}

impl WordWrapStream {
    pub fn push(&mut self, text: &str, width: usize) -> String {
        let width = width.max(1);
        let mut out = String::new();
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\x1b' => {
                    let escape = collect_ansi_escape(&mut chars);
                    if self.pending_word.is_empty() {
                        self.pending_prefix.push('\x1b');
                        self.pending_prefix.push_str(&escape);
                    } else {
                        self.pending_word.push('\x1b');
                        self.pending_word.push_str(&escape);
                    }
                }
                '\r' => {
                    if matches!(chars.peek(), Some('\n')) {
                        chars.next();
                    }
                    flush_stream_word(
                        &mut self.pending_word,
                        &mut self.pending_word_width,
                        &mut self.col,
                        width,
                        &mut out,
                    );
                    flush_stream_prefix(&mut self.pending_prefix, &mut out);
                    out.push('\n');
                    self.col = 0;
                }
                '\n' => {
                    flush_stream_word(
                        &mut self.pending_word,
                        &mut self.pending_word_width,
                        &mut self.col,
                        width,
                        &mut out,
                    );
                    flush_stream_prefix(&mut self.pending_prefix, &mut out);
                    out.push('\n');
                    self.col = 0;
                }
                _ if ch.is_whitespace() => {
                    flush_stream_word(
                        &mut self.pending_word,
                        &mut self.pending_word_width,
                        &mut self.col,
                        width,
                        &mut out,
                    );
                    flush_stream_prefix(&mut self.pending_prefix, &mut out);
                    emit_stream_separator(ch, &mut self.col, width, &mut out);
                }
                _ => {
                    if is_cjk_break_char(ch) {
                        flush_stream_word(
                            &mut self.pending_word,
                            &mut self.pending_word_width,
                            &mut self.col,
                            width,
                            &mut out,
                        );
                        flush_stream_prefix(&mut self.pending_prefix, &mut out);
                        emit_stream_printable(ch, &mut self.col, width, &mut out);
                        continue;
                    }
                    if !self.pending_prefix.is_empty() {
                        self.pending_word.push_str(&self.pending_prefix);
                        self.pending_prefix.clear();
                    }
                    self.pending_word.push(ch);
                    self.pending_word_width += char_width(ch);
                }
            }
        }
        out
    }

    pub fn flush(&mut self, width: usize) -> String {
        let width = width.max(1);
        let mut out = String::new();
        flush_stream_word(
            &mut self.pending_word,
            &mut self.pending_word_width,
            &mut self.col,
            width,
            &mut out,
        );
        flush_stream_prefix(&mut self.pending_prefix, &mut out);
        out
    }
}

pub fn layout_text_wordwise(text: &str, width: usize) -> WrappedLayout {
    let width = width.max(1);
    let mut rendered = String::new();
    let mut positions = vec![(0usize, 0usize); text.len().saturating_add(1)];
    let mut row = 0usize;
    let mut col = 0usize;
    let mut pending_word: Vec<(usize, char)> = Vec::new();
    positions[0] = (0, 0);

    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '\r' => {
                if let Some((next_idx, '\n')) = chars.peek().copied() {
                    flush_layout_word(
                        &mut pending_word,
                        &mut rendered,
                        &mut positions,
                        &mut row,
                        &mut col,
                        width,
                    );
                    positions[idx] = cursor_position_for_layout(row, col, width);
                    rendered.push('\n');
                    row = row.saturating_add(1);
                    col = 0;
                    positions[next_idx] = cursor_position_for_layout(row, col, width);
                    chars.next();
                } else {
                    flush_layout_word(
                        &mut pending_word,
                        &mut rendered,
                        &mut positions,
                        &mut row,
                        &mut col,
                        width,
                    );
                    positions[idx] = cursor_position_for_layout(row, col, width);
                    rendered.push('\n');
                    row = row.saturating_add(1);
                    col = 0;
                }
            }
            '\n' => {
                flush_layout_word(
                    &mut pending_word,
                    &mut rendered,
                    &mut positions,
                    &mut row,
                    &mut col,
                    width,
                );
                positions[idx] = cursor_position_for_layout(row, col, width);
                rendered.push('\n');
                row = row.saturating_add(1);
                col = 0;
            }
            '\x1b' => {
                // Pass terminal escapes (SGR colors, kitty graphics) through verbatim and
                // zero-width: emit the current word first to keep order, then the whole escape,
                // so its bytes are neither shown as text nor counted toward wrapping. Without
                // this, a kitty image in a choice option prints as its raw base64 payload.
                flush_layout_word(
                    &mut pending_word,
                    &mut rendered,
                    &mut positions,
                    &mut row,
                    &mut col,
                    width,
                );
                positions[idx] = cursor_position_for_layout(row, col, width);
                rendered.push('\x1b');
                // Collect the rest of the escape from this char_indices iterator (mirrors
                // `collect_ansi_escape`, which needs a plain Chars iterator).
                match chars.peek().map(|&(_, c)| c) {
                    Some('[') => {
                        rendered.push(chars.next().unwrap().1);
                        while let Some(&(_, c)) = chars.peek() {
                            rendered.push(chars.next().unwrap().1);
                            if ('\x40'..='\x7e').contains(&c) {
                                break;
                            }
                        }
                    }
                    Some(']') | Some('_') | Some('P') | Some('^') | Some('X') => {
                        rendered.push(chars.next().unwrap().1);
                        let mut prev_esc = false;
                        while let Some(&(_, c)) = chars.peek() {
                            rendered.push(chars.next().unwrap().1);
                            if c == '\x07' {
                                break;
                            }
                            if prev_esc && c == '\\' {
                                break;
                            }
                            prev_esc = c == '\x1b';
                        }
                    }
                    Some(_) => {
                        rendered.push(chars.next().unwrap().1);
                    }
                    None => {}
                }
            }
            _ if ch.is_whitespace() => {
                flush_layout_word(
                    &mut pending_word,
                    &mut rendered,
                    &mut positions,
                    &mut row,
                    &mut col,
                    width,
                );
                positions[idx] = cursor_position_for_layout(row, col, width);
                emit_layout_separator(ch, &mut rendered, &mut row, &mut col, width);
            }
            _ => pending_word.push((idx, ch)),
        }
    }

    flush_layout_word(
        &mut pending_word,
        &mut rendered,
        &mut positions,
        &mut row,
        &mut col,
        width,
    );
    positions[text.len()] = cursor_position_for_layout(row, col, width);

    WrappedLayout {
        rendered,
        cursor_positions: positions,
    }
}

fn cursor_position_for_layout(row: usize, col: usize, width: usize) -> (usize, usize) {
    if col >= width {
        (row.saturating_add(1), 0)
    } else {
        (row, col)
    }
}

fn flush_stream_word(
    pending_word: &mut String,
    pending_word_width: &mut usize,
    col: &mut usize,
    width: usize,
    out: &mut String,
) {
    if pending_word.is_empty() {
        return;
    }
    let word_width = *pending_word_width;
    if *col > 0 && word_width > width.saturating_sub((*col).min(width)) {
        out.push('\n');
        *col = 0;
    }
    let word = std::mem::take(pending_word);
    let mut chars = word.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            out.push('\x1b');
            out.push_str(&collect_ansi_escape(&mut chars));
        } else {
            emit_stream_printable(ch, col, width, out);
        }
    }
    *pending_word_width = 0;
}

fn flush_stream_prefix(pending_prefix: &mut String, out: &mut String) {
    if pending_prefix.is_empty() {
        return;
    }
    out.push_str(pending_prefix);
    pending_prefix.clear();
}

fn emit_stream_printable(ch: char, col: &mut usize, width: usize, out: &mut String) {
    let glyph_width = char_width(ch);
    if glyph_width == 0 {
        out.push(ch);
        return;
    }
    if *col >= width || *col + glyph_width > width {
        out.push('\n');
        *col = 0;
    }
    out.push(ch);
    *col += glyph_width;
}

fn emit_stream_separator(ch: char, col: &mut usize, width: usize, out: &mut String) {
    let glyph_width = char_width(ch);
    if glyph_width == 0 {
        out.push(ch);
        return;
    }
    if *col > 0 && (*col >= width || *col + glyph_width > width) {
        out.push('\n');
        *col = 0;
        return;
    }
    out.push(ch);
    *col += glyph_width;
}

fn flush_layout_word(
    pending_word: &mut Vec<(usize, char)>,
    rendered: &mut String,
    positions: &mut [(usize, usize)],
    row: &mut usize,
    col: &mut usize,
    width: usize,
) {
    if pending_word.is_empty() {
        return;
    }
    let word_width: usize = pending_word.iter().map(|(_, ch)| char_width(*ch)).sum();
    if *col > 0 && word_width > width.saturating_sub((*col).min(width)) {
        rendered.push('\n');
        *row = row.saturating_add(1);
        *col = 0;
    }
    for (idx, ch) in pending_word.drain(..) {
        positions[idx] = cursor_position_for_layout(*row, *col, width);
        emit_layout_printable(ch, rendered, row, col, width);
    }
}

fn emit_layout_printable(
    ch: char,
    rendered: &mut String,
    row: &mut usize,
    col: &mut usize,
    width: usize,
) {
    let glyph_width = char_width(ch);
    if glyph_width == 0 {
        rendered.push(ch);
        return;
    }
    if *col >= width || *col + glyph_width > width {
        rendered.push('\n');
        *row = row.saturating_add(1);
        *col = 0;
    }
    rendered.push(ch);
    *col += glyph_width;
}

fn emit_layout_separator(
    ch: char,
    rendered: &mut String,
    row: &mut usize,
    col: &mut usize,
    width: usize,
) {
    let glyph_width = char_width(ch);
    if glyph_width == 0 {
        rendered.push(ch);
        return;
    }
    if *col > 0 && (*col >= width || *col + glyph_width > width) {
        rendered.push('\n');
        *row = row.saturating_add(1);
        *col = 0;
        return;
    }
    rendered.push(ch);
    *col += glyph_width;
}

/// Split `text` into `(setup, visible)`. A kitty image is emitted as one-time `\x1b_G…` setup — the
/// `a=t` pixel-transmit chunks (with their `m=` continuations) and the `a=p,U=1` *virtual* placement
/// — followed by the reflowable placeholder cells that actually show it. The setup only needs to
/// reach the terminal once (it binds pixels and geometry to an image id), so every `\x1b_G` APC is
/// routed into `setup`; everything else — ordinary text, SGR colors, and the U+10EEEE placeholder
/// grid — stays in `visible`, which the UI stores and reflows. Returns `None` when there is no
/// graphics escape at all (the common case), letting callers skip the work and avoid a copy.
pub fn extract_image_transmits(text: &str) -> Option<(String, String)> {
    if !text.contains("\x1b_G") {
        return None;
    }
    let mut setup = String::new();
    let mut visible = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && matches!(chars.peek(), Some('_')) {
            // Collect the whole APC escape (past the `\x1b`, so re-prefix it) and route it to setup.
            setup.push('\x1b');
            setup.push_str(&collect_ansi_escape(&mut chars));
        } else {
            visible.push(ch);
        }
    }
    Some((setup, visible))
}

fn char_width(ch: char) -> usize {
    UnicodeWidthChar::width(ch).unwrap_or(0)
}

fn is_cjk_break_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x309f // Hiragana
            | 0x30a0..=0x30ff // Katakana
            | 0x31f0..=0x31ff // Katakana Phonetic Extensions
            | 0x3400..=0x4dbf // CJK Unified Ideographs Extension A
            | 0x4e00..=0x9fff // CJK Unified Ideographs
            | 0xf900..=0xfaff // CJK Compatibility Ideographs
            | 0xff66..=0xff9f // Halfwidth Katakana
    )
}

fn skip_ansi_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let _ = collect_ansi_escape(chars);
}

fn collect_ansi_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut out = String::new();
    match chars.peek().copied() {
        Some('[') => {
            out.push(chars.next().unwrap());
            for c in chars.by_ref() {
                out.push(c);
                if ('\x40'..='\x7e').contains(&c) {
                    break;
                }
            }
        }
        // String-terminated escapes: OSC (`]`), and the APC/DCS/PM/SOS family (`_ P ^ X`).
        // The kitty graphics protocol is an APC sequence (`\x1b_G...\x1b\`), so it must be
        // collected whole — otherwise its base64 payload is treated as text and word-wrapped,
        // corrupting the image. These run until a String Terminator (`\x1b\`) or BEL.
        Some(']') | Some('_') | Some('P') | Some('^') | Some('X') => {
            out.push(chars.next().unwrap());
            let mut prev_was_esc = false;
            for c in chars.by_ref() {
                out.push(c);
                if c == '\x07' {
                    break;
                }
                if prev_was_esc && c == '\\' {
                    break;
                }
                prev_was_esc = c == '\x1b';
            }
        }
        _ => {
            if let Some(ch) = chars.next() {
                out.push(ch);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn token_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("a".to_string()),
            Just(" ".to_string()),
            Just("z".to_string()),
            Just("\n".to_string()),
            Just("\r".to_string()),
            Just("🙂".to_string()),
            Just("\x1b[33m".to_string()),
            Just("\x1b[0m".to_string()),
        ]
    }

    fn chunk_safe_token_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("a".to_string()),
            Just(" ".to_string()),
            Just("z".to_string()),
            Just("🙂".to_string()),
            Just("\x1b[33m".to_string()),
            Just("\x1b[0m".to_string()),
        ]
    }

    proptest! {
        #[test]
        fn cursor_state_invariants_hold(
            tokens in prop::collection::vec(token_strategy(), 0..120),
            width in 1usize..80usize,
            bottom_row in 0usize..80usize
        ) {
            let text = tokens.concat();
            let end = advance_output_cursor(
                CursorState { row: 0, col: 0, wrap_pending: false },
                &text,
                width,
                bottom_row,
            );
            prop_assert!(end.row <= bottom_row);
            prop_assert!(end.col < width);
        }

        #[test]
        fn chunked_and_whole_advancement_match(
            tokens in prop::collection::vec(chunk_safe_token_strategy(), 0..80),
            width in 1usize..120usize,
            bottom_row in 0usize..120usize
        ) {
            let text = tokens.concat();
            let full = advance_output_cursor(
                CursorState { row: 0, col: 0, wrap_pending: false },
                &text,
                width,
                bottom_row,
            );
            let mut chunked = CursorState { row: 0, col: 0, wrap_pending: false };
            for token in tokens {
                chunked = advance_output_cursor(chunked, &token, width, bottom_row);
            }
            prop_assert_eq!(full, chunked);
        }
    }

    #[test]
    fn ansi_tokens_do_not_change_cursor_motion() {
        let width = 20;
        let bottom_row = 100;
        let plain = "hello\nworld";
        let with_ansi = "\x1b[33mhello\x1b[0m\n\x1b[31mworld\x1b[0m";
        let a = advance_output_cursor(
            CursorState {
                row: 0,
                col: 0,
                wrap_pending: false,
            },
            plain,
            width,
            bottom_row,
        );
        let b = advance_output_cursor(
            CursorState {
                row: 0,
                col: 0,
                wrap_pending: false,
            },
            with_ansi,
            width,
            bottom_row,
        );
        assert_eq!(a, b);
    }

    #[test]
    fn crlf_matches_newline_semantics() {
        let width = 40;
        let bottom_row = 40;
        let start = CursorState {
            row: 0,
            col: 0,
            wrap_pending: false,
        };
        let lf = advance_output_cursor(start, "abc\ndef", width, bottom_row);
        let crlf = advance_output_cursor(start, "abc\r\ndef", width, bottom_row);
        assert_eq!(lf, crlf);
    }

    #[test]
    fn wrap_pending_advances_before_next_printable() {
        let width = 3;
        let bottom_row = 10;
        let start = CursorState {
            row: 0,
            col: 0,
            wrap_pending: false,
        };
        let at_right_edge = advance_output_cursor(start, "abc", width, bottom_row);
        assert!(at_right_edge.wrap_pending);
        let after_next = advance_output_cursor(at_right_edge, "d", width, bottom_row);
        assert_eq!(after_next.row, 1);
        assert_eq!(after_next.col, 1);
        assert!(!after_next.wrap_pending);
    }

    #[test]
    fn word_wrap_prefers_spaces_over_mid_word_breaks() {
        let layout = layout_text_wordwise("alpha beta gamma", 10);
        assert_eq!(layout.rendered(), "alpha beta\ngamma");
    }

    #[test]
    fn word_wrap_cursor_position_tracks_wrapped_lines() {
        let layout = layout_text_wordwise("> alpha beta", 8);
        let cursor = layout.cursor_position("> alpha ".len());
        assert_eq!(cursor, (1, 0));
    }

    #[test]
    fn word_wrap_cursor_position_tracks_word_end_before_separator() {
        let layout = layout_text_wordwise("> line1 I amXYZ typing on this line\nline below", 50);
        let cursor = layout.cursor_position("> line1 I amXYZ".len());
        assert_eq!(cursor, (0, 15));
    }

    #[test]
    fn word_wrap_stream_matches_full_layout_after_flush() {
        let text = "alpha beta gamma";
        let mut stream = WordWrapStream::default();
        let mut rendered = String::new();
        rendered.push_str(&stream.push("alpha b", 10));
        rendered.push_str(&stream.push("eta gamma", 10));
        rendered.push_str(&stream.flush(10));
        assert_eq!(rendered, layout_text_wordwise(text, 10).rendered());
    }

    #[test]
    fn word_wrap_stream_ignores_ansi_for_wrapping() {
        let plain = "Thinking process complete";
        let mut stream = WordWrapStream::default();
        let mut rendered = String::new();
        rendered.push_str(&stream.push("\x1b[90mThinking\x1b[0m", 10));
        rendered.push_str(&stream.push("\x1b[90m process\x1b[0m", 10));
        rendered.push_str(&stream.push("\x1b[90m complete\x1b[0m", 10));
        rendered.push_str(&stream.flush(10));

        let mut plain_stream = WordWrapStream::default();
        let mut plain_rendered = plain_stream.push(plain, 10);
        plain_rendered.push_str(&plain_stream.flush(10));

        assert_eq!(strip_ansi(&rendered), plain_rendered);
    }

    #[test]
    fn choice_layout_passes_graphics_escape_through_zero_width() {
        // An image option is "(1) <APC escape>". The escape must pass through layout intact and
        // count as zero width, so the option does not wrap or print its base64 payload as text.
        let payload = "Z".repeat(120);
        let apc = format!("\x1b_Gf=100,a=T,c=10,r=4,m=0;{payload}\x1b\\");
        let option = format!("(1) {apc}");
        let layout = layout_text_wordwise(&option, 20);
        assert!(layout.rendered().contains(&apc), "escape must survive intact");
        // One visible row: "(1) " plus the zero-width image, well under the width.
        assert_eq!(layout.rows(), 1);
    }

    #[test]
    fn apc_graphics_escape_survives_word_wrap_intact() {
        // A kitty graphics APC sequence has a long base64 payload. It must pass through the
        // word-wrapper as a single zero-width unit — no newline injected into the payload —
        // or kitty receives a corrupted command and shows nothing.
        let payload = "A".repeat(200);
        let apc = format!("\x1b_Gf=100,a=T,m=0;{payload}\x1b\\");
        let mut stream = WordWrapStream::default();
        let mut rendered = stream.push(&apc, 10);
        rendered.push_str(&stream.flush(10));
        assert_eq!(rendered, apc, "APC escape must be emitted verbatim");
        // And it contributes zero visible width, so surrounding text still wraps normally.
        assert_eq!(strip_ansi(&rendered), "");
    }

    #[test]
    fn word_wrap_stream_streams_japanese_without_waiting_for_whitespace() {
        let mut stream = WordWrapStream::default();
        assert_eq!(stream.push("日", 10), "日");
        assert_eq!(stream.push("本", 10), "本");
        assert_eq!(stream.push("語", 10), "語");
        assert_eq!(stream.flush(10), "");
    }

    #[test]
    fn extract_transmits_routes_setup_and_keeps_placeholder_cells() {
        // New-format image: a pixel transmit (a=t) + a virtual placement (a=p,U=1) + placeholder
        // cells that reference it. The two `\x1b_G` setup escapes are one-time; the cells reflow.
        let payload = "Z".repeat(100);
        let transmit = format!("\x1b_Gi=7,a=t,f=24,s=1,v=1,q=2,m=0;{payload}\x1b\\");
        let place = "\x1b_Ga=p,U=1,i=7,c=2,r=1,q=2\x1b\\";
        let cells = "\x1b[38;2;0;0;7m\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\x1b[39m\n";
        let text = format!("before {transmit}{place}{cells}after");
        let (setup, visible) = extract_image_transmits(&text).unwrap();
        assert_eq!(setup, format!("{transmit}{place}"), "all \\x1b_G setup routed out once");
        assert_eq!(visible, format!("before {cells}after"), "text + placeholder cells stay visible");
        assert!(!visible.contains(&payload), "payload must not survive in reflowed text");
    }

    #[test]
    fn extract_transmits_keeps_multi_chunk_transmit_in_setup() {
        // Two transmit chunks (m=1 then m=0) plus the virtual placement all belong to setup.
        let first = format!("\x1b_Gi=3,a=t,f=24,s=1,v=1,q=2,m=1;{}\x1b\\", "A".repeat(40));
        let cont = format!("\x1b_Gm=0;{}\x1b\\", "B".repeat(40));
        let place = "\x1b_Ga=p,U=1,i=3,c=2,r=1,q=2\x1b\\";
        let text = format!("{first}{cont}{place}X");
        let (setup, visible) = extract_image_transmits(&text).unwrap();
        assert_eq!(setup, format!("{first}{cont}{place}"));
        assert_eq!(visible, "X");
    }

    #[test]
    fn extract_transmits_returns_none_without_graphics() {
        assert!(extract_image_transmits("plain text \x1b[33mcolored\x1b[0m").is_none());
    }

    fn strip_ansi(text: &str) -> String {
        let mut out = String::new();
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                let _ = collect_ansi_escape(&mut chars);
            } else {
                out.push(ch);
            }
        }
        out
    }
}
