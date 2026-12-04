//! Interactive in-place terminal selector (arrow keys + PageUp/PageDown + live fuzzy search +
//! horizontal tail scroll + badges + live preview + resize awareness) and masked secret / text prompts.

use std::io::{self, Write};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::autocomplete::fuzzy_score;
use crate::editor::{LineInputState, sanitize_paste_text};
use crate::terminal::{DockFrame, InlineDock, terminal_size_clamped};
use crate::theme::{ResolvedTheme, display_width, truncate_to_width};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectItem {
    pub id: String,
    pub label: String,
    pub badge: String,
    pub description: String,
}

#[derive(Debug, Clone)]
pub struct SelectorState {
    pub title: String,
    pub subtitle: String,
    pub items: Vec<SelectItem>,
    pub filter: String,
    filter_input: LineInputState,
    pub filtered_indices: Vec<usize>,
    pub selected: usize,
    pub scroll_offset: usize,
    pub max_visible: usize,
    pub searchable: bool,
}

impl SelectorState {
    pub fn new(
        title: impl Into<String>,
        subtitle: impl Into<String>,
        items: Vec<SelectItem>,
        searchable: bool,
    ) -> Self {
        let filtered_indices: Vec<usize> = (0..items.len()).collect();
        Self {
            title: title.into(),
            subtitle: subtitle.into(),
            items,
            filter: String::new(),
            filter_input: LineInputState::new(""),
            filtered_indices,
            selected: 0,
            scroll_offset: 0,
            max_visible: 10,
            searchable,
        }
    }

    pub fn select_by_id(&mut self, id: &str) {
        if let Some(pos) = self
            .filtered_indices
            .iter()
            .position(|&idx| self.items[idx].id == id)
        {
            self.selected = pos;
            self.ensure_visible();
        }
    }

    fn apply_filter_now(&mut self) {
        self.filter = self.filter_input.text().to_string();
        if self.filter.trim().is_empty() {
            self.filtered_indices = (0..self.items.len()).collect();
        } else {
            let mut scored: Vec<(i32, usize)> = self
                .items
                .iter()
                .enumerate()
                .filter_map(|(i, item)| {
                    let s1 = fuzzy_score(&item.label, &self.filter);
                    let s2 = fuzzy_score(&item.id, &self.filter);
                    let s3 = fuzzy_score(&item.description, &self.filter).map(|v| v / 3);
                    let best = [s1, s2, s3].into_iter().flatten().max()?;
                    Some((best, i))
                })
                .collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            self.filtered_indices = scored.into_iter().map(|(_, i)| i).collect();
        }
        self.selected = 0;
        self.scroll_offset = 0;
    }

    pub fn set_filter(&mut self, q: &str) {
        self.filter_input = LineInputState::new(q);
        self.apply_filter_now();
    }

    pub fn move_up(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        if self.selected == 0 {
            self.selected = self.filtered_indices.len() - 1;
        } else {
            self.selected -= 1;
        }
        self.ensure_visible();
    }

    pub fn move_down(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.filtered_indices.len();
        self.ensure_visible();
    }

    pub fn page_up(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        self.selected = self.selected.saturating_sub(self.max_visible);
        self.ensure_visible();
    }

    pub fn page_down(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        self.selected = (self.selected + self.max_visible).min(self.filtered_indices.len() - 1);
        self.ensure_visible();
    }

    fn ensure_visible(&mut self) {
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + self.max_visible {
            self.scroll_offset = self.selected + 1 - self.max_visible;
        }
    }

    pub fn current(&self) -> Option<&SelectItem> {
        self.filtered_indices
            .get(self.selected)
            .and_then(|&idx| self.items.get(idx))
    }

