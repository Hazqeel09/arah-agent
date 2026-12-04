//! Multiline interactive terminal composer with `unicode-width` cursor math,
//! Emacs shortcuts, prompt history, Ghostty control-byte paste sanitization,
//! and atomic large-paste chips (`[paste #N +L lines]`).

use std::collections::BTreeMap;

use crate::theme::display_width;

pub const MAX_HISTORY: usize = 100;
pub const MAX_UNDO: usize = 64;
pub const MAX_STASH: usize = 50;
pub const LARGE_PASTE_LINES: usize = 10;
pub const LARGE_PASTE_CHARS: usize = 1000;

/// Single-line editable buffer with full cursor navigation (`Left`/`Right`/`Home`/`End`,
/// `Delete`, `Backspace`, `Ctrl+W`, `Ctrl+U`, `Ctrl+K`) and horizontal viewport scrolling
/// shared by `run_text_prompt` and `run_secret_prompt`.
#[derive(Debug, Clone, Default)]
pub struct LineInputState {
    text: String,
    cursor_char: usize,
}

impl LineInputState {
    pub fn new(initial: &str) -> Self {
        let s = initial.to_string();
        let len = s.chars().count();
        Self {
            text: s,
            cursor_char: len,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn cursor_char(&self) -> usize {
        self.cursor_char
    }

    fn byte_index_of(&self, char_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor_char = 0;
    }

    pub fn insert_char(&mut self, ch: char) {
        let code = ch as u32;
        if code < 0x20 || code == 0x7f || (0x80..=0x9f).contains(&code) {
            return;
        }
        let b = self.byte_index_of(self.cursor_char);
        self.text.insert(b, ch);
        self.cursor_char += 1;
    }

    pub fn insert_str(&mut self, s: &str) {
        for c in s.chars() {
            if c != '\n' && c != '\r' {
                self.insert_char(c);
            }
        }
    }

    pub fn backspace(&mut self) {
        if self.cursor_char == 0 {
            return;
        }
        let s = self.byte_index_of(self.cursor_char - 1);
        let e = self.byte_index_of(self.cursor_char);
        self.text.replace_range(s..e, "");
        self.cursor_char -= 1;
    }

    pub fn delete_forward(&mut self) {
        if self.cursor_char >= self.char_len() {
            return;
        }
        let s = self.byte_index_of(self.cursor_char);
        let e = self.byte_index_of(self.cursor_char + 1);
        self.text.replace_range(s..e, "");
    }

    pub fn move_left(&mut self) {
        self.cursor_char = self.cursor_char.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        if self.cursor_char < self.char_len() {
            self.cursor_char += 1;
        }
    }

    pub fn move_home(&mut self) {
        self.cursor_char = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor_char = self.char_len();
    }

    pub fn delete_word_backward(&mut self) {
        let chars: Vec<char> = self.text.chars().collect();
        let orig = self.cursor_char;
        let mut i = orig;
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        if i < orig {
            let s = self.byte_index_of(i);
            let e = self.byte_index_of(orig);
            self.text.replace_range(s..e, "");
            self.cursor_char = i;
        }
    }

    pub fn kill_to_end(&mut self) {
        let s = self.byte_index_of(self.cursor_char);
        self.text.truncate(s);
    }

    /// Computes a horizontally scrolled visible window `(rendered_slice, caret_display_offset)`
    /// that always keeps the cursor inside `max_w` columns.
    pub fn visible_window(&self, display_source: &str, max_w: usize) -> (String, usize) {
        let budget = max_w.max(2);
        let chars: Vec<char> = display_source.chars().collect();
        let cursor = self.cursor_char.min(chars.len());
        let mut widths: Vec<usize> = Vec::with_capacity(chars.len());
        for &c in &chars {
            widths.push(display_width(&c.to_string()));
        }
        let total_w: usize = widths.iter().sum();
        if total_w <= budget {
            let caret_w: usize = widths[..cursor].iter().sum();
            return (display_source.to_string(), caret_w);
        }
        // Keep cursor visible inside [start..end) with left ellipsis `…` if scrolled
        let mut start = 0usize;
        let mut cursor_w: usize = widths[..cursor].iter().sum();
        while cursor_w + 2 > budget && start < cursor {
            cursor_w = cursor_w.saturating_sub(widths[start]);
            start += 1;
        }
        let mut out = String::new();
        let mut used = 0usize;
        let mut caret_col = 0usize;
        if start > 0 {
            out.push('…');
            used = 1;
            caret_col = 1;
        }
        for (idx, (&ch, &cw)) in chars[start..].iter().zip(&widths[start..]).enumerate() {
            let abs = start + idx;
            if used + cw > budget {
                break;
            }
            if abs < cursor {
                caret_col += cw;
            }
            out.push(ch);
            used += cw;
        }
        (out, caret_col)
    }
}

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

type PasteMap = BTreeMap<usize, (String, String)>;

#[derive(Debug, Clone)]
pub struct ComposerState {
    text: String,
    cursor_char: usize,
    history: Vec<String>,
    history_index: Option<usize>,
    saved_draft: String,
    pastes: PasteMap, // id -> (marker, full_payload)
    next_paste_id: usize,
    undo_stack: Vec<(String, usize, PasteMap)>,
    redo_stack: Vec<(String, usize, PasteMap)>,
    last_killed: String,
    stashes: Vec<(String, PasteMap)>,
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
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_killed: String::new(),
            stashes: Vec::new(),
        }
    }

