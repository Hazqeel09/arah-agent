//! Bounded transcript output ledger and `Ctrl+O` full-screen output inspector.
//!
//! Captures full tool outputs, unified diffs, thinking traces, folded user prompts,
//! refinement diffs, and proof bundles in a memory-bounded ring buffer, and renders
//! a pure, narrow-width-safe (`20x8`+) alt-screen inspector frame with live search,
//! line wrapping toggle, item breadcrumb navigation, and scrolling.

use std::collections::VecDeque;

use crate::markdown::{DetailLevel, soft_wrap_line};
use crate::theme::{
    ResolvedTheme, display_width, sanitize_display_text, truncate_ansi_to_width, truncate_to_width,
};

/// Hard per-item body cap (`256 KiB`) enforced on valid UTF-8 char boundaries so the
/// transcript output ledger stays memory-bounded on verbose commands.
pub const MAX_INSPECTABLE_BODY_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectableKind {
    Tool,
    Diff,
    Thinking,
    UserPrompt,
    Refinement,
    Proof,
}

impl InspectableKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Tool => "Tool",
            Self::Diff => "Diff",
            Self::Thinking => "Thinking",
            Self::UserPrompt => "Prompt",
            Self::Refinement => "Refine",
            Self::Proof => "Proof",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectableItem {
    pub id: usize,
    pub kind: InspectableKind,
    pub title: String,
    pub subtitle: String,
    pub meta: String,
    pub body: String,
    pub timestamp: String,
}

/// Memory-bounded ring buffer of inspectable transcript outputs for the `Ctrl+O` overlay.
#[derive(Debug, Clone)]
pub struct TranscriptOutputLedger {
    items: VecDeque<InspectableItem>,
    max_items: usize,
    next_id: usize,
}

impl Default for TranscriptOutputLedger {
    fn default() -> Self {
        Self::new(64)
    }
}

impl TranscriptOutputLedger {
    pub fn new(max_items: usize) -> Self {
        Self {
            items: VecDeque::new(),
            max_items: max_items.max(1),
            next_id: 1,
        }
    }

    pub fn push(
        &mut self,
        kind: InspectableKind,
        title: impl Into<String>,
        subtitle: impl Into<String>,
        meta: impl Into<String>,
        body: impl Into<String>,
        timestamp: impl Into<String>,
    ) -> usize {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let capped_body = cap_utf8_bytes(body.into(), MAX_INSPECTABLE_BODY_BYTES);
        let item = InspectableItem {
            id,
            kind,
            title: title.into(),
            subtitle: subtitle.into(),
            meta: meta.into(),
            body: capped_body,
            timestamp: timestamp.into(),
        };
        while self.items.len() >= self.max_items {
            self.items.pop_front();
        }
        self.items.push_back(item);
        id
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn items(&self) -> &VecDeque<InspectableItem> {
        &self.items
    }

    pub fn get(&self, idx: usize) -> Option<&InspectableItem> {
        self.items.get(idx)
    }

    pub fn latest_index(&self) -> Option<usize> {
        self.items.len().checked_sub(1)
    }
}

fn cap_utf8_bytes(raw: String, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw;
    }
    const MARKER: &str = "\n... [truncated at 256 KiB]";
    let budget = max_bytes.saturating_sub(MARKER.len());
    let mut end = budget.min(raw.len());
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + MARKER.len());
    out.push_str(&raw[..end]);
    out.push_str(MARKER);
    out
}

/// Interactive view state for the `Ctrl+O` alt-screen output inspector.
#[derive(Debug, Clone)]
pub struct OutputInspectorState {
    pub selected_idx: usize,
    pub scroll_offset: usize,
    pub wrap_lines: bool,
    pub search_active: bool,
    pub search_query: String,
    pub match_lines: Vec<usize>,
    pub match_cursor: usize,
    pub status_toast: Option<String>,
    pending_search_jump: bool,
}