    /// Width-safe selector rendering (zero overflow even on 20-col terminals!).
    pub fn render_frame(&self, width: usize, theme: &ResolvedTheme) -> DockFrame {
        let w = width.max(16);
        let inner_w = w.saturating_sub(2);
        let mut lines = Vec::new();

        let title_str = format!(
            " {} ",
            truncate_to_width(&self.title, inner_w.saturating_sub(2))
        );
        let fill_w = inner_w.saturating_sub(display_width(&title_str));
        lines.push(format!(
            "{}{}{}{}",
            theme.paint(&theme.border_sgr, "╭"),
            theme.paint(
                &format!("{}{}", theme.accent_sgr, theme.bold_sgr),
                &title_str
            ),
            theme.paint(&theme.border_sgr, &"─".repeat(fill_w)),
            theme.paint(&theme.border_sgr, "╮")
        ));

        if !self.subtitle.is_empty() && inner_w >= 16 {
            let sub = truncate_to_width(&self.subtitle, inner_w.saturating_sub(2));
            let pad = inner_w.saturating_sub(2 + display_width(&sub));
            lines.push(format!(
                "{} {}{} {}",
                theme.paint(&theme.border_sgr, "│"),
                theme.paint(&theme.muted_sgr, &sub),
                " ".repeat(pad),
                theme.paint(&theme.border_sgr, "│")
            ));
        }

        let mut cursor = None;
        if self.searchable {
            let search_prefix = " Filter: ";
            let prompt_w = display_width(search_prefix);
            let avail = inner_w.saturating_sub(prompt_w + 1).max(1);
            let (shown, caret_off) = if self.filter_input.is_empty() {
                (truncate_to_width("type to filter...", avail), 0)
            } else {
                self.filter_input
                    .visible_window(self.filter_input.text(), avail)
            };
            let pad = inner_w.saturating_sub(prompt_w + display_width(&shown));
            let row_idx = lines.len();
            let text_sgr = if self.filter_input.is_empty() {
                &theme.dim_sgr
            } else {
                &theme.fg_sgr
            };
            lines.push(format!(
                "{}{}{}{}{}{}",
                theme.paint(&theme.border_sgr, "│"),
                theme.paint(&theme.muted_sgr, search_prefix),
                theme.paint(text_sgr, &shown),
                " ".repeat(pad),
                theme.reset_sgr,
                theme.paint(&theme.border_sgr, "│")
            ));
            let caret_col = 1 + prompt_w + caret_off;
            cursor = Some((row_idx, caret_col.min(w.saturating_sub(2))));
            lines.push(theme.paint(&theme.border_sgr, &format!("├{}┤", "─".repeat(inner_w))));
        }

        if self.filtered_indices.is_empty() {
            let empty = truncate_to_width("  No matching options", inner_w);
            let pad = inner_w.saturating_sub(display_width(&empty));
            lines.push(format!(
                "{}{}{}{}",
                theme.paint(&theme.border_sgr, "│"),
                theme.paint(&theme.dim_sgr, &empty),
                " ".repeat(pad),
                theme.paint(&theme.border_sgr, "│")
            ));
        } else {
            let visible = self.filtered_indices.len().min(self.max_visible);
            let end = (self.scroll_offset + visible).min(self.filtered_indices.len());
            let show_badges = inner_w >= 36;
            let max_badge = if show_badges {
                self.filtered_indices[self.scroll_offset..end]
                    .iter()
                    .map(|&i| {
                        if self.items[i].badge.is_empty() {
                            0
                        } else {
                            display_width(&self.items[i].badge) + 2
                        }
                    })
                    .max()
                    .unwrap_or(0)
                    .min((inner_w / 3).min(20))
            } else {
                0
            };

            let label_cap = inner_w
                .saturating_sub(3 + if max_badge > 0 { 1 + max_badge } else { 0 })
                .max(4);
            let max_label = self.filtered_indices[self.scroll_offset..end]
                .iter()
                .map(|&i| display_width(&self.items[i].label))
                .max()
                .unwrap_or(8)
                .min((inner_w / 2).max(12))
                .min(label_cap);

            let scrollable = self.filtered_indices.len() > visible;
            let thumb_pos = if scrollable && visible > 0 {
                let max_off = self.filtered_indices.len().saturating_sub(visible).max(1);
                (self.scroll_offset * (visible.saturating_sub(1))) / max_off
            } else {
                0
            };

            for (off, &item_idx) in self.filtered_indices[self.scroll_offset..end]
                .iter()
                .enumerate()
            {
                let item = &self.items[item_idx];
                let abs = self.scroll_offset + off;
                let is_sel = abs == self.selected;
                let marker = if is_sel { "▸" } else { " " };
                let lbl = truncate_to_width(&item.label, max_label);
                let lbl_pad = max_label.saturating_sub(display_width(&lbl));

                let badge_raw = if max_badge > 0 && !item.badge.is_empty() {
                    format!(
                        "[{}]",
                        truncate_to_width(&item.badge, max_badge.saturating_sub(2))
                    )
                } else {
                    String::new()
                };
                let badge_pad = max_badge.saturating_sub(display_width(&badge_raw));

                let prefix_used = 3
                    + display_width(&lbl)
                    + lbl_pad
                    + if max_badge > 0 {
                        1 + display_width(&badge_raw) + badge_pad
                    } else {
                        0
                    };
                let desc_budget = inner_w.saturating_sub(prefix_used + 2);
                let desc = if desc_budget >= 6 && !item.description.is_empty() {
                    truncate_to_width(&item.description, desc_budget)
                } else {
                    String::new()
                };
                let total_used = prefix_used
                    + if desc.is_empty() {
                        0
                    } else {
                        2 + display_width(&desc)
                    };
                let right_pad = inner_w.saturating_sub(total_used);

                let badge_sgr = if item.badge.contains('✓')
                    || item.badge.contains("OAuth")
                    || item.badge.contains("ready")
                {
                    &theme.ok_sgr
                } else if item.badge.contains("Local")
                    || item.badge.contains("Device")
                    || item.badge.contains("PKCE")
                {
                    &theme.accent_sgr
                } else {
                    &theme.muted_sgr
                };

                let bg = if is_sel { &theme.selection_bg_sgr } else { "" };
                let lbl_sgr = if is_sel {
                    format!("{}{}", theme.accent_sgr, theme.bold_sgr)
                } else {
                    theme.fg_sgr.clone()
                };
                let desc_sgr = if is_sel {
                    &theme.fg_sgr
                } else {
                    &theme.muted_sgr
                };

                let lbl_spaces = " ".repeat(lbl_pad);
                let mut row = if is_sel {
                    format!(
                        "{bg} {}{}{marker} {lbl}{lbl_spaces}{}",
                        theme.accent_sgr, theme.bold_sgr, theme.reset_sgr
                    )
                } else {
                    format!(
                        "{bg} {}{marker} {}{lbl_sgr}{lbl}{lbl_spaces}{}",
                        theme.accent_sgr, theme.reset_sgr, theme.reset_sgr
                    )
                };
                if max_badge > 0 {
                    row.push_str(&format!(
                        "{bg} {badge_sgr}{badge_raw}{}{}",
                        " ".repeat(badge_pad),
                        theme.reset_sgr
                    ));
                }
                if !desc.is_empty() {
                    row.push_str(&format!("{bg}  {desc_sgr}{desc}{}", theme.reset_sgr));
                }
                row.push_str(&format!("{bg}{}{}", " ".repeat(right_pad), theme.reset_sgr));

                let right_border = if scrollable && off == thumb_pos {
                    theme.paint(&theme.accent_sgr, "█")
                } else {
                    theme.paint(&theme.border_sgr, "│")
                };

                lines.push(format!(
                    "{}{}{}",
                    theme.paint(&theme.border_sgr, "│"),
                    row,
                    right_border
                ));
            }
        }

        let footer_hint = if self.filtered_indices.is_empty() {
            " Esc cancel ".to_string()
        } else {
            format!(
                " {}/{} · ↑↓ move · Enter select · Esc cancel ",
                self.selected + 1,
                self.filtered_indices.len()
            )
        };
        let fh = truncate_to_width(&footer_hint, inner_w.saturating_sub(2));
        let ffill = inner_w.saturating_sub(display_width(&fh));
        lines.push(format!(
            "{}{}{}{}",
            theme.paint(&theme.border_sgr, "╰"),
            theme.paint(&theme.dim_sgr, &fh),
            theme.paint(&theme.border_sgr, &"─".repeat(ffill)),
            theme.paint(&theme.border_sgr, "╯")
        ));

        DockFrame { lines, cursor }
    }
}

