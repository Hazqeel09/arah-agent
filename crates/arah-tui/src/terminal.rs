//! RAII raw-mode `TerminalGuard` (Bracketed Paste, selective Kitty Keyboard Protocol `CSI > 1 u`
//! excluding tmux/screen/xterm-256color, DEC 2026 safety, panic hook restoration) and
//! zero-flicker width-clamped `InlineDock` viewport engine with resize reflow tracking.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::terminal::{self, disable_raw_mode, enable_raw_mode};

use crate::autocomplete::{is_currency_amount_query, is_path_word};
use crate::renderer::{DEC_2026_BEGIN, DEC_2026_END};
use crate::theme::{
    ResolvedTheme, display_width, osc9_4_progress, osc7501_program_status, truncate_ansi_to_width,
    truncate_to_width, visible_width,
};

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static KITTY_PUSHED: AtomicBool = AtomicBool::new(false);
static ALT_SCREEN_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
pub(crate) fn is_alt_screen_active() -> bool {
    ALT_SCREEN_ACTIVE.load(Ordering::SeqCst)
}

/// Sequence unconditionally written on graceful exit, Drop, or panic to guarantee
/// the user's terminal is never left trapped in raw mode, sync-hold, Kitty keyboard,
/// autowrap-off, or bracketed paste.
pub fn terminal_restore_sequence() -> String {
    terminal_restore_sequence_for(KITTY_PUSHED.load(Ordering::SeqCst))
}

/// Deterministic helper exposing the exact restore sequence for both Kitty & non-Kitty modes.
pub fn terminal_restore_sequence_for(kitty_pushed: bool) -> String {
    let mut seq = String::with_capacity(96);
    // Re-enable autowrap (?7h), end DEC 2026 sync hold (?2026l), disable bracketed paste (?2004l)
    seq.push_str("\x1b[?7h");
    seq.push_str(DEC_2026_END);
    seq.push_str("\x1b[?2004l");
    if kitty_pushed {
        // Pop active Kitty keyboard protocol level + clean stale levels (per prime-agent)
        seq.push_str("\x1b[<u");
    }
    seq.push_str("\x1b[>4;0m");
    let is_dumb = std::env::var("TERM")
        .map(|t| t.eq_ignore_ascii_case("dumb"))
        .unwrap_or(false);
    if !is_dumb {
        seq.push_str(&osc9_4_progress(0, 0));
        seq.push_str(&osc7501_program_status(
            "clear",
            None,
            None,
            "arah-agent",
            None,
        ));
    }
    seq.push_str("\x1b[0m\x1b[?25h");
    seq
}

/// Immediately writes the emergency restore sequence and exits raw mode.
/// Safe to invoke from panic hooks, Drop, or SIGTERM/SIGINT handlers.
pub fn emergency_restore_terminal() {
    let mut out = io::stdout();
    let was_term = emergency_restore_to(&mut out);
    if was_term {
        let _ = disable_raw_mode();
    }
}

/// Writes emergency terminal restore sequences (alternate-screen exit and/or raw-mode
/// cleanup) to `writer`, returning `true` when `TERMINAL_ACTIVE` was set.
pub(crate) fn emergency_restore_to(writer: &mut impl Write) -> bool {
    let was_alt = ALT_SCREEN_ACTIVE.swap(false, Ordering::SeqCst);
    let was_term = TERMINAL_ACTIVE.swap(false, Ordering::SeqCst);
    if was_alt {
        let _ = writer.write_all(b"\x1b[?25h\x1b[?1049l");
    }
    if was_term {
        let kitty = KITTY_PUSHED.swap(false, Ordering::SeqCst);
        let _ = write!(writer, "{}", terminal_restore_sequence_for(kitty));
    }
    if was_alt || was_term {
        let _ = writer.flush();
    }
    was_term
}

/// RAII alternate-screen guard (`\x1b[?1049h` / `\x1b[?1049l`).
/// Coordinates with `ALT_SCREEN_ACTIVE` so `leave()`, `Drop`, and
/// `emergency_restore_terminal()` never leave a terminal stranded in the
/// alternate screen and never double-emit the exit sequence.
pub struct AltScreenGuard {
    active: bool,
}

impl AltScreenGuard {
    pub fn enter(writer: &mut impl Write) -> io::Result<Self> {
        writer.write_all(b"\x1b[?1049h\x1b[?25l\x1b[H")?;
        writer.flush()?;
        ALT_SCREEN_ACTIVE.store(true, Ordering::SeqCst);
        Ok(Self { active: true })
    }

