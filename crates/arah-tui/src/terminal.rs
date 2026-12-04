//! RAII raw-mode `TerminalGuard` (Bracketed Paste, Kitty Keyboard Protocol `CSI > 1 u`,
//! DEC 2026 safety, panic hook restoration) and zero-flicker `InlineDock` viewport engine.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::terminal::{self, disable_raw_mode, enable_raw_mode};

use crate::renderer::{DEC_2026_BEGIN, DEC_2026_END};
use crate::theme::{
    ResolvedTheme, display_width, osc9_4_progress, osc7501_program_status, truncate_to_width,
};

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Sequence unconditionally written on graceful exit, Drop, or panic to guarantee
/// the user's terminal is never left trapped in raw mode, sync-hold, Kitty keyboard,
/// or bracketed paste.
pub fn terminal_restore_sequence() -> String {
    format!(
        "{DEC_2026_END}\x1b[?2004l\x1b[<u\x1b[>4;0m{}{}\x1b[0m\x1b[?25h",
        osc9_4_progress(0, 0),
        osc7501_program_status("clear", None, None, "arah-agent", None),
    )
}

/// Immediately writes the emergency restore sequence and exits raw mode.
/// Safe to invoke from panic hooks or signal teardown.
pub fn emergency_restore_terminal() {
    if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        let mut out = io::stdout();
        let _ = write!(out, "{}", terminal_restore_sequence());
        let _ = out.flush();
        let _ = disable_raw_mode();
    }
}

/// RAII terminal session guard:
/// - Enters raw mode
/// - Enables Bracketed Paste (`DECSET 2004`)
/// - Pushes Kitty Keyboard Protocol disambiguation (`CSI > 1 u`, preserving legacy
///   unmodified Enter/Tab/Backspace per Ghostty `key_encode.zig`)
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
        let mut out = io::stdout();
        // Bracketed paste + optional Kitty disambiguate flag (1)
        if push_kitty {
            let _ = write!(out, "\x1b[?2004h\x1b[>1u");
        } else {
            let _ = write!(out, "\x1b[?2004h");
        }
        let _ = out.flush();
        Ok(Self {
            kitty_pushed: push_kitty,
        })
    }

    fn should_push_kitty() -> bool {
        // Push Kitty disambiguate (`CSI > 1 u`) on known supporting terminals outside
        // legacy dumb/screen multiplexers (unmodified Enter/Tab/BS stay legacy!).
        let term = std::env::var("TERM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if term == "dumb" || term.starts_with("screen") {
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
            || term.contains("xterm-256color")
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
/// - Tracks how many rows the mutable bottom dock currently occupies and which row
///   the hardware cursor currently rests on within that dock.
/// - Every repaint wraps erase + draw + hardware-cursor parking inside a single
///   `DEC 2026` synchronized frame (`\x1b[?2026h` ... `\x1b[?2026l`).
#[derive(Debug, Default)]
pub struct InlineDock {
    rendered_rows: usize,
    cursor_row_in_dock: usize,
}

/// Logical frame painted into `InlineDock`.
#[derive(Debug, Clone)]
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

    /// Formats a DEC 2026 atomic erase-and-repaint payload for `frame` without writing yet
    /// (pure function so unit tests can inspect exact ANSI cursor math!).
    pub fn build_paint_sequence(&mut self, frame: &DockFrame) -> String {
        let mut buf = String::with_capacity(1024);
        buf.push_str(DEC_2026_BEGIN);
        // Hide cursor while updating to prevent mid-frame flicker
        buf.push_str("\x1b[?25l");
        // Rewind to top-left of previous dock
        self.append_clear_sequence(&mut buf);

        let total = frame.lines.len();
        for (i, line) in frame.lines.iter().enumerate() {
            buf.push_str(line);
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
            if target_col > 0 {
                buf.push_str(&format!("\x1b[{target_col}C"));
            }
            buf.push_str("\x1b[?25h");
            self.cursor_row_in_dock = clamped_row;
        } else {
            self.cursor_row_in_dock = total.saturating_sub(1);
        }

        self.rendered_rows = total;
        buf.push_str(DEC_2026_END);
        buf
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
        buf.push_str("\x1b[?25h");
        buf.push_str(DEC_2026_END);
        self.rendered_rows = 0;
        self.cursor_row_in_dock = 0;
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

    /// Paints `frame` to `writer` atomically and flushes.
    pub fn paint<W: Write>(&mut self, writer: &mut W, frame: &DockFrame) -> io::Result<()> {
        let seq = self.build_paint_sequence(frame);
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

/// Composes the full interactive bottom dock:
/// 1. Optional active toast/status banner
/// 2. Optional live `/` or `@` AutocompletePopup (anchored cleanly above the composer)
/// 3. Hairline-framed composer box with prompt gutter (`❯ `) and multiline wrapping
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
    let w = width.max(20);
    let mut lines = Vec::new();

    if let Some(t) = toast {
        lines.push(format!(
            "  {}",
            theme.paint(&theme.warn_sgr, &truncate_to_width(t, w.saturating_sub(4)))
        ));
    }

    // Floating popup sits cleanly right above the composer so typing feels instant & grounded
    for pl in popup_lines {
        lines.push(pl.clone());
    }

    // Sleek hairline top rule
    let rule = "─".repeat(w);
    lines.push(theme.paint(&theme.border_sgr, &rule));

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
        for (idx, row_text) in composer_lines.iter().enumerate() {
            let g = if idx == 0 { gutter } else { cont_gutter };
            let trimmed = truncate_to_width(row_text, text_w);
            let pad_spaces = " ".repeat(w.saturating_sub(gutter_w + display_width(&trimmed)));
            let is_slash = idx == 0 && trimmed.starts_with('/');
            let txt_sgr = if is_slash {
                &theme.accent_sgr
            } else {
                &theme.fg_sgr
            };
            lines.push(format!(
                "{}{}{}{g}{}{}{txt_sgr}{trimmed}{pad_spaces}{}",
                theme.surface_bg_sgr,
                theme.accent_sgr,
                theme.bold_sgr,
                theme.reset_sgr,
                theme.surface_bg_sgr,
                theme.reset_sgr
            ));
        }
    }

    // Sleek hairline bottom rule
    lines.push(theme.paint(&theme.border_sgr, &rule));

    // Clean 1-line metadata footer (left: profile/provider/guards, right: tokens/shortcut)
    let fl = truncate_to_width(footer_left, w.saturating_sub(2));
    let fl_w = display_width(&fl);
    let right_budget = w.saturating_sub(fl_w + 4);
    let fr = if right_budget >= 6 {
        truncate_to_width(footer_right, right_budget)
    } else {
        String::new()
    };
    let fr_w = display_width(&fr);
    let gap = w.saturating_sub(1 + fl_w + fr_w + 1);
    let footer_line = if fr.is_empty() {
        format!(" {}", theme.paint(&theme.muted_sgr, &fl))
    } else {
        format!(
            " {}{}{}",
            theme.paint(&theme.muted_sgr, &fl),
            " ".repeat(gap),
            theme.paint(&theme.dim_sgr, &fr)
        )
    };
    lines.push(footer_line);

    let caret_row = first_composer_row + if is_empty { 0 } else { cursor_vrow };
    let caret_col = (gutter_w + if is_empty { 0 } else { cursor_vcol }).min(w.saturating_sub(1));

    DockFrame {
        lines,
        cursor: Some((caret_row, caret_col)),
    }
}
