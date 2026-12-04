//! Multiline interactive terminal composer with `unicode-width` cursor math,
//! Emacs shortcuts, prompt history, Ghostty control-byte paste sanitization,
//! and atomic large-paste chips (`[paste #N +L lines]`).

use std::collections::BTreeMap;

use crate::theme::display_width;

pub const MAX_HISTORY: usize = 100;
pub const LARGE_PASTE_LINES: usize = 10;
pub const LARGE_PASTE_CHARS: usize = 1000;

/// Sanitizes untrusted pasted text following Ghostty `input/paste.zig` rules:
/// strips C0/C1 control bytes & embedded CSI/OSC escape sequences while preserving
/// printable Unicode, newlines, and expanding tabs (`\t` -> 4 spaces) so column math stays exact.
pub fn sanitize_paste_text(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let unframed = normalized.replace("\x1b[201~", "");
    let mut out = String::with_capacity(unframed.len());
    let mut chars = unframed.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if let Some(&next) = chars.peek() {
                if next == '[' {
                    chars.next();
                    for seq_c in chars.by_ref() {
                        if ('@'..='~').contains(&seq_c) {
                            break;
                        }
                    }
                } else if next == ']' {
                    chars.next();
                    while let Some(seq_c) = chars.next() {
                        if seq_c == '\x07' {
                            break;
                        }
                        if seq_c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
            }
            continue;
        }
        if c == '\t' {
            out.push_str("    ");
            continue;
        }
        let code = c as u32;
        if c == '\n' || (code >= 0x20 && code != 0x7f && !(0x80..=0x9f).contains(&code)) {
            out.push(c);
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct ComposerState {
    text: String,
    cursor_char: usize,
    history: Vec<String>,
    history_index: Option<usize>,
    saved_draft: String,
    pastes: BTreeMap<usize, (String, String)>, // id -> (marker, full_payload)
    next_paste_id: usize,
}

impl Default for ComposerState {
    fn default() -> Self {
        Self::new()
    }
}

impl ComposerState {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            cursor_char: 0,
            history: Vec::new(),
            history_index: None,
            saved_draft: String::new(),
            pastes: BTreeMap::new(),
            next_paste_id: 1,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn cursor_char(&self) -> usize {
        self.cursor_char
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    fn byte_index_of(&self, char_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn set_text(&mut self, value: impl Into<String>) {
        self.text = value.into();
        self.cursor_char = self.char_len();
        self.history_index = None;
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor_char = 0;
        self.history_index = None;
        self.pastes.clear();
    }

    pub fn insert_char(&mut self, ch: char) {
        if ch == '\t' {
            self.insert_str("    ");
            return;
        }
        let code = ch as u32;
        if (code < 0x20 && ch != '\n') || code == 0x7f || (0x80..=0x9f).contains(&code) {
            return;
        }
        let b = self.byte_index_of(self.cursor_char);
        self.text.insert(b, ch);
        self.cursor_char += 1;
        self.history_index = None;
    }

    pub fn insert_str(&mut self, s: &str) {
        let b = self.byte_index_of(self.cursor_char);
        self.text.insert_str(b, s);
        self.cursor_char += s.chars().count();
        self.history_index = None;
    }

    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    /// Returns true if the character immediately BEFORE the cursor is `\`.
    pub fn has_backslash_before_cursor(&self) -> bool {
        if self.cursor_char == 0 {
            return false;
        }
        self.text.chars().nth(self.cursor_char - 1) == Some('\\')
    }

    /// Handles bracketed paste: sanitizes dangerous control bytes and collapses large
    /// pastes (`>= 10` lines or `>= 1000` chars) into an atomic `[paste #N +L lines]` marker
    /// that deletes atomically on Backspace/Delete and expands cleanly on submit.
    pub fn handle_paste(&mut self, raw: &str) {
        let clean = sanitize_paste_text(raw);
        if clean.is_empty() {
            return;
        }
        let line_count = clean.lines().count().max(1);
        let char_count = clean.chars().count();
        if line_count >= LARGE_PASTE_LINES || char_count >= LARGE_PASTE_CHARS {
            let id = self.next_paste_id;
            self.next_paste_id += 1;
            let marker = if line_count > 1 {
                format!("[paste #{id} +{line_count} lines]")
            } else {
                format!("[paste #{id} {char_count} chars]")
            };
            self.pastes.insert(id, (marker.clone(), clean));
            self.insert_str(&marker);
        } else {
            self.insert_str(&clean);
        }
    }

    /// Backspaces one char — or atomically removes an entire `[paste #N ...]` chip
    /// if the cursor sits inside or right after one!
    pub fn backspace(&mut self) {
        if self.cursor_char == 0 {
            return;
        }
        let cur_byte = self.byte_index_of(self.cursor_char);
        if let Some((id, start_b, end_b)) = self.find_paste_chip_spanning(cur_byte, true) {
            let start_c = self.text[..start_b].chars().count();
            self.text.replace_range(start_b..end_b, "");
            self.cursor_char = start_c;
            self.pastes.remove(&id);
            self.history_index = None;
            return;
        }
        let start = self.byte_index_of(self.cursor_char - 1);
        self.text.replace_range(start..cur_byte, "");
        self.cursor_char -= 1;
        self.history_index = None;
    }

    /// Deletes one char forward — or atomically removes an entire `[paste #N ...]` chip
    /// if the cursor sits at the start of or inside one!
    pub fn delete_forward(&mut self) {
        let len = self.char_len();
        if self.cursor_char >= len {
            return;
        }
        let cur_byte = self.byte_index_of(self.cursor_char);
        if let Some((id, start_b, end_b)) = self.find_paste_chip_spanning(cur_byte, false) {
            let start_c = self.text[..start_b].chars().count();
            self.text.replace_range(start_b..end_b, "");
            self.cursor_char = start_c;
            self.pastes.remove(&id);
            self.history_index = None;
            return;
        }
        let end = self.byte_index_of(self.cursor_char + 1);
        self.text.replace_range(cur_byte..end, "");
        self.history_index = None;
    }

    fn find_paste_chip_spanning(
        &self,
        byte_pos: usize,
        is_backspace: bool,
    ) -> Option<(usize, usize, usize)> {
        for (&id, (marker, _)) in &self.pastes {
            let mut search_from = 0usize;
            while let Some(rel) = self.text[search_from..].find(marker.as_str()) {
                let s = search_from + rel;
                let e = s + marker.len();
                let hit = if is_backspace {
                    byte_pos > s && byte_pos <= e
                } else {
                    byte_pos >= s && byte_pos < e
                };
                if hit {
                    return Some((id, s, e));
                }
                search_from = e;
            }
        }
        None
    }

    pub fn move_left(&mut self) {
        self.cursor_char = self.cursor_char.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        let len = self.char_len();
        if self.cursor_char < len {
            self.cursor_char += 1;
        }
    }

    pub fn move_line_start(&mut self) {
        let b = self.byte_index_of(self.cursor_char);
        let line_start_byte = self.text[..b].rfind('\n').map(|i| i + 1).unwrap_or(0);
        self.cursor_char = self.text[..line_start_byte].chars().count();
    }

    pub fn move_line_end(&mut self) {
        let b = self.byte_index_of(self.cursor_char);
        let line_end_byte = self.text[b..]
            .find('\n')
            .map(|rel| b + rel)
            .unwrap_or(self.text.len());
        self.cursor_char = self.text[..line_end_byte].chars().count();
    }

    pub fn move_word_left(&mut self) {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = self.cursor_char;
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        self.cursor_char = i;
    }

    pub fn move_word_right(&mut self) {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = self.cursor_char;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        self.cursor_char = i;
    }

    /// `Ctrl+W` / `Alt+Backspace`: deletes word immediately before cursor.
    pub fn delete_word_backward(&mut self) {
        let orig = self.cursor_char;
        self.move_word_left();
        if self.cursor_char < orig {
            let start = self.byte_index_of(self.cursor_char);
            let end = self.byte_index_of(orig);
            self.text.replace_range(start..end, "");
            self.history_index = None;
        }
    }

    /// `Ctrl+U`: kills from start of current line to cursor.
    pub fn kill_to_line_start(&mut self) {
        let orig = self.cursor_char;
        self.move_line_start();
        if self.cursor_char < orig {
            let start = self.byte_index_of(self.cursor_char);
            let end = self.byte_index_of(orig);
            self.text.replace_range(start..end, "");
            self.history_index = None;
        }
    }

    /// `Ctrl+K`: kills from cursor to end of current line.
    pub fn kill_to_line_end(&mut self) {
        let b = self.byte_index_of(self.cursor_char);
        let end = self.text[b..]
            .find('\n')
            .map(|rel| b + rel)
            .unwrap_or(self.text.len());
        if end > b {
            self.text.replace_range(b..end, "");
            self.history_index = None;
        }
    }

    /// Replaces character range `[start_char..end_char]` cleanly without wiping trailing text!
    pub fn replace_char_range(&mut self, start_char: usize, end_char: usize, replacement: &str) {
        let len = self.char_len();
        let s = start_char.min(len);
        let e = end_char.clamp(s, len);
        let sb = self.byte_index_of(s);
        let eb = self.byte_index_of(e);
        self.text.replace_range(sb..eb, replacement);
        self.cursor_char = s + replacement.chars().count();
        self.history_index = None;
    }

    /// Replaces range `[start_char..cursor_char]` with `replacement`.
    pub fn replace_before_cursor(&mut self, start_char: usize, replacement: &str) {
        let end = self.cursor_char;
        self.replace_char_range(start_char, end, replacement);
    }

    /// Moves cursor up/down inside multiline text, or navigates prompt history on first/last line.
    pub fn move_up_or_history(&mut self) {
        let (row, col) = self.cursor_row_col_chars();
        if row > 0 {
            self.set_cursor_row_col_chars(row - 1, col);
            return;
        }
        self.history_prev();
    }

    pub fn move_down_or_history(&mut self) {
        let (row, col) = self.cursor_row_col_chars();
        let total_rows = self.text.split('\n').count();
        if row + 1 < total_rows {
            self.set_cursor_row_col_chars(row + 1, col);
            return;
        }
        self.history_next();
    }

    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_idx = match self.history_index {
            None => {
                self.saved_draft = self.text.clone();
                0
            }
            Some(i) => (i + 1).min(self.history.len() - 1),
        };
        self.history_index = Some(next_idx);
        self.text = self.history[next_idx].clone();
        self.cursor_char = self.char_len();
    }

    pub fn history_next(&mut self) {
        let Some(idx) = self.history_index else {
            return;
        };
        if idx == 0 {
            self.history_index = None;
            self.text = self.saved_draft.clone();
            self.cursor_char = self.char_len();
        } else {
            let next_idx = idx - 1;
            self.history_index = Some(next_idx);
            self.text = self.history[next_idx].clone();
            self.cursor_char = self.char_len();
        }
    }

    /// Expands collapsed `[paste #N ...]` chips, records in prompt history, clears composer,
    /// and returns the final submitted prompt text.
    pub fn submit(&mut self) -> String {
        let mut expanded = self.text.clone();
        for (marker, payload) in self.pastes.values() {
            if expanded.contains(marker.as_str()) {
                expanded = expanded.replace(marker.as_str(), payload);
            }
        }
        let trimmed = expanded.trim().to_string();
        if !trimmed.is_empty() && self.history.first().map(String::as_str) != Some(trimmed.as_str())
        {
            self.history.insert(0, trimmed.clone());
            if self.history.len() > MAX_HISTORY {
                self.history.truncate(MAX_HISTORY);
            }
        }
        self.clear();
        expanded
    }

    pub fn cursor_row_col_chars(&self) -> (usize, usize) {
        let mut row = 0usize;
        let mut col = 0usize;
        for (idx, ch) in self.text.chars().enumerate() {
            if idx == self.cursor_char {
                break;
            }
            if ch == '\n' {
                row += 1;
                col = 0;
            } else {
                col += 1;
            }
        }
        (row, col)
    }

    fn set_cursor_row_col_chars(&mut self, target_row: usize, target_col: usize) {
        let mut row = 0usize;
        let mut col = 0usize;
        for (idx, ch) in self.text.chars().enumerate() {
            if row == target_row && col == target_col {
                self.cursor_char = idx;
                return;
            }
            if ch == '\n' {
                if row == target_row {
                    self.cursor_char = idx;
                    return;
                }
                row += 1;
                col = 0;
            } else {
                col += 1;
            }
        }
        self.cursor_char = self.char_len();
    }

    /// Returns `(visual_row, visual_display_col)` inside a box whose text area is `text_width`
    /// columns wide, matching `wrapped_lines` identically even for wide CJK/emoji chars.
    pub fn cursor_visual_position(&self, text_width: usize) -> (usize, usize) {
        let max_w = text_width.max(1);
        let mut vrow = 0usize;
        let mut vcol = 0usize;
        for (idx, ch) in self.text.chars().enumerate() {
            if idx == self.cursor_char {
                break;
            }
            if ch == '\n' {
                vrow += 1;
                vcol = 0;
            } else {
                let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                if vcol + cw > max_w && vcol > 0 {
                    vrow += 1;
                    vcol = cw;
                } else {
                    vcol += cw;
                }
            }
        }
        (vrow, vcol)
    }

    /// Wraps logical lines to visual lines respecting `text_width` display columns.
    pub fn wrapped_lines(&self, text_width: usize) -> Vec<String> {
        let max_w = text_width.max(1);
        let mut out = Vec::new();
        for logical in self.text.split('\n') {
            if logical.is_empty() {
                out.push(String::new());
                continue;
            }
            let mut cur = String::new();
            let mut cur_w = 0usize;
            for ch in logical.chars() {
                let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                if cur_w + cw > max_w && !cur.is_empty() {
                    out.push(cur);
                    cur = String::new();
                    cur_w = 0;
                }
                cur.push(ch);
                cur_w += cw;
            }
            out.push(cur);
        }
        if out.is_empty() {
            out.push(String::new());
        }
        out
    }

    pub fn current_line_prefix_width(&self) -> usize {
        let b = self.byte_index_of(self.cursor_char);
        let start = self.text[..b].rfind('\n').map(|i| i + 1).unwrap_or(0);
        display_width(&self.text[start..b])
    }
}