    pub fn leave(&mut self, writer: &mut impl Write) -> io::Result<()> {
        if self.active {
            self.active = false;
            if ALT_SCREEN_ACTIVE.swap(false, Ordering::SeqCst) {
                writer.write_all(b"\x1b[?25h\x1b[?1049l")?;
                writer.flush()?;
            }
        }
        Ok(())
    }
}

impl Drop for AltScreenGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            if ALT_SCREEN_ACTIVE.swap(false, Ordering::SeqCst) {
                let mut out = io::stdout();
                let _ = out.write_all(b"\x1b[?25h\x1b[?1049l");
                let _ = out.flush();
            }
        }
    }
}

/// RAII terminal session guard:
/// - Enters raw mode
/// - Enables Bracketed Paste (`DECSET 2004`)
/// - Pushes Kitty Keyboard Protocol disambiguation (`CSI > 1 u`) ONLY on verified
///   direct Kitty-capable terminals outside tmux/screen
/// - Installs a chain-preserving panic hook so panics always restore cooked mode
pub struct TerminalGuard {
    kitty_pushed: bool,
}

impl TerminalGuard {
    pub fn enter() -> io::Result<Self> {
        if !PANIC_HOOK_INSTALLED.swap(true, Ordering::SeqCst) {
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                emergency_restore_terminal();
                prev(info);
            }));
        }

        enable_raw_mode()?;
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);

        let push_kitty = Self::should_push_kitty();
        KITTY_PUSHED.store(push_kitty, Ordering::SeqCst);
        let mut out = io::stdout();
        // Reset modifyOtherKeys (\x1b[>4;0m), enable bracketed paste, optionally push Kitty flag 1
        if push_kitty {
            let _ = write!(out, "\x1b[>4;0m\x1b[?2004h\x1b[>1u");
        } else {
            let _ = write!(out, "\x1b[>4;0m\x1b[?2004h");
        }
        let _ = out.flush();
        Ok(Self {
            kitty_pushed: push_kitty,
        })
    }

    /// Strict allowlist modeled on `prime-agent/crates/pa-tui/src/enhanced_keys.rs`:
    /// NEVER blasts `\x1b[>1u` onto generic `xterm-256color`, legacy Terminal.app,
    /// `TERM=dumb`, or multiplexers (`TMUX` / `STY` GNU Screen).
    pub fn should_push_kitty() -> bool {
        if std::env::var("TMUX").is_ok() || std::env::var("STY").is_ok() {
            return false;
        }
        let term = std::env::var("TERM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if term == "dumb" || term.starts_with("screen") || term.starts_with("tmux") {
            return false;
        }
        if std::env::var("KITTY_WINDOW_ID").is_ok()
            || std::env::var("GHOSTTY_RESOURCES_DIR").is_ok()
            || std::env::var("WEZTERM_PANE").is_ok()
        {
            return true;
        }
        let tp = std::env::var("TERM_PROGRAM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        matches!(
            tp.as_str(),
            "ghostty" | "kitty" | "wezterm" | "iterm.app" | "rio" | "foot" | "alacritty" | "vscode"
        ) || term.contains("ghostty")
            || term.contains("kitty")
            || term.contains("foot")
    }

    pub fn kitty_enabled(&self) -> bool {
        self.kitty_pushed
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        emergency_restore_terminal();
    }
}

/// Returns current terminal `(cols, rows)` clamped to safe minimums `(20, 6)`.
pub fn terminal_size_clamped() -> (usize, usize) {
    let (c, r) = terminal::size().unwrap_or((100, 30));
    ((c as usize).max(20), (r as usize).max(6))
}

/// Zero-flicker inline-viewport manager (inspired by `oh-my-pi` normal-screen inline mode):
/// - Keeps native terminal scrollback 100% intact for copy/paste & terminal search.
/// - Clamps every rendered dock line to terminal width via `truncate_ansi_to_width` AND
///   disables autowrap (`\x1b[?7l`...`\x1b[?7h`) inside DEC 2026 so rows can NEVER wrap unexpectedly.
/// - Tracks exact per-row widths so `handle_resize(new_cols)` computes reflowed physical rows
///   without stranding ghost borders in scrollback!
#[derive(Debug, Default)]
pub struct InlineDock {
    rendered_rows: usize,
    cursor_row_in_dock: usize,
    last_row_widths: Vec<usize>,
    last_cols: usize,
    last_frame: Option<DockFrame>,
}

/// Logical frame painted into `InlineDock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockFrame {
    pub lines: Vec<String>,
    /// Optional `(row_index_in_lines, display_col)` where hardware cursor should park
    /// (for accurate IME candidate windows & blinking caret).
    pub cursor: Option<(usize, usize)>,
}