impl Default for OutputInspectorState {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputInspectorState {
    pub fn new() -> Self {
        Self {
            selected_idx: 0,
            scroll_offset: 0,
            wrap_lines: true,
            search_active: false,
            search_query: String::new(),
            match_lines: Vec::new(),
            match_cursor: 0,
            status_toast: None,
            pending_search_jump: false,
        }
    }

    pub fn open_latest(&mut self, ledger: &TranscriptOutputLedger) {
        self.selected_idx = ledger.latest_index().unwrap_or(0);
        self.scroll_offset = 0;
        self.search_active = false;
        self.search_query.clear();
        self.match_lines.clear();
        self.match_cursor = 0;
        self.status_toast = None;
        self.pending_search_jump = false;
    }

    pub fn select_prev(&mut self, ledger: &TranscriptOutputLedger) {
        if ledger.is_empty() {
            self.selected_idx = 0;
            return;
        }
        let clamped = self.selected_idx.min(ledger.len() - 1);
        let next = clamped.saturating_sub(1);
        if next != self.selected_idx {
            self.selected_idx = next;
            self.scroll_offset = 0;
            self.match_lines.clear();
            self.match_cursor = 0;
            self.status_toast = None;
        }
    }

    pub fn select_next(&mut self, ledger: &TranscriptOutputLedger) {
        if ledger.is_empty() {
            self.selected_idx = 0;
            return;
        }
        let max_idx = ledger.len() - 1;
        let next = self.selected_idx.saturating_add(1).min(max_idx);
        if next != self.selected_idx {
            self.selected_idx = next;
            self.scroll_offset = 0;
            self.match_lines.clear();
            self.match_cursor = 0;
            self.status_toast = None;
        }
    }

    pub fn scroll_up(&mut self, n: usize) {
        self.scroll_offset = self.scroll_offset.saturating_sub(n);
    }

    pub fn scroll_down(&mut self, n: usize, viewport_rows: usize, total_rows: usize) {
        let max_off = total_rows.saturating_sub(viewport_rows);
        self.scroll_offset = self.scroll_offset.saturating_add(n).min(max_off);
    }

    pub fn scroll_top(&mut self) {
        self.scroll_offset = 0;
    }

    pub fn scroll_bottom(&mut self, viewport_rows: usize, total_rows: usize) {
        self.scroll_offset = total_rows.saturating_sub(viewport_rows);
    }

    pub fn toggle_wrap(&mut self) {
        self.wrap_lines = !self.wrap_lines;
        self.scroll_offset = 0;
        self.status_toast = Some(if self.wrap_lines {
            "wrap: on".into()
        } else {
            "wrap: off".into()
        });
    }

    pub fn start_search(&mut self) {
        self.search_active = true;
        self.search_query.clear();
        self.match_lines.clear();
        self.match_cursor = 0;
        self.status_toast = None;
        self.pending_search_jump = false;
    }

    pub fn push_search_char(&mut self, c: char) {
        if !c.is_control() {
            self.search_query.push(c);
            self.match_lines.clear();
            self.match_cursor = 0;
        }
    }

    pub fn pop_search_char(&mut self) {
        self.search_query.pop();
        self.match_lines.clear();
        self.match_cursor = 0;
    }

    pub fn commit_search(&mut self) {
        self.search_active = false;
        if self.search_query.is_empty() {
            self.match_lines.clear();
            self.match_cursor = 0;
            self.status_toast = None;
            self.pending_search_jump = false;
            return;
        }
        if !self.match_lines.is_empty() {
            self.match_cursor = 0;
            self.scroll_offset = self.match_lines[0];
            self.status_toast = Some(format!("match 1/{}", self.match_lines.len()));
            self.pending_search_jump = false;
        } else {
            self.pending_search_jump = true;
        }
    }