/// Runs an interactive raw-mode inline selector inside `dock`, firing `on_preview`
/// on arrow navigation, typing, backspace, clear, AND paste!
pub fn run_inline_selector<W, F>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    state: &mut SelectorState,
    mut on_preview: Option<F>,
) -> io::Result<Option<SelectItem>>
where
    W: Write,
    F: FnMut(&SelectItem, &mut ResolvedTheme),
{
    loop {
        let (w, rows) = terminal_size_clamped();
        state.max_visible = rows.saturating_sub(6).clamp(3, 12);
        let frame = state.render_frame(w, theme);
        dock.paint(writer, &frame)?;

        if !event::poll(Duration::from_millis(120))? {
            continue;
        }
        match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat => {
                match (k.code, k.modifiers) {
                    (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                        dock.clear(writer)?;
                        return Ok(None);
                    }
                    (KeyCode::Enter, _) => {
                        let chosen = state.current().cloned();
                        dock.clear(writer)?;
                        return Ok(chosen);
                    }
                    (KeyCode::Up, _)
                    | (KeyCode::Char('p'), KeyModifiers::CONTROL)
                    | (KeyCode::Char('k'), KeyModifiers::NONE)
                        if !state.searchable || k.code != KeyCode::Char('k') =>
                    {
                        state.move_up();
                        if let (Some(cb), Some(item)) = (on_preview.as_mut(), state.current()) {
                            cb(item, theme);
                        }
                    }
                    (KeyCode::Down, _)
                    | (KeyCode::Char('n'), KeyModifiers::CONTROL)
                    | (KeyCode::Char('j'), KeyModifiers::NONE)
                        if !state.searchable || k.code != KeyCode::Char('j') =>
                    {
                        state.move_down();
                        if let (Some(cb), Some(item)) = (on_preview.as_mut(), state.current()) {
                            cb(item, theme);
                        }
                    }
                    (KeyCode::PageUp, _) => {
                        state.page_up();
                        if let (Some(cb), Some(item)) = (on_preview.as_mut(), state.current()) {
                            cb(item, theme);
                        }
                    }
                    (KeyCode::PageDown, _) => {
                        state.page_down();
                        if let (Some(cb), Some(item)) = (on_preview.as_mut(), state.current()) {
                            cb(item, theme);
                        }
                    }
                    (KeyCode::Left, _) | (KeyCode::Char('b'), KeyModifiers::CONTROL)
                        if state.searchable =>
                    {
                        state.filter_input.move_left();
                    }
                    (KeyCode::Right, _) | (KeyCode::Char('f'), KeyModifiers::CONTROL)
                        if state.searchable =>
                    {
                        state.filter_input.move_right();
                    }
                    (KeyCode::Home, _) | (KeyCode::Char('a'), KeyModifiers::CONTROL)
                        if state.searchable =>
                    {
                        state.filter_input.move_home();
                    }
                    (KeyCode::End, _) | (KeyCode::Char('e'), KeyModifiers::CONTROL)
                        if state.searchable =>
                    {
                        state.filter_input.move_end();
                    }
                    (KeyCode::Delete, _) | (KeyCode::Char('d'), KeyModifiers::CONTROL)
                        if state.searchable =>
                    {
                        state.filter_input.delete_forward();
                        state.apply_filter_now();
                        if let (Some(cb), Some(item)) = (on_preview.as_mut(), state.current()) {
                            cb(item, theme);
                        }
                    }
                    (KeyCode::Char('w'), KeyModifiers::CONTROL) if state.searchable => {
                        state.filter_input.delete_word_backward();
                        state.apply_filter_now();
                        if let (Some(cb), Some(item)) = (on_preview.as_mut(), state.current()) {
                            cb(item, theme);
                        }
                    }
                    (KeyCode::Char('k'), KeyModifiers::CONTROL) if state.searchable => {
                        state.filter_input.kill_to_end();
                        state.apply_filter_now();
                        if let (Some(cb), Some(item)) = (on_preview.as_mut(), state.current()) {
                            cb(item, theme);
                        }
                    }
                    (KeyCode::Char('u'), KeyModifiers::CONTROL) if state.searchable => {
                        state.filter_input.clear();
                        state.apply_filter_now();
                        if let (Some(cb), Some(item)) = (on_preview.as_mut(), state.current()) {
                            cb(item, theme);
                        }
                    }
                    (KeyCode::Backspace, _) if state.searchable => {
                        state.filter_input.backspace();
                        state.apply_filter_now();
                        if let (Some(cb), Some(item)) = (on_preview.as_mut(), state.current()) {
                            cb(item, theme);
                        }
                    }
                    (KeyCode::Char(c), m)
                        if state.searchable
                            && !m.contains(KeyModifiers::CONTROL)
                            && !m.contains(KeyModifiers::ALT) =>
                    {
                        state.filter_input.insert_char(c);
                        state.apply_filter_now();
                        if let (Some(cb), Some(item)) = (on_preview.as_mut(), state.current()) {
                            cb(item, theme);
                        }
                    }
                    _ => {}
                }
            }
            Event::Paste(p) if state.searchable => {
                let clean = sanitize_paste_text(&p)
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                state.filter_input.insert_str(&clean);
                state.apply_filter_now();
                if let (Some(cb), Some(item)) = (on_preview.as_mut(), state.current()) {
                    cb(item, theme);
                }
            }
            Event::Resize(new_w, _) => {
                dock.handle_resize(new_w as usize);
            }
            _ => {}
        }
    }
}

