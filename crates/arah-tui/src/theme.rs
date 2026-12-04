//! Semantic TUI theme catalog (`dark`, `light`, `solarized-dark`, `high-contrast`),
//! Ghostty/xterm color capability detection (`NO_COLOR`, `COLORTERM`, 256-color quantization),
//! and sanitized terminal OSC emitters (OSC 8 hyperlinks, OSC 9;4 progress bar,
//! OSC 7 CWD reporting, OSC 52 clipboard, OSC 7501 Ghostty/Orca program status).

use base64_lite::encode_base64;
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthChar;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorCapability {
    None,
    Ansi256,
    TrueColor,
}

impl ColorCapability {
    /// Detects terminal color capability honoring `NO_COLOR`, `CLICOLOR_FORCE`,
    /// `COLORTERM`, `TERM_PROGRAM`, and `TERM`.
    pub fn detect() -> Self {
        if let Ok(nc) = std::env::var("NO_COLOR")
            && !nc.is_empty()
        {
            return Self::None;
        }
        if let Ok(ct) = std::env::var("COLORTERM") {
            let lower = ct.to_ascii_lowercase();
            if lower.contains("truecolor") || lower.contains("24bit") {
                return Self::TrueColor;
            }
        }
        if let Ok(tp) = std::env::var("TERM_PROGRAM") {
            let lower = tp.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "ghostty" | "wezterm" | "iterm.app" | "vscode" | "kitty" | "alacritty"
            ) {
                return Self::TrueColor;
            }
        }
        if std::env::var("KITTY_WINDOW_ID").is_ok()
            || std::env::var("GHOSTTY_RESOURCES_DIR").is_ok()
            || std::env::var("WEZTERM_PANE").is_ok()
        {
            return Self::TrueColor;
        }
        if let Ok(term) = std::env::var("TERM") {
            let lower = term.to_ascii_lowercase();
            if lower == "dumb" {
                return Self::None;
            }
            if lower.contains("direct") || lower.contains("ghostty") || lower.contains("kitty") {
                return Self::TrueColor;
            }
            if lower.contains("256color") {
                return Self::Ansi256;
            }
        }
        Self::TrueColor
    }
}

/// Quantizes an RGB triple to the closest xterm-256 color index (16..=255),
/// matching `prime-agent` non-truecolor fallback behavior.
pub fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    // Check 6x6x6 cube vs 24-step grayscale ramp and pick minimum squared Euclidean distance.
    let cube_idx = |c: u8| -> u8 { ((u16::from(c) * 5 + 127) / 255) as u8 };
    let cube_val = |idx: u8| -> u8 { if idx == 0 { 0 } else { 55 + idx * 40 } };
    let cr = cube_idx(r);
    let cg = cube_idx(g);
    let cb = cube_idx(b);
    let cube_code = 16 + 36 * cr + 6 * cg + cb;
    let dr = i32::from(r) - i32::from(cube_val(cr));
    let dg = i32::from(g) - i32::from(cube_val(cg));
    let db = i32::from(b) - i32::from(cube_val(cb));
    let cube_dist = dr * dr + dg * dg + db * db;

    let avg = ((u16::from(r) + u16::from(g) + u16::from(b)) / 3) as i32;
    let gray_step = ((avg - 8).clamp(0, 230) + 5) / 10;
    let gray_idx = gray_step.clamp(0, 23) as u8;
    let gray_val = 8 + i32::from(gray_idx) * 10;
    let gdr = i32::from(r) - gray_val;
    let gdg = i32::from(g) - gray_val;
    let gdb = i32::from(b) - gray_val;
    let gray_dist = gdr * gdr + gdg * gdg + gdb * gdb;

    if gray_dist < cube_dist {
        232 + gray_idx
    } else {
        cube_code
    }
}

fn fg_rgb(cap: ColorCapability, r: u8, g: u8, b: u8) -> String {
    match cap {
        ColorCapability::None => String::new(),
        ColorCapability::TrueColor => format!("\x1b[38;2;{r};{g};{b}m"),
        ColorCapability::Ansi256 => format!("\x1b[38;5;{}m", rgb_to_ansi256(r, g, b)),
    }
}