    fn snapshot_undo(&mut self) {
        let snap = (self.text.clone(), self.cursor_char, self.pastes.clone());
        if self.undo_stack.last() != Some(&snap) {
            self.undo_stack.push(snap);
            if self.undo_stack.len() > MAX_UNDO {
                self.undo_stack.remove(0);
            }
        }
        self.redo_stack.clear();
    }

    /// `Ctrl+Z` / `Ctrl+_`: restores previous editing snapshot (including paste chip payloads!).
    pub fn undo(&mut self) -> bool {
        let Some((prev_text, prev_cursor, prev_pastes)) = self.undo_stack.pop() else {
            return false;
        };
        self.redo_stack
            .push((self.text.clone(), self.cursor_char, self.pastes.clone()));
        self.text = prev_text;
        self.pastes = prev_pastes;
        self.cursor_char = prev_cursor.min(self.char_len());
        self.history_index = None;
        true
    }

    /// Redoes an undone editing snapshot (including paste chip payloads!).
    pub fn redo(&mut self) -> bool {
        let Some((next_text, next_cursor, next_pastes)) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack
            .push((self.text.clone(), self.cursor_char, self.pastes.clone()));
        self.text = next_text;
        self.pastes = next_pastes;
        self.cursor_char = next_cursor.min(self.char_len());
        self.history_index = None;
        true
    }

    /// `Ctrl+Y`: yanks the last killed span (`Ctrl+U` / `Ctrl+K` / `Ctrl+W`) at cursor.
    pub fn yank(&mut self) -> bool {
        if self.last_killed.is_empty() {
            return false;
        }
        let killed = self.last_killed.clone();
        self.insert_str(&killed);
        true
    }

    /// `Ctrl+S` (modeled on `t3code` Prompt Stash): stashes current draft (with paste chips) or pops last stash if empty.
    /// Returns `Some(true)` if stashed, `Some(false)` if restored, `None` if both empty.
    pub fn toggle_stash(&mut self) -> Option<bool> {
        if !self.text.trim().is_empty() {
            let draft = (self.text.clone(), self.pastes.clone());
            self.stashes.push(draft);
            if self.stashes.len() > MAX_STASH {
                self.stashes.remove(0);
            }
            self.snapshot_undo();
            self.clear();
            Some(true)
        } else if let Some((restored_text, restored_pastes)) = self.stashes.pop() {
            self.snapshot_undo();
            self.set_text(restored_text);
            self.pastes = restored_pastes;
            Some(false)
        } else {
            None
        }
    }

    pub fn stash_count(&self) -> usize {
        self.stashes.len()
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
        if ch.is_whitespace() || ch == '\n' || self.text.is_empty() {
            self.snapshot_undo();
        }
        let b = self.byte_index_of(self.cursor_char);
        self.text.insert(b, ch);
        self.cursor_char += 1;
        self.history_index = None;
    }