impl InlineDock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn rendered_rows(&self) -> usize {
        self.rendered_rows
    }

    /// Recomputes how many physical terminal rows the previously painted dock occupies
    /// after a terminal resize (`Event::Resize(new_cols, _)`), preventing ghost lines!
    pub fn handle_resize(&mut self, new_cols: usize) {
        let cols = new_cols.max(1);
        if self.rendered_rows == 0 || self.last_row_widths.is_empty() || cols == self.last_cols {
            self.last_cols = cols;
            return;
        }
        let mut total_phys = 0usize;
        let mut cursor_phys = 0usize;
        for (idx, &w) in self.last_row_widths.iter().enumerate() {
            let phys = w.max(1).div_ceil(cols);
            if idx < self.cursor_row_in_dock {
                cursor_phys += phys;
            }
            total_phys += phys;
        }
        self.rendered_rows = total_phys;
        self.cursor_row_in_dock = cursor_phys.min(total_phys.saturating_sub(1));
        self.last_cols = cols;
        self.last_frame = None;
    }

    /// Formats a DEC 2026 atomic erase-and-repaint payload for `frame` clamped to `cols`
    /// (pure function so unit tests can inspect exact ANSI cursor & width clamping!).
    pub fn build_paint_sequence_for_width(&mut self, frame: &DockFrame, cols: usize) -> String {
        let max_cols = cols.max(16);
        let mut buf = String::with_capacity(1024);
        buf.push_str(DEC_2026_BEGIN);
        // Hide cursor & disable autowrap while updating (prevents wrap-induced scrollback smudging!)
        buf.push_str("\x1b[?25l\x1b[?7l");
        self.append_clear_sequence(&mut buf);
        self.append_frame_body(&mut buf, frame, max_cols);
        // Restore autowrap before ending DEC 2026 batch
        buf.push_str("\x1b[?7h");
        buf.push_str(DEC_2026_END);
        buf
    }

    /// Formats a single DEC 2026 atomic payload that clears the existing dock, writes
    /// `committed` into permanent scrollback (with autowrap enabled), and repaints `frame`
    /// clamped to `cols` without any intermediate flash.
    pub fn build_commit_above_and_paint_sequence_for_width(
        &mut self,
        committed: &str,
        frame: &DockFrame,
        cols: usize,
    ) -> String {
        let max_cols = cols.max(16);
        let mut buf = String::with_capacity(committed.len() + 1024);
        buf.push_str(DEC_2026_BEGIN);
        buf.push_str("\x1b[?25l");
        self.append_clear_sequence(&mut buf);
        if !committed.is_empty() {
            buf.push_str("\x1b[?7h");
            let normalized = normalize_crlf(committed);
            buf.push_str(&normalized);
            if !normalized.ends_with("\r\n") {
                buf.push_str("\r\n");
            }
            buf.push_str("\x1b[0m");
        }
        buf.push_str("\x1b[?7l");
        self.append_frame_body(&mut buf, frame, max_cols);
        buf.push_str("\x1b[?7h");
        buf.push_str(DEC_2026_END);
        buf
    }

    fn append_frame_body(&mut self, buf: &mut String, frame: &DockFrame, max_cols: usize) {
        let total = frame.lines.len();
        let mut widths = Vec::with_capacity(total);
        for (i, line) in frame.lines.iter().enumerate() {
            let clamped = truncate_ansi_to_width(line, max_cols);
            widths.push(visible_width(&clamped));
            buf.push_str(&clamped);
            buf.push_str("\x1b[0m\x1b[K");
            if i + 1 < total {
                buf.push_str("\r\n");
            }
        }

        if let Some((target_row, target_col)) = frame.cursor {
            let clamped_row = target_row.min(total.saturating_sub(1));
            let last_row = total.saturating_sub(1);
            let up = last_row.saturating_sub(clamped_row);
            if up > 0 {
                buf.push_str(&format!("\x1b[{up}A"));
            }
            buf.push('\r');
            let safe_col = target_col.min(max_cols.saturating_sub(1));
            if safe_col > 0 {
                buf.push_str(&format!("\x1b[{safe_col}C"));
            }
            buf.push_str("\x1b[?25h");
            self.cursor_row_in_dock = clamped_row;
        } else {
            self.cursor_row_in_dock = total.saturating_sub(1);
        }

        self.rendered_rows = total;
        self.last_row_widths = widths;
        self.last_cols = max_cols;
    }

    pub fn build_paint_sequence(&mut self, frame: &DockFrame) -> String {
        let (cols, _) = terminal_size_clamped();
        self.build_paint_sequence_for_width(frame, cols)
    }

    /// Erases the mutable dock cleanly from screen (used before committing settled output
    /// into scrollback or when exiting).
    pub fn build_clear_sequence(&mut self) -> String {
        if self.rendered_rows == 0 {
            return String::new();
        }
        let mut buf = String::with_capacity(64);
        buf.push_str(DEC_2026_BEGIN);
        self.append_clear_sequence(&mut buf);
        buf.push_str("\x1b[?7h\x1b[?25h");
        buf.push_str(DEC_2026_END);
        self.rendered_rows = 0;
        self.cursor_row_in_dock = 0;
        self.last_row_widths.clear();
        self.last_frame = None;
        buf
    }

    fn append_clear_sequence(&self, buf: &mut String) {
        if self.rendered_rows == 0 {
            return;
        }
        if self.cursor_row_in_dock > 0 {
            buf.push_str(&format!("\x1b[{}A", self.cursor_row_in_dock));
        }
        buf.push_str("\r\x1b[J");
    }

    /// Paints `frame` to `writer` atomically ONLY when content, cursor, or width changed
    /// (zero redundant repaints on idle ticks — zero cursor jitter & zero idle SSH bandwidth!).
    pub fn paint<W: Write>(&mut self, writer: &mut W, frame: &DockFrame) -> io::Result<()> {
        let (cols, _) = terminal_size_clamped();
        let max_cols = cols.max(16);
        if self.last_frame.as_ref() == Some(frame) && self.last_cols == max_cols {
            return Ok(());
        }
        let seq = self.build_paint_sequence_for_width(frame, max_cols);
        self.last_frame = Some(frame.clone());
        writer.write_all(seq.as_bytes())?;
        writer.flush()
    }

    /// Clears the active dock from `writer`.
    pub fn clear<W: Write>(&mut self, writer: &mut W) -> io::Result<()> {
        let seq = self.build_clear_sequence();
        if !seq.is_empty() {
            writer.write_all(seq.as_bytes())?;
            writer.flush()?;
        }
        Ok(())
    }

    /// Commits permanent output (`text`) above the dock into real terminal scrollback!
    /// Works reliably in raw mode by normalizing `\n` -> `\r\n`.
    pub fn commit_above<W: Write>(&mut self, writer: &mut W, text: &str) -> io::Result<()> {
        self.clear(writer)?;
        let normalized = normalize_crlf(text);
        writer.write_all(normalized.as_bytes())?;
        if !normalized.ends_with("\r\n") {
            writer.write_all(b"\r\n")?;
        }
        writer.flush()
    }

    /// Atomically clears the active dock, writes `committed` into permanent scrollback,
    /// and repaints `frame` inside ONE single `DEC_2026_BEGIN`..`DEC_2026_END` batch
    /// with a single flush (eliminating popup flicker on streaming commits).
    pub fn commit_above_and_paint(
        &mut self,
        writer: &mut impl Write,
        committed: &str,
        frame: &DockFrame,
    ) -> io::Result<()> {
        let (cols, _) = terminal_size_clamped();
        let max_cols = cols.max(16);
        let seq = self.build_commit_above_and_paint_sequence_for_width(committed, frame, max_cols);
        self.last_frame = Some(frame.clone());
        writer.write_all(seq.as_bytes())?;
        writer.flush()
    }
}