fn bg_rgb(cap: ColorCapability, r: u8, g: u8, b: u8) -> String {
    match cap {
        ColorCapability::None => String::new(),
        ColorCapability::TrueColor => format!("\x1b[48;2;{r};{g};{b}m"),
        ColorCapability::Ansi256 => format!("\x1b[48;5;{}m", rgb_to_ansi256(r, g, b)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedTheme {
    pub name: String,
    pub mode: String, // "dark" | "light"
    pub accent_sgr: String,
    pub ok_sgr: String,
    pub warn_sgr: String,
    pub error_sgr: String,
    pub muted_sgr: String,
    pub ins_sgr: String,
    pub del_sgr: String,
    pub reset_sgr: String,
    // Extended semantic UI tokens (neutral surfaces, borders, selection band, typography)
    pub fg_sgr: String,
    pub dim_sgr: String,
    pub border_sgr: String,
    pub surface_bg_sgr: String,
    pub selection_bg_sgr: String,
    pub code_bg_sgr: String,
    pub ins_bg_sgr: String,
    pub del_bg_sgr: String,
    pub bold_sgr: String,
    pub italic_sgr: String,
}

impl ResolvedTheme {
    pub fn resolve(name: &str) -> Self {
        Self::resolve_for_capability(name, ColorCapability::TrueColor)
    }

    pub fn resolve_detected(name: &str) -> Self {
        Self::resolve_for_capability(name, ColorCapability::detect())
    }

    pub fn resolve_for_capability(name: &str, cap: ColorCapability) -> Self {
        if cap == ColorCapability::None {
            return Self {
                name: match name.trim().to_ascii_lowercase().as_str() {
                    "light" => "light".into(),
                    "solarized-dark" | "solarized" => "solarized-dark".into(),
                    "high-contrast" | "hc" => "high-contrast".into(),
                    _ => "dark".into(),
                },
                mode: if name.eq_ignore_ascii_case("light") {
                    "light".into()
                } else {
                    "dark".into()
                },
                accent_sgr: String::new(),
                ok_sgr: String::new(),
                warn_sgr: String::new(),
                error_sgr: String::new(),
                muted_sgr: String::new(),
                ins_sgr: String::new(),
                del_sgr: String::new(),
                reset_sgr: String::new(),
                fg_sgr: String::new(),
                dim_sgr: String::new(),
                border_sgr: String::new(),
                surface_bg_sgr: String::new(),
                selection_bg_sgr: String::new(),
                code_bg_sgr: String::new(),
                ins_bg_sgr: String::new(),
                del_bg_sgr: String::new(),
                bold_sgr: String::new(),
                italic_sgr: String::new(),
            };
        }

        match name.trim().to_ascii_lowercase().as_str() {
            "light" => Self {
                name: "light".into(),
                mode: "light".into(),
                accent_sgr: fg_rgb(cap, 11, 99, 206),
                ok_sgr: fg_rgb(cap, 20, 133, 79),
                warn_sgr: fg_rgb(cap, 179, 107, 0),
                error_sgr: fg_rgb(cap, 204, 34, 41),
                muted_sgr: fg_rgb(cap, 96, 107, 123),
                ins_sgr: fg_rgb(cap, 18, 128, 61),
                del_sgr: fg_rgb(cap, 196, 38, 46),
                reset_sgr: "\x1b[0m".into(),
                fg_sgr: fg_rgb(cap, 24, 28, 36),
                dim_sgr: fg_rgb(cap, 124, 134, 149),
                border_sgr: fg_rgb(cap, 198, 206, 217),
                surface_bg_sgr: bg_rgb(cap, 243, 245, 248),
                selection_bg_sgr: bg_rgb(cap, 226, 232, 242),
                code_bg_sgr: bg_rgb(cap, 237, 240, 245),
                ins_bg_sgr: bg_rgb(cap, 224, 247, 232),
                del_bg_sgr: bg_rgb(cap, 253, 230, 232),
                bold_sgr: "\x1b[1m".into(),
                italic_sgr: "\x1b[3m".into(),
            },
            "solarized-dark" | "solarized" => Self {
                name: "solarized-dark".into(),
                mode: "dark".into(),
                accent_sgr: fg_rgb(cap, 38, 139, 210),
                ok_sgr: fg_rgb(cap, 133, 153, 0),
                warn_sgr: fg_rgb(cap, 181, 137, 0),
                error_sgr: fg_rgb(cap, 220, 50, 47),
                muted_sgr: fg_rgb(cap, 101, 123, 131),
                ins_sgr: fg_rgb(cap, 42, 161, 152),
                del_sgr: fg_rgb(cap, 203, 75, 22),
                reset_sgr: "\x1b[0m".into(),
                fg_sgr: fg_rgb(cap, 147, 161, 161),
                dim_sgr: fg_rgb(cap, 88, 110, 117),
                border_sgr: fg_rgb(cap, 7, 54, 66),
                surface_bg_sgr: bg_rgb(cap, 7, 54, 66),
                selection_bg_sgr: bg_rgb(cap, 18, 69, 82),
                code_bg_sgr: bg_rgb(cap, 0, 43, 54),
                ins_bg_sgr: bg_rgb(cap, 14, 64, 52),
                del_bg_sgr: bg_rgb(cap, 74, 26, 26),
                bold_sgr: "\x1b[1m".into(),
                italic_sgr: "\x1b[3m".into(),
            },
            "high-contrast" | "hc" => Self {
                name: "high-contrast".into(),
                mode: "dark".into(),
                accent_sgr: "\x1b[1;96m".into(),
                ok_sgr: "\x1b[1;92m".into(),
                warn_sgr: "\x1b[1;93m".into(),
                error_sgr: "\x1b[1;91m".into(),
                muted_sgr: "\x1b[37m".into(),
                ins_sgr: "\x1b[1;92m".into(),
                del_sgr: "\x1b[1;91m".into(),
                reset_sgr: "\x1b[0m".into(),
                fg_sgr: "\x1b[97m".into(),
                dim_sgr: "\x1b[90m".into(),
                border_sgr: "\x1b[97m".into(),
                surface_bg_sgr: "\x1b[40m".into(),
                selection_bg_sgr: "\x1b[44m".into(),
                code_bg_sgr: "\x1b[40m".into(),
                ins_bg_sgr: "\x1b[42;30m".into(),
                del_bg_sgr: "\x1b[41;97m".into(),
                bold_sgr: "\x1b[1m".into(),
                italic_sgr: "\x1b[3m".into(),
            },
            // Default refined slate-tinted dark palette (restrained accent, neutral hover band)
            _ => Self {
                name: "dark".into(),
                mode: "dark".into(),
                accent_sgr: fg_rgb(cap, 103, 183, 247),
                ok_sgr: fg_rgb(cap, 92, 209, 154),
                warn_sgr: fg_rgb(cap, 238, 184, 92),
                error_sgr: fg_rgb(cap, 235, 111, 128),
                muted_sgr: fg_rgb(cap, 138, 150, 168),
                ins_sgr: fg_rgb(cap, 92, 209, 154),
                del_sgr: fg_rgb(cap, 235, 111, 128),
                reset_sgr: "\x1b[0m".into(),
                fg_sgr: fg_rgb(cap, 232, 237, 245),
                dim_sgr: fg_rgb(cap, 102, 113, 130),
                border_sgr: fg_rgb(cap, 58, 67, 82),
                surface_bg_sgr: bg_rgb(cap, 22, 26, 34),
                selection_bg_sgr: bg_rgb(cap, 36, 44, 58),
                code_bg_sgr: bg_rgb(cap, 18, 22, 29),
                ins_bg_sgr: bg_rgb(cap, 18, 49, 36),
                del_bg_sgr: bg_rgb(cap, 60, 24, 30),
                bold_sgr: "\x1b[1m".into(),
                italic_sgr: "\x1b[3m".into(),
            },
        }
    }

    pub fn builtin_themes() -> Vec<ResolvedTheme> {
        vec![
            Self::resolve("dark"),
            Self::resolve("light"),
            Self::resolve("solarized-dark"),
            Self::resolve("high-contrast"),
        ]
    }

    /// Safely wraps text with SGR color codes, re-applying SGR after every newline so
    /// multi-line diff/output never leaks color state across terminal rows.
    pub fn paint(&self, sgr: &str, text: &str) -> String {
        if text.is_empty() || sgr.is_empty() {
            return text.to_string();
        }
        text.split('\n')
            .map(|line| format!("{sgr}{line}{}", self.reset_sgr))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn bold(&self, text: &str) -> String {
        self.paint(&self.bold_sgr, text)
    }

    pub fn muted(&self, text: &str) -> String {
        self.paint(&self.muted_sgr, text)
    }

    pub fn dim(&self, text: &str) -> String {
        self.paint(&self.dim_sgr, text)
    }

    pub fn accent(&self, text: &str) -> String {
        self.paint(&self.accent_sgr, text)
    }

    pub fn ok(&self, text: &str) -> String {
        self.paint(&self.ok_sgr, text)
    }

    pub fn warn(&self, text: &str) -> String {
        self.paint(&self.warn_sgr, text)
    }

    pub fn error(&self, text: &str) -> String {
        self.paint(&self.error_sgr, text)
    }
}

/// Strips raw ASCII control bytes (ESC, BEL, C0, DEL) so untrusted strings can never inject
/// terminal escape sequences inside OSC payloads or rendered rows.
pub fn sanitize_osc_param(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            let code = c as u32;
            code >= 0x20 && code != 0x7f
        })
        .collect()
}

/// Truncates a plain (non-ANSI) string cleanly to `max_cols` display columns using
/// `unicode-width`, appending `…` when truncated. Safe on CJK, emoji, and narrow widths.
pub fn truncate_to_width(text: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let clean = sanitize_osc_param(text);
    let mut out = String::new();
    let mut used = 0usize;
    let total_width: usize = clean
        .chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum();
    if total_width <= max_cols {
        return clean;
    }
    let budget = max_cols.saturating_sub(1);
    for ch in clean.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    if max_cols >= 1 {
        out.push('…');
    }
    out
}

/// Computes display width of a plain string using `unicode-width`.
pub fn display_width(text: &str) -> usize {
    text.chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum()
}

/// OSC 8 clickable terminal hyperlink (sanitized against escape injection).
pub fn osc8_hyperlink(uri: &str, label: &str) -> String {
    let clean_uri = sanitize_osc_param(uri);
    let clean_label = sanitize_osc_param(label);
    format!("\x1b]8;;{clean_uri}\x1b\\{clean_label}\x1b]8;;\x1b\\")
}

/// OSC 9;4 native terminal progress bar (Ghostty / Windows Terminal / iTerm2):
/// `state`: 0 = clear, 1 = normal, 2 = error, 3 = indeterminate, 4 = paused.
pub fn osc9_4_progress(state: u8, percent: u8) -> String {
    let st = state.min(4);
    let pct = percent.min(100);
    if st == 0 || st == 3 {
        format!("\x1b]9;4;{st}\x1b\\")
    } else {
        format!("\x1b]9;4;{st};{pct}\x1b\\")
    }
}

/// OSC 7 working-directory reporting for terminal tab/title integration.
pub fn osc7_cwd(path: &str) -> String {
    let clean = sanitize_osc_param(path);
    format!("\x1b]7;file://{clean}\x1b\\")
}

/// OSC 52 clipboard write (expects caller-provided base64 payload, sanitized).
pub fn osc52_clipboard(base64_payload: &str) -> String {
    let clean = sanitize_osc_param(base64_payload);
    format!("\x1b]52;c;{clean}\x1b\\")
}

/// Ghostty / Orca OSC 7501 Program Status protocol for CLI coding agents:
/// `state`: `"idle" | "working" | "done" | "blocked" | "error" | "clear"`.
/// `kind` (optional when blocked): `"permission" | "question" | "auth"`.
pub fn osc7501_program_status(
    state: &str,
    kind: Option<&str>,
    progress: Option<u8>,
    app: &str,
    msg: Option<&str>,
) -> String {
    let st = sanitize_osc_param(state);
    let mut parts = vec![format!("state={st}")];
    if let Some(k) = kind {
        parts.push(format!("kind={}", sanitize_osc_param(k)));
    }
    if let Some(p) = progress {
        parts.push(format!("progress={}", p.min(100)));
    }
    let clean_app = sanitize_osc_param(app);
    if !clean_app.is_empty() {
        parts.push(format!("app={clean_app}"));
    }
    if let Some(m) = msg {
        let clean_msg = sanitize_osc_param(m);
        if !clean_msg.is_empty() {
            parts.push(format!("msg={}", encode_base64(clean_msg.as_bytes())));
        }
    }
    format!("\x1b]7501;{}\x1b\\", parts.join(":"))
}

mod base64_lite {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode_base64(input: &[u8]) -> String {
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        let mut i = 0;
        while i < input.len() {
            let b0 = input[i];
            let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
            let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
            let triple = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
            out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
            if i + 1 < input.len() {
                out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
            if i + 2 < input.len() {
                out.push(TABLE[(triple & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
            i += 3;
        }
        out
    }
}