    pub fn cancel_search(&mut self) {
        self.search_active = false;
        self.search_query.clear();
        self.match_lines.clear();
        self.match_cursor = 0;
        self.status_toast = None;
        self.pending_search_jump = false;
    }

    pub fn next_match(&mut self, viewport_rows: usize) {
        if self.match_lines.is_empty() {
            self.status_toast = Some("no matches".into());
            return;
        }
        self.match_cursor = (self.match_cursor + 1) % self.match_lines.len();
        let target = self.match_lines[self.match_cursor];
        self.scroll_offset = target.saturating_sub(viewport_rows / 3);
        self.status_toast = Some(format!(
            "match {}/{}",
            self.match_cursor + 1,
            self.match_lines.len()
        ));
    }

    pub fn prev_match(&mut self, viewport_rows: usize) {
        if self.match_lines.is_empty() {
            self.status_toast = Some("no matches".into());
            return;
        }
        if self.match_cursor == 0 {
            self.match_cursor = self.match_lines.len() - 1;
        } else {
            self.match_cursor -= 1;
        }
        let target = self.match_lines[self.match_cursor];
        self.scroll_offset = target.saturating_sub(viewport_rows / 3);
        self.status_toast = Some(format!(
            "match {}/{}",
            self.match_cursor + 1,
            self.match_lines.len()
        ));
    }