/// Normalizes bare `\n` into `\r\n` so output printed while in raw mode aligns to column 0.
pub fn normalize_crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut prev_cr = false;
    for ch in text.chars() {
        if ch == '\n' && !prev_cr {
            out.push('\r');
        }
        out.push(ch);
        prev_cr = ch == '\r';
    }
    out
}

/// Composes the full interactive bottom dock with strict vertical & horizontal height caps:
/// 1. Optional active toast/status banner
/// 2. Optional live `/` or `@` AutocompletePopup (clamped to available terminal rows)
/// 3. Hairline-framed composer box (max 8 visible rows with vertical viewport scrolling +
///    live dim inline ghost argument hint when typing `/tool `, `/vfs `, `/refine `, etc.)
/// 4. Crisp 1-line status footer (profile · model · guards · hints)
#[allow(clippy::too_many_arguments)]
pub fn build_composer_dock_frame(
    width: usize,
    theme: &ResolvedTheme,
    composer_lines: &[String],
    cursor_vrow: usize,
    cursor_vcol: usize,
    is_empty: bool,
    placeholder: &str,
    popup_lines: &[String],
    toast: Option<&str>,
    footer_left: &str,
    footer_right: &str,
) -> DockFrame {
    build_composer_dock_frame_bounded(
        width,
        30,
        theme,
        composer_lines,
        cursor_vrow,
        cursor_vcol,
        is_empty,
        placeholder,
        None,
        popup_lines,
        toast,
        footer_left,
        footer_right,
    )
}