/// Result of `run_secret_prompt_with_actions`: supports submit, cancel, or `Ctrl+O` browser launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretPromptOutcome {
    Submitted(String),
    OpenBrowser,
    Cancelled,
}

/// Interactive masked secret input box (`••••••••`) with full cursor navigation (`Left`/`Right`/
/// `Home`/`End`/`Delete`/`Ctrl+W`), bracketed paste, `Ctrl+R` reveal tail, optional `Ctrl+O`
/// browser launch, and inline error messaging (so 401 never ejects the user!).
#[allow(clippy::too_many_arguments)]
pub fn run_secret_prompt_interactive<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &ResolvedTheme,
    title: &str,
    hint: &str,
    initial_error: Option<&str>,
    allow_empty: bool,
    allow_open_browser: bool,
) -> io::Result<SecretPromptOutcome> {
    let mut input = LineInputState::new("");
    let mut reveal_tail = false;
    let mut err_note: Option<String> = initial_error.map(ToString::to_string);

    loop {
        let (w, _) = terminal_size_clamped();
        let inner_w = w.saturating_sub(2).max(14);
        let mut lines = Vec::new();
        let t = format!(" {} ", truncate_to_width(title, inner_w.saturating_sub(2)));
        let fill = inner_w.saturating_sub(display_width(&t));
        lines.push(format!(
            "{}{}{}{}",
            theme.paint(&theme.border_sgr, "╭"),
            theme.paint(&format!("{}{}", theme.accent_sgr, theme.bold_sgr), &t),
            theme.paint(&theme.border_sgr, &"─".repeat(fill)),
            theme.paint(&theme.border_sgr, "╮")
        ));
        if let Some(err) = &err_note {
            let h = truncate_to_width(err, inner_w.saturating_sub(2));
            let hpad = inner_w.saturating_sub(2 + display_width(&h));
            lines.push(format!(
                "{} {}{} {}",
                theme.paint(&theme.border_sgr, "│"),
                theme.paint(&theme.error_sgr, &h),
                " ".repeat(hpad),
                theme.paint(&theme.border_sgr, "│")
            ));
        } else if !hint.is_empty() {
            let h = truncate_to_width(hint, inner_w.saturating_sub(2));
            let hpad = inner_w.saturating_sub(2 + display_width(&h));
            lines.push(format!(
                "{} {}{} {}",
                theme.paint(&theme.border_sgr, "│"),
                theme.paint(&theme.muted_sgr, &h),
                " ".repeat(hpad),
                theme.paint(&theme.border_sgr, "│")
            ));
        }
        let prefix = " Key: ";
        let prefix_w = display_width(prefix);
        let max_disp = inner_w.saturating_sub(prefix_w + 1).max(1);
        let row_idx = lines.len();
        let (shown, caret_off) = if input.is_empty() {
            (
                truncate_to_width("paste or type secret key...", max_disp),
                0,
            )
        } else {
            let chars: Vec<char> = input.text().chars().collect();
            let masked_full: String = if reveal_tail && chars.len() > 4 {
                let dots = "•".repeat(chars.len() - 4);
                let tail: String = chars[chars.len() - 4..].iter().collect();
                format!("{dots}{tail}")
            } else if reveal_tail {
                input.text().to_string()
            } else {
                "•".repeat(chars.len())
            };
            input.visible_window(&masked_full, max_disp)
        };
        let pad = inner_w.saturating_sub(prefix_w + display_width(&shown));
        let sgr = if input.is_empty() {
            &theme.dim_sgr
        } else {
            &theme.fg_sgr
        };
        lines.push(format!(
            "{}{}{}{}{}",
            theme.paint(&theme.border_sgr, "│"),
            theme.paint(&theme.accent_sgr, prefix),
            theme.paint(sgr, &shown),
            " ".repeat(pad),
            theme.paint(&theme.border_sgr, "│")
        ));
        let footer = if allow_open_browser {
            " Enter verify & save · Ctrl+O open key page · Ctrl+R reveal · Esc cancel "
        } else {
            " Enter verify & save · Ctrl+R reveal tail · Esc cancel "
        };
        let fh = truncate_to_width(footer, inner_w.saturating_sub(2));
        let ffill = inner_w.saturating_sub(display_width(&fh));
        lines.push(format!(
            "{}{}{}{}",
            theme.paint(&theme.border_sgr, "╰"),
            theme.paint(&theme.dim_sgr, &fh),
            theme.paint(&theme.border_sgr, &"─".repeat(ffill)),
            theme.paint(&theme.border_sgr, "╯")
        ));
        let caret_col = (1 + prefix_w + caret_off).min(w.saturating_sub(2));
        dock.paint(
            writer,
            &DockFrame {
                lines,
                cursor: Some((row_idx, caret_col)),
            },
        )?;

        if !event::poll(Duration::from_millis(120))? {
            continue;
        }
        match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat => {
                match (k.code, k.modifiers) {
                    (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                        dock.clear(writer)?;
                        return Ok(SecretPromptOutcome::Cancelled);
                    }
                    (KeyCode::Char('o'), KeyModifiers::CONTROL) if allow_open_browser => {
                        dock.clear(writer)?;
                        return Ok(SecretPromptOutcome::OpenBrowser);
                    }
                    (KeyCode::Enter, _) => {
                        let trimmed = input.text().trim().to_string();
                        if trimmed.is_empty() && !allow_empty {
                            err_note = Some(
                                "Please paste or type an API key (or press Esc to cancel).".into(),
                            );
                            continue;
                        }
                        dock.clear(writer)?;
                        return Ok(SecretPromptOutcome::Submitted(trimmed));
                    }
                    (KeyCode::Char('r'), KeyModifiers::CONTROL) => {
                        reveal_tail = !reveal_tail;
                    }
                    (KeyCode::Left, _) | (KeyCode::Char('b'), KeyModifiers::CONTROL) => {
                        input.move_left();
                    }
                    (KeyCode::Right, _) | (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
                        input.move_right();
                    }
                    (KeyCode::Home, _) | (KeyCode::Char('a'), KeyModifiers::CONTROL) => {
                        input.move_home();
                    }
                    (KeyCode::End, _) | (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
                        input.move_end();
                    }
                    (KeyCode::Delete, _) | (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
                        input.delete_forward();
                        err_note = None;
                    }
                    (KeyCode::Char('w'), KeyModifiers::CONTROL) => {
                        input.delete_word_backward();
                        err_note = None;
                    }
                    (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
                        input.kill_to_end();
                        err_note = None;
                    }
                    (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                        input.clear();
                        err_note = None;
                    }
                    (KeyCode::Backspace, _) => {
                        input.backspace();
                        err_note = None;
                    }
                    (KeyCode::Char(c), m)
                        if !m.contains(KeyModifiers::CONTROL) && !m.contains(KeyModifiers::ALT) =>
                    {
                        input.insert_char(c);
                        err_note = None;
                    }
                    _ => {}
                }
            }
            Event::Paste(p) => {
                let clean = sanitize_paste_text(&p)
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                input.insert_str(&clean);
                err_note = None;
            }
            Event::Resize(new_w, _) => {
                dock.handle_resize(new_w as usize);
            }
            _ => {}
        }
    }
}