    pub fn insert_str(&mut self, s: &str) {
        if !s.is_empty() {
            self.snapshot_undo();
        }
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
            self.snapshot_undo();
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
            self.snapshot_undo();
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

    /// `Ctrl+W` / `Alt+Backspace`: deletes word immediately before cursor (saving to kill-ring).
    pub fn delete_word_backward(&mut self) {
        let orig = self.cursor_char;
        self.move_word_left();
        if self.cursor_char < orig {
            self.snapshot_undo();
            let start = self.byte_index_of(self.cursor_char);
            let end = self.byte_index_of(orig);
            self.last_killed = self.text[start..end].to_string();
            self.text.replace_range(start..end, "");
            self.history_index = None;
        }
    }

    /// `Ctrl+U`: kills from start of current line to cursor (saving to kill-ring + undo).
    pub fn kill_to_line_start(&mut self) {
        let orig = self.cursor_char;
        self.move_line_start();
        if self.cursor_char < orig {
            self.snapshot_undo();
            let start = self.byte_index_of(self.cursor_char);
            let end = self.byte_index_of(orig);
            self.last_killed = self.text[start..end].to_string();
            self.text.replace_range(start..end, "");
            self.history_index = None;
        }
    }

    /// `Ctrl+K`: kills from cursor to end of current line (saving to kill-ring + undo).
    pub fn kill_to_line_end(&mut self) {
        let b = self.byte_index_of(self.cursor_char);
        let end = self.text[b..]
            .find('\n')
            .map(|rel| b + rel)
            .unwrap_or(self.text.len());
        if end > b {
            self.snapshot_undo();
            self.last_killed = self.text[b..end].to_string();
            self.text.replace_range(b..end, "");
            self.history_index = None;
        }
    }

    /// Visual-row-aware Up navigation: moves up inside wrapped long paragraphs (ASCII & CJK)
    /// before falling back to prompt history.
    pub fn move_up_visual_or_history(&mut self, content_width: usize) {
        let spans = self.visual_row_spans(content_width);
        let (vrow, vcol) = self.cursor_visual_position(content_width);
        if vrow > 0 {
            self.set_cursor_from_spans(&spans, vrow - 1, vcol);
            return;
        }
        self.history_prev();
    }

    /// Visual-row-aware Down navigation: moves down inside wrapped long paragraphs (ASCII & CJK)
    /// before falling back to prompt history.
    pub fn move_down_visual_or_history(&mut self, content_width: usize) {
        let spans = self.visual_row_spans(content_width);
        let (vrow, vcol) = self.cursor_visual_position(content_width);
        if vrow + 1 < spans.len() {
            self.set_cursor_from_spans(&spans, vrow + 1, vcol);
            return;
        }
        self.history_next();
    }

    fn set_cursor_from_spans(
        &mut self,
        spans: &[(usize, usize, String)],
        target_vrow: usize,
        target_vcol: usize,
    ) {
        let Some((start_c, end_c, row_text)) = spans.get(target_vrow) else {
            return;
        };
        let is_soft_wrapped = spans
            .get(target_vrow + 1)
            .is_some_and(|(next_start, _, _)| *next_start == *end_c);
        let mut acc_w = 0usize;
        let mut chosen = 0usize;
        for (ci, ch) in row_text.chars().enumerate() {
            let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if acc_w + cw > target_vcol {
                break;
            }
            acc_w += cw;
            chosen = ci + 1;
        }
        let mut new_pos = start_c + chosen;
        // On a soft-wrapped row, `end_c` is the start of `target_vrow + 1`; keep the caret
        // on `target_vrow` by clamping to the last char of the row when needed.
        if is_soft_wrapped && new_pos >= *end_c && *end_c > *start_c {
            new_pos = end_c - 1;
        }
        self.cursor_char = new_pos.min(self.char_len());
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

    /// Canonical visual-row layout returning `(start_char_idx, end_char_idx, rendered_row)`
    /// for every visual row. Shared by `wrapped_lines`, `cursor_visual_position`, and visual Up/Down
    /// so ASCII wrap-col-0 and CJK soft-wraps are 100% consistent!
    fn visual_row_spans(&self, text_width: usize) -> Vec<(usize, usize, String)> {
        let max_w = text_width.max(1);
        let mut out: Vec<(usize, usize, String)> = Vec::new();
        let mut char_pos = 0usize;
        for (line_idx, logical) in self.text.split('\n').enumerate() {
            if line_idx > 0 {
                char_pos += 1; // account for '\n'
            }
            if logical.is_empty() {
                out.push((char_pos, char_pos, String::new()));
                continue;
            }
            let mut row_start = char_pos;
            let mut cur = String::new();
            let mut cur_w = 0usize;
            for ch in logical.chars() {
                let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                if cur_w + cw > max_w && !cur.is_empty() {
                    out.push((row_start, char_pos, cur));
                    row_start = char_pos;
                    cur = String::new();
                    cur_w = 0;
                }
                cur.push(ch);
                cur_w += cw;
                char_pos += 1;
            }
            out.push((row_start, char_pos, cur));
        }
        if out.is_empty() {
            out.push((0, 0, String::new()));
        }
        out
    }

    /// Returns `(visual_row, visual_display_col)` inside a box whose text area is `text_width`
    /// columns wide, matching `wrapped_lines` identically for ASCII wrap-col-0 AND wide CJK/emoji!
    pub fn cursor_visual_position(&self, text_width: usize) -> (usize, usize) {
        let spans = self.visual_row_spans(text_width);
        let cursor = self.cursor_char.min(self.char_len());
        for (ri, (start_c, end_c, row_text)) in spans.iter().enumerate() {
            let is_soft_wrapped = spans
                .get(ri + 1)
                .is_some_and(|(next_start, _, _)| *next_start == *end_c);
            let belongs_here = if is_soft_wrapped {
                cursor >= *start_c && cursor < *end_c
            } else {
                cursor >= *start_c && cursor <= *end_c
            };
            if belongs_here {
                let local_idx = cursor - start_c;
                let vcol: usize = row_text
                    .chars()
                    .take(local_idx)
                    .map(|c| unicode_width::UnicodeWidthChar::width(c).unwrap_or(0))
                    .sum();
                return (ri, vcol);
            }
        }
        let last_ri = spans.len().saturating_sub(1);
        let last_w = spans.last().map(|(_, _, s)| display_width(s)).unwrap_or(0);
        (last_ri, last_w)
    }

    /// Wraps logical lines to visual lines respecting `text_width` display columns.
    pub fn wrapped_lines(&self, text_width: usize) -> Vec<String> {
        self.visual_row_spans(text_width)
            .into_iter()
            .map(|(_, _, s)| s)
            .collect()
    }

    pub fn current_line_prefix_width(&self) -> usize {
        let b = self.byte_index_of(self.cursor_char);
        let start = self.text[..b].rfind('\n').map(|i| i + 1).unwrap_or(0);
        display_width(&self.text[start..b])
    }
}