/// Fixed priority group for banners docked above the composer (modeled on `t3code` `ComposerBannerStack`):
/// `Environment` (guards, watchdog, chord) always stays above `Attention` (pending gates, toast)
/// so rows never jump position as notices arrive or dismiss.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BannerGroup {
    Environment = 0,
    Attention = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticTone {
    Muted,
    Dim,
    Accent,
    Ok,
    Warn,
    Error,
}

impl SemanticTone {
    pub fn sgr(self, theme: &ResolvedTheme) -> &str {
        match self {
            Self::Muted => &theme.muted_sgr,
            Self::Dim => &theme.dim_sgr,
            Self::Accent => &theme.accent_sgr,
            Self::Ok => &theme.ok_sgr,
            Self::Warn => &theme.warn_sgr,
            Self::Error => &theme.error_sgr,
        }
    }
}

/// Priority banner row tucked flush above the composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockBanner {
    pub group: BannerGroup,
    pub tone: SemanticTone,
    pub badge: String,
    pub text: String,
}

/// Semantically colored footer segment with explicit drop priority (`lower = keep longer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FooterSegment {
    pub text: String,
    pub tone: SemanticTone,
    pub priority: u8,
}

impl FooterSegment {
    pub fn new(text: impl Into<String>, tone: SemanticTone, priority: u8) -> Self {
        Self {
            text: text.into(),
            tone,
            priority,
        }
    }
}

/// Token-level composer row syntax coloring (matching `prime-agent/chat_slash.rs` & `t3code`):
/// `/command` in accent, `@file` in ok/green, `$skill` & `#anchor` in warn, paste chips in accent.
pub fn highlight_composer_row(
    theme: &ResolvedTheme,
    row_text: &str,
    is_first_line: bool,
) -> String {
    if row_text.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(row_text.len() + 32);
    let mut chars = row_text.char_indices().peekable();
    let mut at_line_start = is_first_line;

    while let Some((idx, ch)) = chars.next() {
        if ch.is_whitespace() {
            out.push(ch);
            if idx == 0 {
                at_line_start = false;
            }
            continue;
        }
        // Check for `[paste #...]` chip
        if ch == '[' && row_text[idx..].starts_with("[paste #") {
            let mut end = row_text.len();
            for (ci, cc) in chars.by_ref() {
                if cc == ']' {
                    end = ci + cc.len_utf8();
                    break;
                }
            }
            let tok = &row_text[idx..end];
            out.push_str(&format!(
                "{}{}{tok}{}{}",
                theme.accent_sgr, theme.bold_sgr, theme.reset_sgr, theme.surface_bg_sgr
            ));
            at_line_start = false;
            continue;
        }
        // Scan contiguous non-whitespace word
        let mut end = idx + ch.len_utf8();
        while let Some(&(ni, nc)) = chars.peek() {
            if nc.is_whitespace() {
                break;
            }
            end = ni + nc.len_utf8();
            chars.next();
        }
        let tok = &row_text[idx..end];
        let trimmed_start = tok.trim_start_matches(['(', '[', '{', '"', '\'']);
        let lead_len = tok.len() - trimmed_start.len();
        let core = trimmed_start
            .trim_end_matches([')', ']', '}', ',', '.', ';', ':', '!', '?', '"', '\'']);
        let trail_start = lead_len + core.len();
        let lead = &tok[..lead_len];
        let trail = &tok[trail_start..];

        if at_line_start && tok.starts_with('/') && tok.len() > 1 && !is_path_word(&tok[1..]) {
            out.push_str(&format!(
                "{}{}{tok}{}{}",
                theme.accent_sgr, theme.bold_sgr, theme.reset_sgr, theme.surface_bg_sgr
            ));
        } else if let Some(rel) = core.strip_prefix('@')
            && !rel.is_empty()
            && !rel.contains('@')
            && !rel.starts_with('/')
            && !rel.contains("..")
        {
            if !lead.is_empty() {
                out.push_str(&format!("{}{lead}", theme.fg_sgr));
            }
            out.push_str(&format!(
                "{}{core}{}{}",
                theme.ok_sgr, theme.reset_sgr, theme.surface_bg_sgr
            ));
            if !trail.is_empty() {
                out.push_str(&format!("{}{trail}", theme.fg_sgr));
            }
        } else if let Some(q) = core.strip_prefix('$')
            && !q.is_empty()
            && !is_currency_amount_query(q)
        {
            if !lead.is_empty() {
                out.push_str(&format!("{}{lead}", theme.fg_sgr));
            }
            out.push_str(&format!(
                "{}{core}{}{}",
                theme.warn_sgr, theme.reset_sgr, theme.surface_bg_sgr
            ));
            if !trail.is_empty() {
                out.push_str(&format!("{}{trail}", theme.fg_sgr));
            }
        } else if let Some(q) = core.strip_prefix('#')
            && !q.is_empty()
            && !q.chars().all(|c| c.is_ascii_digit())
        {
            if !lead.is_empty() {
                out.push_str(&format!("{}{lead}", theme.fg_sgr));
            }
            out.push_str(&format!(
                "{}{core}{}{}",
                theme.warn_sgr, theme.reset_sgr, theme.surface_bg_sgr
            ));
            if !trail.is_empty() {
                out.push_str(&format!("{}{trail}", theme.fg_sgr));
            }
        } else {
            out.push_str(&format!("{}{tok}", theme.fg_sgr));
        }
        at_line_start = false;
    }
    out
}