    pub fn current_item<'a>(
        &self,
        ledger: &'a TranscriptOutputLedger,
    ) -> Option<&'a InspectableItem> {
        if ledger.is_empty() {
            return None;
        }
        ledger.get(self.selected_idx.min(ledger.len() - 1))
    }

    pub fn current_body<'a>(&self, ledger: &'a TranscriptOutputLedger) -> Option<&'a str> {
        self.current_item(ledger).map(|item| item.body.as_str())
    }

    /// Computes total visual row count for the currently selected item at `width`.
    pub fn total_visual_lines(&self, ledger: &TranscriptOutputLedger, width: usize) -> usize {
        let Some(body) = self.current_body(ledger) else {
            return 0;
        };
        let w = width.max(1);
        let (_, rows) = layout_body_rows(body, w, self.wrap_lines);
        rows.len()
    }

    /// Renders a complete alt-screen inspector frame of exact `height.max(4)` rows,
    /// with every line guaranteed to stay within `width.max(1)` visible columns (safe down to `20x8`).
    pub fn render_inspector_screen(
        &mut self,
        ledger: &TranscriptOutputLedger,
        theme: &ResolvedTheme,
        detail_level: DetailLevel,
        width: usize,
        height: usize,
    ) -> String {
        let w = width.max(1);
        let h = height.max(4);
        let body_rows = h.saturating_sub(4);

        if !ledger.is_empty() {
            self.selected_idx = self.selected_idx.min(ledger.len() - 1);
        } else {
            self.selected_idx = 0;
        }

        let mut frame_lines: Vec<String> = Vec::with_capacity(h);

        // Row 1: Tinted header bar
        let header_row = render_header_row(ledger, self.selected_idx, theme, w);
        frame_lines.push(header_row);

        // Row 2: Compact item breadcrumb strip
        let crumb_row = render_breadcrumb_row(ledger, self.selected_idx, theme, w);
        frame_lines.push(crumb_row);

        // Body rows (`height - 4`)
        let mut total_visual = 0usize;
        if let Some(item) = self.current_item(ledger) {
            let (digits, visual_rows) = layout_body_rows(&item.body, w, self.wrap_lines);
            total_visual = visual_rows.len();

            if !self.search_query.is_empty() {
                let needle = self.search_query.to_ascii_lowercase();
                self.match_lines = visual_rows
                    .iter()
                    .enumerate()
                    .filter_map(|(v_idx, (_, txt))| {
                        if txt.to_ascii_lowercase().contains(&needle) {
                            Some(v_idx)
                        } else {
                            None
                        }
                    })
                    .collect();
                if self.match_lines.is_empty() || self.match_cursor >= self.match_lines.len() {
                    self.match_cursor = 0;
                }
                if self.pending_search_jump {
                    self.pending_search_jump = false;
                    if let Some(&first_line) = self.match_lines.first() {
                        self.match_cursor = 0;
                        self.scroll_offset = first_line.saturating_sub(body_rows / 3);
                        self.status_toast = Some(format!("match 1/{}", self.match_lines.len()));
                    } else {
                        self.status_toast = Some("no matches".into());
                    }
                }
            } else {
                self.match_lines.clear();
                self.match_cursor = 0;
                self.pending_search_jump = false;
            }

            let max_off = total_visual.saturating_sub(body_rows);
            self.scroll_offset = self.scroll_offset.min(max_off);

            let active_match_line = if !self.match_lines.is_empty() {
                Some(self.match_lines[self.match_cursor.min(self.match_lines.len() - 1)])
            } else {
                None
            };

            let end = (self.scroll_offset + body_rows).min(total_visual);
            for (off, (line_no, text)) in visual_rows[self.scroll_offset..end].iter().enumerate() {
                let v_idx = self.scroll_offset + off;
                let gutter_plain = match line_no {
                    Some(n) => format!(" {n:>digits$} "),
                    None => " ".repeat(digits + 2),
                };
                let is_active = active_match_line == Some(v_idx);
                let styled_gutter = if is_active {
                    theme.paint(&theme.accent_sgr, &gutter_plain)
                } else {
                    theme.paint(&theme.dim_sgr, &gutter_plain)
                };
                let styled_text =
                    highlight_search_matches(text, &self.search_query, theme, is_active);
                let row = format!("{styled_gutter}{styled_text}");
                frame_lines.push(truncate_ansi_to_width(&row, w));
            }
            for _ in (end - self.scroll_offset)..body_rows {
                frame_lines.push(String::new());
            }
        } else {
            self.scroll_offset = 0;
            self.match_lines.clear();
            self.match_cursor = 0;
            self.pending_search_jump = false;
            for r in 0..body_rows {
                if r == 0 {
                    let msg = truncate_to_width(
                        "  Run a tool or submit a prompt to inspect outputs here.",
                        w,
                    );
                    frame_lines.push(theme.dim(&msg));
                } else {
                    frame_lines.push(String::new());
                }
            }
        }

        // Row h - 1: Search prompt OR status toast + scroll telemetry
        let status_row = if self.search_active {
            let match_info = if self.search_query.is_empty() {
                String::new()
            } else {
                format!(" ({} matches)", self.match_lines.len())
            };
            let raw = format!(
                " /{}▏{match_info}",
                sanitize_display_text(&self.search_query)
            );
            theme.paint(&theme.accent_sgr, &truncate_to_width(&raw, w))
        } else {
            let start_line = if total_visual == 0 {
                0
            } else {
                self.scroll_offset + 1
            };
            let end_line = (self.scroll_offset + body_rows).min(total_visual);
            let wrap_label = if self.wrap_lines { "on" } else { "off" };
            let left_plain = if let Some(toast) = &self.status_toast {
                format!(" {}", sanitize_display_text(toast))
            } else {
                format!(" lines {start_line}..{end_line}/{total_visual} · wrap:{wrap_label}")
            };
            let right_plain = if total_visual == 0 {
                String::new()
            } else if self.scroll_offset == 0 && end_line >= total_visual {
                "ALL ".to_string()
            } else if self.scroll_offset == 0 {
                "TOP ".to_string()
            } else if end_line >= total_visual {
                "BOT ".to_string()
            } else {
                let pct = (end_line * 100) / total_visual.max(1);
                format!("{pct}% ")
            };
            let lw = display_width(&left_plain);
            let rw = display_width(&right_plain);
            let left_sgr = if self.status_toast.is_some() {
                &theme.accent_sgr
            } else {
                &theme.dim_sgr
            };
            if !right_plain.is_empty() && lw + rw + 2 <= w {
                let gap = w - lw - rw;
                format!(
                    "{}{}{}",
                    theme.paint(left_sgr, &left_plain),
                    " ".repeat(gap),
                    theme.paint(&theme.dim_sgr, &right_plain)
                )
            } else {
                theme.paint(left_sgr, &truncate_to_width(&left_plain, w))
            }
        };
        frame_lines.push(truncate_ansi_to_width(&status_row, w));

        // Row h: Tinted footer key hints
        let full_hints = format!(
            " ↑↓/jk scroll · ←→/Tab item · / search · w wrap · y copy · d view:{} · q/Ctrl+O close",
            detail_level.label()
        );
        let compact_hints = format!(" ↑↓ · ←→ · / · w · d:{} · q", detail_level.label());
        let chosen_hints = if w >= 42 {
            truncate_to_width(&full_hints, w)
        } else {
            truncate_to_width(&compact_hints, w)
        };
        frame_lines.push(theme.fill_bg_line(&theme.surface_bg_sgr, &theme.dim(&chosen_hints), w));

        frame_lines.join("\n")
    }
}