/// Interactive masked secret input box (`••••••••`) supporting full cursor editing, bracketed paste,
/// `Ctrl+R` reveal last-4, empty-Enter feedback, and `Esc` cancel.
pub fn run_secret_prompt<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &ResolvedTheme,
    title: &str,
    hint: &str,
    allow_empty: bool,
) -> io::Result<Option<String>> {
    match run_secret_prompt_interactive(writer, dock, theme, title, hint, None, allow_empty, false)?
    {
        SecretPromptOutcome::Submitted(s) => Ok(Some(s)),
        SecretPromptOutcome::OpenBrowser | SecretPromptOutcome::Cancelled => Ok(None),
    }
}

/// Interactive single-line text input box with full cursor navigation (`Left`/`Right`/`Home`/`End`/
/// `Delete`/`Ctrl+W`), horizontal scroll window, default prefill & `Esc` cancel.
pub fn run_text_prompt<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &ResolvedTheme,
    title: &str,
    hint: &str,
    initial: &str,
) -> io::Result<Option<String>> {
    let mut input = LineInputState::new(initial);
    loop {
        let (w, _) = terminal_size_clamped();
        let inner_w = w.saturating_sub(2).max(14);
        let mut lines = Vec::new();
        let t = format!(" {} ", truncate_to_width(title, inner_w.saturating_sub(2)));
        let fill = inner_w.saturating_sub(display_width(&t));
        lines.push(format!(
            "{}{}{}{}",
            theme.paint(&theme.border_sgr, "╭"),
            theme.paint(&format!("{}{}", theme.accent_sgr, theme.bold_sgr), &t),
            theme.paint(&theme.border_sgr, &"─".repeat(fill)),
            theme.paint(&theme.border_sgr, "╮")
        ));
        if !hint.is_empty() {
            let h = truncate_to_width(hint, inner_w.saturating_sub(2));
            let hpad = inner_w.saturating_sub(2 + display_width(&h));
            lines.push(format!(
                "{} {}{} {}",
                theme.paint(&theme.border_sgr, "│"),
                theme.paint(&theme.muted_sgr, &h),
                " ".repeat(hpad),
                theme.paint(&theme.border_sgr, "│")
            ));
        }
        let prefix = " > ";
        let prefix_w = display_width(prefix);
        let max_disp = inner_w.saturating_sub(prefix_w + 1).max(1);
        let (shown, caret_off) = input.visible_window(input.text(), max_disp);
        let pad = inner_w.saturating_sub(prefix_w + display_width(&shown));
        let row_idx = lines.len();
        lines.push(format!(
            "{}{}{}{}{}",
            theme.paint(&theme.border_sgr, "│"),
            theme.paint(&theme.accent_sgr, prefix),
            theme.paint(&theme.fg_sgr, &shown),
            " ".repeat(pad),
            theme.paint(&theme.border_sgr, "│")
        ));
        let fh = truncate_to_width(
            " Enter confirm · ←→ edit · Ctrl+U clear · Esc cancel ",
            inner_w.saturating_sub(2),
        );
        let ffill = inner_w.saturating_sub(display_width(&fh));
        lines.push(format!(
            "{}{}{}{}",
            theme.paint(&theme.border_sgr, "╰"),
            theme.paint(&theme.dim_sgr, &fh),
            theme.paint(&theme.border_sgr, &"─".repeat(ffill)),
            theme.paint(&theme.border_sgr, "╯")
        ));
        let caret_col = (1 + prefix_w + caret_off).min(w.saturating_sub(2));
        dock.paint(
            writer,
            &DockFrame {
                lines,
                cursor: Some((row_idx, caret_col)),
            },
        )?;

        if !event::poll(Duration::from_millis(120))? {
            continue;
        }
        match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat => {
                match (k.code, k.modifiers) {
                    (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                        dock.clear(writer)?;
                        return Ok(None);
                    }
                    (KeyCode::Enter, _) => {
                        dock.clear(writer)?;
                        return Ok(Some(input.text().trim().to_string()));
                    }
                    (KeyCode::Left, _) | (KeyCode::Char('b'), KeyModifiers::CONTROL) => {
                        input.move_left();
                    }
                    (KeyCode::Right, _) | (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
                        input.move_right();
                    }
                    (KeyCode::Home, _) | (KeyCode::Char('a'), KeyModifiers::CONTROL) => {
                        input.move_home();
                    }
                    (KeyCode::End, _) | (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
                        input.move_end();
                    }
                    (KeyCode::Delete, _) | (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
                        input.delete_forward();
                    }
                    (KeyCode::Char('w'), KeyModifiers::CONTROL) => {
                        input.delete_word_backward();
                    }
                    (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
                        input.kill_to_end();
                    }
                    (KeyCode::Char('u'), KeyModifiers::CONTROL) => input.clear(),
                    (KeyCode::Backspace, _) => input.backspace(),
                    (KeyCode::Char(c), m)
                        if !m.contains(KeyModifiers::CONTROL) && !m.contains(KeyModifiers::ALT) =>
                    {
                        input.insert_char(c);
                    }
                    _ => {}
                }
            }
            Event::Paste(p) => {
                let clean = sanitize_paste_text(&p)
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                input.insert_str(&clean);
            }
            Event::Resize(new_w, _) => {
                dock.handle_resize(new_w as usize);
            }
            _ => {}
        }
    }
}

/// Masks a secret string cleanly (`••••••••` or `••••a7f9` when `reveal_tail` is true).
pub fn mask_secret_preview(secret: &str, reveal_tail: bool, max_cols: usize) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.is_empty() || max_cols == 0 {
        return String::new();
    }
    let raw = if reveal_tail && chars.len() > 4 {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        let dots = "•".repeat((chars.len() - 4).min(max_cols.saturating_sub(4)));
        format!("{dots}{tail}")
    } else {
        "•".repeat(chars.len().min(max_cols))
    };
    truncate_to_width(&raw, max_cols)
}