/// Height-bounded composer dock renderer preventing vertical overflow on short split panes
/// and displaying optional dim inline ghost argument hints after slash commands.
#[allow(clippy::too_many_arguments)]
pub fn build_composer_dock_frame_bounded(
    width: usize,
    term_rows: usize,
    theme: &ResolvedTheme,
    composer_lines: &[String],
    cursor_vrow: usize,
    cursor_vcol: usize,
    is_empty: bool,
    placeholder: &str,
    ghost_hint: Option<&str>,
    popup_lines: &[String],
    toast: Option<&str>,
    footer_left: &str,
    footer_right: &str,
) -> DockFrame {
    let mut banners = Vec::new();
    if let Some(t) = toast {
        banners.push(DockBanner {
            group: BannerGroup::Attention,
            tone: SemanticTone::Warn,
            badge: String::new(),
            text: t.to_string(),
        });
    }
    let left_segs = vec![FooterSegment::new(footer_left, SemanticTone::Muted, 0)];
    let right_segs = if footer_right.is_empty() {
        Vec::new()
    } else {
        vec![FooterSegment::new(footer_right, SemanticTone::Dim, 1)]
    };
    build_composer_dock_frame_rich(
        width,
        term_rows,
        theme,
        composer_lines,
        cursor_vrow,
        cursor_vcol,
        is_empty,
        placeholder,
        ghost_hint,
        popup_lines,
        &banners,
        &left_segs,
        &right_segs,
    )
}