fn layout_body_rows(
    body: &str,
    width: usize,
    wrap_lines: bool,
) -> (usize, Vec<(Option<usize>, String)>) {
    let raw_lines: Vec<&str> = if body.is_empty() {
        vec![""]
    } else {
        body.lines().collect()
    };
    let total_logical = raw_lines.len().max(1);
    let digits = total_logical.to_string().len().max(2);
    let gutter_w = digits + 2;
    let text_w = width.saturating_sub(gutter_w).max(1);

    let mut rows = Vec::with_capacity(total_logical);
    for (idx, raw) in raw_lines.iter().enumerate() {
        let line_no = idx + 1;
        if wrap_lines {
            let wrapped = soft_wrap_line(raw, text_w);
            for (sub, chunk) in wrapped.into_iter().enumerate() {
                rows.push((if sub == 0 { Some(line_no) } else { None }, chunk));
            }
        } else {
            let clean = sanitize_display_text(raw);
            rows.push((Some(line_no), truncate_to_width(&clean, text_w)));
        }
    }
    (digits, rows)
}

fn render_header_row(
    ledger: &TranscriptOutputLedger,
    selected_idx: usize,
    theme: &ResolvedTheme,
    width: usize,
) -> String {
    let right_hint = if width >= 44 {
        "Esc/Ctrl+O close "
    } else if width >= 30 {
        "Esc close "
    } else {
        ""
    };
    let left_plain = if let Some(item) = ledger.get(selected_idx) {
        let mut s = format!(
            " [{}/{}] {}: {}",
            selected_idx + 1,
            ledger.len(),
            item.kind.label(),
            sanitize_display_text(item.title.trim())
        );
        let clean_meta = sanitize_display_text(item.meta.trim());
        if !clean_meta.is_empty() {
            s.push_str(&format!(" · {clean_meta}"));
        }
        s
    } else {
        " [0/0] Output Inspector".to_string()
    };

    let rw = display_width(right_hint);
    let inner = if rw > 0 && width > rw + 6 {
        let left_budget = width.saturating_sub(rw + 1);
        let left_fit = truncate_to_width(&left_plain, left_budget);
        let lw = display_width(&left_fit);
        let gap = width.saturating_sub(lw + rw);
        format!(
            "{}{}{}",
            theme.paint(
                &format!("{}{}", theme.accent_sgr, theme.bold_sgr),
                &left_fit
            ),
            " ".repeat(gap),
            theme.dim(right_hint),
        )
    } else {
        let left_fit = truncate_to_width(&left_plain, width);
        theme.paint(
            &format!("{}{}", theme.accent_sgr, theme.bold_sgr),
            &left_fit,
        )
    };
    theme.fill_bg_line(&theme.surface_bg_sgr, &inner, width)
}

fn render_breadcrumb_row(
    ledger: &TranscriptOutputLedger,
    selected_idx: usize,
    theme: &ResolvedTheme,
    width: usize,
) -> String {
    let Some(cur) = ledger.get(selected_idx) else {
        let msg = truncate_to_width(" No inspectable outputs recorded yet.", width);
        return theme.dim(&msg);
    };

    let prev_item = selected_idx.checked_sub(1).and_then(|i| ledger.get(i));
    let next_item = ledger.get(selected_idx + 1);

    let row = if width < 28 {
        let cur_budget = width.saturating_sub(10).max(4);
        let cur_title = truncate_to_width(&sanitize_display_text(&cur.title), cur_budget);
        let left_arrow = if prev_item.is_some() { "◀ " } else { "  " };
        let right_arrow = if next_item.is_some() { " ▶" } else { "" };
        format!(
            " {}{}{}",
            theme.dim(left_arrow),
            theme.paint(
                &format!("{}{}", theme.accent_sgr, theme.bold_sgr),
                &format!("[● {cur_title}]")
            ),
            theme.dim(right_arrow),
        )
    } else {
        let side_budget = (width / 5).clamp(6, 18);
        let cur_budget = (width / 3).clamp(8, 28);
        let mut parts = Vec::new();
        if let Some(prev) = prev_item {
            let t = truncate_to_width(&sanitize_display_text(&prev.title), side_budget);
            parts.push(theme.dim(&format!("[◀ {t}]")));
        }
        let cur_t = truncate_to_width(&sanitize_display_text(&cur.title), cur_budget);
        parts.push(theme.paint(
            &format!("{}{}", theme.accent_sgr, theme.bold_sgr),
            &format!("[● {cur_t}]"),
        ));
        if let Some(next) = next_item {
            let t = truncate_to_width(&sanitize_display_text(&next.title), side_budget);
            parts.push(theme.dim(&format!("[{t} ▶]")));
        }
        let clean_sub = sanitize_display_text(cur.subtitle.trim());
        let clean_ts = sanitize_display_text(cur.timestamp.trim());
        if !clean_sub.is_empty() && width >= 60 {
            parts.push(theme.muted(&format!("· {}", truncate_to_width(&clean_sub, 20))));
        }
        if !clean_ts.is_empty() && width >= 54 {
            parts.push(theme.dim(&clean_ts));
        }
        format!(" {}", parts.join(" "))
    };
    truncate_ansi_to_width(&row, width)
}

fn highlight_search_matches(
    line: &str,
    query: &str,
    theme: &ResolvedTheme,
    is_active_line: bool,
) -> String {
    if theme.is_plain() {
        return line.to_string();
    }
    let needle = query.to_ascii_lowercase();
    if needle.is_empty() {
        return theme.paint(&theme.fg_sgr, line);
    }
    let hay = line.to_ascii_lowercase();
    if !hay.contains(&needle) {
        return theme.paint(&theme.fg_sgr, line);
    }
    let hl_sgr = if is_active_line {
        format!(
            "{}{}{}",
            theme.selection_bg_sgr, theme.warn_sgr, theme.bold_sgr
        )
    } else {
        format!("{}{}", theme.warn_sgr, theme.bold_sgr)
    };
    let mut out = String::with_capacity(line.len() + 32);
    let mut cursor = 0usize;
    while cursor < hay.len() {
        if let Some(rel) = hay[cursor..].find(&needle) {
            let start = cursor + rel;
            let end = start + needle.len();
            if start > cursor {
                out.push_str(&theme.paint(&theme.fg_sgr, &line[cursor..start]));
            }
            out.push_str(&format!("{hl_sgr}{}{}", &line[start..end], theme.reset_sgr));
            cursor = end;
        } else {
            out.push_str(&theme.paint(&theme.fg_sgr, &line[cursor..]));
            break;
        }
    }
    out
}