/// Rich composer dock renderer with:
/// - Fixed-priority attached banner stack (`Environment` above `Attention`)
/// - Seamless popup-to-composer join (zero double horizontal border!)
/// - Token-level composer syntax highlighting (`/cmd`, `@file`, `$skill`, `#anchor`, `[paste]`)
/// - Semantically colored priority footer tray (critical alerts & context bar never starved!)
#[allow(clippy::too_many_arguments)]
pub fn build_composer_dock_frame_rich(
    width: usize,
    term_rows: usize,
    theme: &ResolvedTheme,
    composer_lines: &[String],
    cursor_vrow: usize,
    cursor_vcol: usize,
    is_empty: bool,
    placeholder: &str,
    ghost_hint: Option<&str>,
    popup_lines: &[String],
    banners: &[DockBanner],
    footer_left: &[FooterSegment],
    footer_right: &[FooterSegment],
) -> DockFrame {
    let w = width.max(20);
    let max_dock_rows = term_rows.saturating_sub(1).max(4);
    let mut lines = Vec::new();

    // Compute bounded composer window (max 8 visible rows, keeping cursor_vrow in view!)
    let max_comp_rows = (max_dock_rows.saturating_sub(4)).clamp(1, 8);
    let total_comp = composer_lines.len().max(1);
    let (comp_start, comp_end) = if is_empty || total_comp <= max_comp_rows {
        (0, total_comp)
    } else {
        let half = max_comp_rows / 2;
        let start = cursor_vrow
            .saturating_sub(half)
            .min(total_comp.saturating_sub(max_comp_rows));
        (start, (start + max_comp_rows).min(total_comp))
    };
    let visible_comp_rows = if is_empty { 1 } else { comp_end - comp_start };

    // Budget remaining rows for priority banners + popup so dock NEVER exceeds terminal height!
    let fixed_chrome = 3 + visible_comp_rows; // top rule + bottom rule + footer + composer
    let mut remaining_budget = max_dock_rows.saturating_sub(fixed_chrome);

    // Deterministic priority ordering: Environment above Attention (t3code ComposerBannerStack)
    let mut sorted_banners: Vec<&DockBanner> = banners.iter().collect();
    sorted_banners.sort_by_key(|b| b.group);
    for b in sorted_banners.into_iter().take(3) {
        if remaining_budget == 0 {
            break;
        }
        let sgr = b.tone.sgr(theme);
        let row = if b.badge.is_empty() {
            format!(
                "  {}",
                theme.paint(sgr, &truncate_to_width(&b.text, w.saturating_sub(4)))
            )
        } else {
            let prefix = format!("  [{}] ", b.badge);
            let pw = display_width(&prefix);
            let msg = truncate_to_width(&b.text, w.saturating_sub(pw + 2));
            format!(
                "  {} {}",
                theme.paint(
                    &format!("{sgr}{}", theme.bold_sgr),
                    &format!("[{}]", b.badge)
                ),
                theme.paint(sgr, &msg)
            )
        };
        lines.push(row);
        remaining_budget -= 1;
    }

    let popup_open = !popup_lines.is_empty() && remaining_budget >= 2;
    if popup_open {
        if popup_lines.len() <= remaining_budget {
            for pl in popup_lines {
                lines.push(pl.clone());
            }
        } else {
            lines.push(popup_lines[0].clone());
            for pl in &popup_lines[1..remaining_budget] {
                lines.push(pl.clone());
            }
        }
    }

    // Sleek hairline top rule — fuses with popup borders (`├────┤`) when open so zero double-border!
    let top_rule = if !is_empty && comp_start > 0 {
        let tag = format!(" ↑ {comp_start} more ");
        if popup_open && w >= 4 {
            let inner = w.saturating_sub(2);
            let t = truncate_to_width(&tag, inner);
            let fill = "─".repeat(inner.saturating_sub(display_width(&t)));
            format!(
                "{}{}{}{}",
                theme.paint(&theme.border_sgr, "├"),
                theme.paint(&theme.dim_sgr, &t),
                theme.paint(&theme.border_sgr, &fill),
                theme.paint(&theme.border_sgr, "┤")
            )
        } else {
            let fill = "─".repeat(w.saturating_sub(display_width(&tag)));
            format!(
                "{}{}",
                theme.paint(&theme.dim_sgr, &tag),
                theme.paint(&theme.border_sgr, &fill)
            )
        }
    } else if popup_open && w >= 4 {
        theme.paint(
            &theme.border_sgr,
            &format!("├{}┤", "─".repeat(w.saturating_sub(2))),
        )
    } else {
        theme.paint(&theme.border_sgr, &"─".repeat(w))
    };
    lines.push(top_rule);

    let gutter = " ❯ ";
    let cont_gutter = "   ";
    let gutter_w = display_width(gutter); // 3
    let text_w = w.saturating_sub(gutter_w + 1).max(1);

    let first_composer_row = lines.len();
    if is_empty {
        let ph = truncate_to_width(placeholder, text_w);
        let pad_spaces = " ".repeat(w.saturating_sub(gutter_w + display_width(&ph)));
        lines.push(format!(
            "{}{}{}{gutter}{}{}{}{ph}{pad_spaces}{}",
            theme.surface_bg_sgr,
            theme.accent_sgr,
            theme.bold_sgr,
            theme.reset_sgr,
            theme.surface_bg_sgr,
            theme.dim_sgr,
            theme.reset_sgr
        ));
    } else {
        for (vis_idx, row_text) in composer_lines[comp_start..comp_end].iter().enumerate() {
            let abs_idx = comp_start + vis_idx;
            let g = if abs_idx == 0 { gutter } else { cont_gutter };
            let trimmed = truncate_to_width(row_text, text_w);
            let used_w = display_width(&trimmed);
            let colored_text = highlight_composer_row(theme, &trimmed, abs_idx == 0);

            // Optional dim inline ghost argument hint on the cursor row
            let ghost_str = if abs_idx == 0
                && abs_idx == cursor_vrow
                && let Some(gh) = ghost_hint
                && !gh.is_empty()
                && used_w + 2 < text_w
            {
                truncate_to_width(gh, text_w.saturating_sub(used_w))
            } else {
                String::new()
            };
            let ghost_w = display_width(&ghost_str);
            let pad_spaces = " ".repeat(w.saturating_sub(gutter_w + used_w + ghost_w));

            if ghost_str.is_empty() {
                lines.push(format!(
                    "{}{}{}{g}{}{}{colored_text}{pad_spaces}{}",
                    theme.surface_bg_sgr,
                    theme.accent_sgr,
                    theme.bold_sgr,
                    theme.reset_sgr,
                    theme.surface_bg_sgr,
                    theme.reset_sgr
                ));
            } else {
                lines.push(format!(
                    "{}{}{}{g}{}{}{colored_text}{}{ghost_str}{pad_spaces}{}",
                    theme.surface_bg_sgr,
                    theme.accent_sgr,
                    theme.bold_sgr,
                    theme.reset_sgr,
                    theme.surface_bg_sgr,
                    theme.dim_sgr,
                    theme.reset_sgr
                ));
            }
        }
    }

    // Sleek hairline bottom rule (showing ↓ N more when truncated below)
    let hidden_below = total_comp.saturating_sub(comp_end);
    let bot_rule = if !is_empty && hidden_below > 0 {
        let tag = format!(" ↓ {hidden_below} more ");
        let fill = "─".repeat(w.saturating_sub(display_width(&tag)));
        format!(
            "{}{}",
            theme.paint(&theme.dim_sgr, &tag),
            theme.paint(&theme.border_sgr, &fill)
        )
    } else {
        theme.paint(&theme.border_sgr, &"─".repeat(w))
    };
    lines.push(bot_rule);

    // Priority-ordered semantically colored 1-line footer tray (right side never starved!)
    let render_seg_group = |segs: &[FooterSegment], budget: usize| -> (String, usize) {
        if budget < 4 || segs.is_empty() {
            return (String::new(), 0);
        }
        // Keep segments in order, dropping highest-priority-number (lowest importance) first if over budget
        let mut included: Vec<bool> = segs.iter().map(|s| !s.text.trim().is_empty()).collect();
        let calc_w = |inc: &[bool]| -> usize {
            let mut total = 0usize;
            let mut count = 0usize;
            for (s, &on) in segs.iter().zip(inc.iter()) {
                if on {
                    if count > 0 {
                        total += 3; // " · "
                    }
                    total += display_width(&s.text);
                    count += 1;
                }
            }
            total
        };
        while calc_w(&included) > budget {
            // Find drop candidate with largest priority value (least important), breaking ties from right
            let drop_idx = segs
                .iter()
                .enumerate()
                .filter(|(i, _)| included[*i])
                .max_by_key(|(i, s)| (s.priority, *i))
                .map(|(i, _)| i);
            let active_count = included.iter().filter(|&&b| b).count();
            if active_count <= 1 {
                break;
            }
            if let Some(di) = drop_idx {
                included[di] = false;
            } else {
                break;
            }
        }
        let mut rendered = String::new();
        let mut vis_w = 0usize;
        let mut first = true;
        for (s, &on) in segs.iter().zip(included.iter()) {
            if !on {
                continue;
            }
            let sep_w = if first { 0 } else { 3 };
            let avail = budget.saturating_sub(vis_w + sep_w);
            if avail < 3 {
                break;
            }
            if !first {
                rendered.push_str(&theme.paint(&theme.border_sgr, " · "));
                vis_w += 3;
            }
            let clipped = truncate_to_width(&s.text, avail);
            vis_w += display_width(&clipped);
            rendered.push_str(&theme.paint(s.tone.sgr(theme), &clipped));
            first = false;
        }
        (rendered, vis_w)
    };

    let avail_total = w.saturating_sub(2);
    // Reserve up to 42% for right tray (context bar / cost / detail tier) so it is NEVER starved!
    let right_max = if footer_right.is_empty() {
        0
    } else {
        (avail_total * 42 / 100).max(16).min(avail_total / 2)
    };
    let (fr_rendered, fr_w) = render_seg_group(footer_right, right_max);
    let left_budget = if fr_w > 0 {
        avail_total.saturating_sub(fr_w + 2)
    } else {
        avail_total
    };
    let (fl_rendered, fl_w) = render_seg_group(footer_left, left_budget);
    let gap = w.saturating_sub(1 + fl_w + fr_w + 1);
    let footer_line = if fr_rendered.is_empty() {
        format!(" {fl_rendered}")
    } else {
        format!(" {fl_rendered}{}{fr_rendered}", " ".repeat(gap))
    };
    lines.push(footer_line);

    let rel_vrow = cursor_vrow
        .saturating_sub(comp_start)
        .min(visible_comp_rows.saturating_sub(1));
    let caret_row = first_composer_row + if is_empty { 0 } else { rel_vrow };
    let caret_col = (gutter_w + if is_empty { 0 } else { cursor_vcol }).min(w.saturating_sub(1));

    DockFrame {
        lines,
        cursor: Some((caret_row, caret_col)),
    }
}
