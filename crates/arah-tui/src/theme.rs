//! Semantic TUI theme catalog (`dark`, `light`, `solarized-dark`, `high-contrast`),
//! Ghostty/xterm color capability detection (`NO_COLOR`, `CLICOLOR_FORCE`, `COLORTERM`, 256-color quantization),
//! ANSI-aware visible width & truncation, and sanitized terminal OSC emitters
//! (OSC 7 CWD, OSC 8 hyperlinks, OSC 9;4 progress, OSC 52 clipboard, OSC 7501 program status).

use std::borrow::Cow;

use base64_lite::encode_base64;
use serde::{Deserialize, Serialize};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorCapability {
    None,
    Ansi256,
    TrueColor,
}

impl ColorCapability {
    /// Detects terminal color capability honoring `NO_COLOR`, `CLICOLOR_FORCE`/`FORCE_COLOR`,
    /// `COLORTERM`, `TERM_PROGRAM`, and `TERM`.
    pub fn detect() -> Self {
        if let Ok(nc) = std::env::var("NO_COLOR")
            && !nc.is_empty()
        {
            return Self::None;
        }
        let force_color = std::env::var("CLICOLOR_FORCE")
            .ok()
            .or_else(|| std::env::var("FORCE_COLOR").ok())
            .is_some_and(|v| !v.is_empty() && v != "0");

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
                "ghostty" | "wezterm" | "iterm.app" | "vscode" | "kitty" | "alacritty" | "rio"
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
            if lower == "dumb" && !force_color {
                return Self::None;
            }
            if lower.contains("direct") || lower.contains("ghostty") || lower.contains("kitty") {
                return Self::TrueColor;
            }
            if lower.contains("256color") {
                return Self::Ansi256;
            }
            return Self::Ansi256;
        }
        if force_color {
            Self::TrueColor
        } else {
            Self::Ansi256
        }
    }
}

/// Quantizes an RGB triple to the closest xterm-256 color index (16..=255),
/// matching `prime-agent` non-truecolor fallback behavior.
pub fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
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
    pub fg_sgr: String,
    pub dim_sgr: String,
    pub border_sgr: String,
    pub surface_bg_sgr: String,
    pub selection_bg_sgr: String,
    #[serde(default)]
    pub user_bg_sgr: String,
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

    pub fn is_plain(&self) -> bool {
        self.reset_sgr.is_empty()
    }

    pub fn resolve_for_capability(name: &str, cap: ColorCapability) -> Self {
        if cap == ColorCapability::None {
            return Self {
                name: match name.trim().to_ascii_lowercase().as_str() {
                    "light" => "light".into(),
                    "oled" | "true-black" => "oled".into(),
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
                user_bg_sgr: String::new(),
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
                // All semantic fg tokens mathematically verified >= 4.5:1 WCAG AA on
                // surface_bg (243,245,248), user_bg (227,232,239), AND selection_bg (224,232,244)
                accent_sgr: fg_rgb(cap, 11, 92, 194),
                ok_sgr: fg_rgb(cap, 14, 114, 62),
                warn_sgr: fg_rgb(cap, 138, 76, 0),
                error_sgr: fg_rgb(cap, 182, 24, 34),
                muted_sgr: fg_rgb(cap, 66, 75, 90),
                ins_sgr: fg_rgb(cap, 14, 114, 62),
                del_sgr: fg_rgb(cap, 182, 24, 34),
                reset_sgr: "\x1b[0m".into(),
                fg_sgr: fg_rgb(cap, 24, 28, 36),
                dim_sgr: fg_rgb(cap, 80, 90, 106),
                border_sgr: fg_rgb(cap, 190, 199, 212),
                surface_bg_sgr: bg_rgb(cap, 243, 245, 248),
                selection_bg_sgr: bg_rgb(cap, 224, 232, 244),
                user_bg_sgr: bg_rgb(cap, 227, 232, 239),
                code_bg_sgr: bg_rgb(cap, 236, 239, 245),
                ins_bg_sgr: bg_rgb(cap, 224, 247, 232),
                del_bg_sgr: bg_rgb(cap, 253, 230, 232),
                bold_sgr: "\x1b[1m".into(),
                italic_sgr: "\x1b[3m".into(),
            },
            "solarized-dark" | "solarized" => Self {
                name: "solarized-dark".into(),
                mode: "dark".into(),
                // Solarized-inspired tones lifted to >= 4.5:1 WCAG AA on
                // surface_bg (7,54,66), user_bg (12,62,74), AND selection_bg (18,69,82)
                accent_sgr: fg_rgb(cap, 110, 190, 245),
                ok_sgr: fg_rgb(cap, 174, 202, 46),
                warn_sgr: fg_rgb(cap, 226, 180, 48),
                error_sgr: fg_rgb(cap, 252, 148, 144),
                muted_sgr: fg_rgb(cap, 176, 194, 196),
                ins_sgr: fg_rgb(cap, 100, 208, 196),
                del_sgr: fg_rgb(cap, 248, 152, 114),
                reset_sgr: "\x1b[0m".into(),
                fg_sgr: fg_rgb(cap, 196, 209, 209),
                dim_sgr: fg_rgb(cap, 164, 182, 186),
                border_sgr: fg_rgb(cap, 34, 92, 106),
                surface_bg_sgr: bg_rgb(cap, 7, 54, 66),
                selection_bg_sgr: bg_rgb(cap, 18, 69, 82),
                user_bg_sgr: bg_rgb(cap, 12, 62, 74),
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
                dim_sgr: "\x1b[37m".into(),
                border_sgr: "\x1b[97m".into(),
                surface_bg_sgr: "\x1b[40m".into(),
                selection_bg_sgr: "\x1b[44m".into(),
                user_bg_sgr: bg_rgb(cap, 18, 28, 46),
                code_bg_sgr: "\x1b[40m".into(),
                ins_bg_sgr: "\x1b[42;30m".into(),
                del_bg_sgr: "\x1b[41;97m".into(),
                bold_sgr: "\x1b[1m".into(),
                italic_sgr: "\x1b[3m".into(),
            },
            "oled" | "true-black" => Self {
                name: "oled".into(),
                mode: "dark".into(),
                accent_sgr: fg_rgb(cap, 114, 190, 250),
                ok_sgr: fg_rgb(cap, 96, 214, 158),
                warn_sgr: fg_rgb(cap, 240, 188, 96),
                error_sgr: fg_rgb(cap, 246, 132, 146),
                muted_sgr: fg_rgb(cap, 162, 172, 186),
                ins_sgr: fg_rgb(cap, 96, 214, 158),
                del_sgr: fg_rgb(cap, 246, 132, 146),
                reset_sgr: "\x1b[0m".into(),
                fg_sgr: fg_rgb(cap, 238, 241, 246),
                dim_sgr: fg_rgb(cap, 144, 154, 170),
                border_sgr: fg_rgb(cap, 46, 52, 62),
                surface_bg_sgr: bg_rgb(cap, 14, 16, 20),
                selection_bg_sgr: bg_rgb(cap, 28, 34, 46),
                user_bg_sgr: bg_rgb(cap, 22, 27, 36),
                code_bg_sgr: bg_rgb(cap, 10, 12, 16),
                ins_bg_sgr: bg_rgb(cap, 14, 42, 30),
                del_bg_sgr: bg_rgb(cap, 52, 18, 24),
                bold_sgr: "\x1b[1m".into(),
                italic_sgr: "\x1b[3m".into(),
            },
            _ => Self {
                name: "dark".into(),
                mode: "dark".into(),
                accent_sgr: fg_rgb(cap, 112, 188, 249),
                ok_sgr: fg_rgb(cap, 98, 212, 158),
                warn_sgr: fg_rgb(cap, 240, 188, 96),
                error_sgr: fg_rgb(cap, 244, 134, 148),
                muted_sgr: fg_rgb(cap, 166, 178, 196),
                ins_sgr: fg_rgb(cap, 98, 212, 158),
                del_sgr: fg_rgb(cap, 244, 134, 148),
                reset_sgr: "\x1b[0m".into(),
                fg_sgr: fg_rgb(cap, 232, 237, 245),
                // >= 5.4:1 WCAG AA contrast on BOTH surface_bg (22,26,34) AND selection_bg (36,44,58)
                dim_sgr: fg_rgb(cap, 150, 162, 180),
                border_sgr: fg_rgb(cap, 58, 67, 82),
                surface_bg_sgr: bg_rgb(cap, 22, 26, 34),
                selection_bg_sgr: bg_rgb(cap, 36, 44, 58),
                user_bg_sgr: bg_rgb(cap, 30, 38, 52),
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
            Self::resolve("oled"),
            Self::resolve("light"),
            Self::resolve("solarized-dark"),
            Self::resolve("high-contrast"),
        ]
    }

    /// Safely wraps text with SGR color codes, re-applying SGR after every newline.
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

    /// Renders `content` inside `bg_sgr` across exact `width` display columns,
    /// normalizing `\t` (4 spaces) and stripping `\r`/`\n`, re-opening `bg_sgr` after any
    /// internal SGR background reset (`\x1b[0m`, `\x1b[m`, `\x1b[49m`, or composite
    /// `\x1b[0;...m` / `\x1b[...;49m`), and padding remaining columns with spaces inside
    /// `bg_sgr` before closing with `\x1b[0m`. No-op padding when `bg_sgr` is empty.
    pub fn fill_bg_line(&self, bg_sgr: &str, content: &str, width: usize) -> String {
        if width == 0 {
            return String::new();
        }
        let normalized: Cow<'_, str> = if content.contains(['\t', '\r', '\n']) {
            let mut s = String::with_capacity(content.len());
            for ch in content.chars() {
                match ch {
                    '\t' => s.push_str("    "),
                    '\r' | '\n' => {}
                    _ => s.push(ch),
                }
            }
            Cow::Owned(s)
        } else {
            Cow::Borrowed(content)
        };
        let clipped = truncate_ansi_to_width(&normalized, width);
        if bg_sgr.is_empty() || self.is_plain() {
            return clipped;
        }
        let reopened = reopen_bg_on_sgr_resets(&clipped, bg_sgr);
        let vis = visible_width(&clipped);
        let pad = width.saturating_sub(vis);
        let reset = if self.reset_sgr.is_empty() {
            "\x1b[0m"
        } else {
            self.reset_sgr.as_str()
        };
        format!("{bg_sgr}{reopened}{}{reset}", " ".repeat(pad))
    }
}

/// Computes WCAG 2.1 relative contrast ratio (`1.0..=21.0`) between two sRGB colors.
pub fn wcag_contrast_ratio(fg: (u8, u8, u8), bg: (u8, u8, u8)) -> f64 {
    fn channel(c: u8) -> f64 {
        let s = f64::from(c) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    let l1 = 0.2126 * channel(fg.0) + 0.7152 * channel(fg.1) + 0.0722 * channel(fg.2);
    let l2 = 0.2126 * channel(bg.0) + 0.7152 * channel(bg.1) + 0.0722 * channel(bg.2);
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}
/// Strips raw ASCII C0/DEL and Unicode C1 (`U+0080..=U+009F`) control characters so
/// untrusted strings can never inject terminal escape sequences inside OSC payloads or rows.
pub fn sanitize_osc_param(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            let code = c as u32;
            code >= 0x20 && code != 0x7f && !(0x80..=0x9f).contains(&code)
        })
        .collect()
}

/// Returns the byte length of the ANSI escape sequence starting at byte 0 of `s`
/// (where `s` starts with `'\x1b'`). Parses CSI (`\x1b[...@-~`), OSC (`\x1b]...\x07`
/// or `\x1b\\`), DCS/PM/APC strings, 3-byte charset designators, and 2-byte ESC sequences.
fn ansi_escape_len(s: &str) -> usize {
    let mut chars = s.char_indices().peekable();
    let Some((_, '\x1b')) = chars.next() else {
        return 0;
    };
    match chars.peek().copied() {
        Some((_, '[')) => {
            chars.next();
            for (idx, sc) in chars.by_ref() {
                if ('@'..='~').contains(&sc) {
                    return idx + sc.len_utf8();
                }
            }
            s.len()
        }
        Some((_, ']' | 'P' | '^' | '_')) => {
            chars.next();
            while let Some((idx, sc)) = chars.next() {
                if sc == '\x07' {
                    return idx + 1;
                }
                if sc == '\x1b'
                    && let Some(&(next_idx, '\\')) = chars.peek()
                {
                    return next_idx + 1;
                }
            }
            s.len()
        }
        Some((idx, ch)) => {
            chars.next();
            if matches!(ch, '(' | ')' | '*' | '+' | '#' | '%' | ' ')
                && let Some((next_idx, next_ch)) = chars.next()
            {
                return next_idx + next_ch.len_utf8();
            }
            idx + ch.len_utf8()
        }
        None => 1,
    }
}

/// Returns `true` if a CSI SGR parameter string resets the background color
/// (empty reset `\x1b[m`, `0`, or `49` as a semicolon-delimited SGR code, skipping
/// 256-color / RGB sub-arguments of `38`/`48`/`58`).
fn sgr_resets_bg(params: &str) -> bool {
    if params.is_empty() {
        return true;
    }
    if !params
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b';' || b == b':')
    {
        return false;
    }
    let parts: Vec<&str> = params.split(';').collect();
    let mut i = 0usize;
    while i < parts.len() {
        let p = parts[i];
        if matches!(p, "38" | "48" | "58") {
            match parts.get(i + 1).copied() {
                Some("5") => {
                    i += 3;
                    continue;
                }
                Some("2") => {
                    i += 5;
                    continue;
                }
                _ => {}
            }
        }
        if p.is_empty() || p == "49" || p.bytes().all(|b| b == b'0') {
            return true;
        }
        i += 1;
    }
    false
}

fn reopen_bg_on_sgr_resets(ansi: &str, bg_sgr: &str) -> String {
    let mut out = String::with_capacity(ansi.len() + bg_sgr.len() * 2);
    let mut rest = ansi;
    while !rest.is_empty() {
        if rest.starts_with('\x1b') {
            let esc_len = ansi_escape_len(rest);
            let seq = &rest[..esc_len];
            out.push_str(seq);
            if let Some(body) = seq.strip_prefix("\x1b[")
                && let Some(params) = body.strip_suffix('m')
                && sgr_resets_bg(params)
            {
                out.push_str(bg_sgr);
            }
            rest = &rest[esc_len..];
            continue;
        }
        let seg_end = rest.find('\x1b').unwrap_or(rest.len());
        out.push_str(&rest[..seg_end]);
        rest = &rest[seg_end..];
    }
    out
}

/// Wraps `inner_ansi` in `prefix_sgr` and re-opens `prefix_sgr` after any internal
/// `\x1b[0m` / `\x1b[m` reset so table headers, headings, and blockquotes retain their
/// outer styling after inline `` `code` `` or link spans.
pub fn style_wrapping_resets(prefix_sgr: &str, inner_ansi: &str, reset_sgr: &str) -> String {
    if prefix_sgr.is_empty() || inner_ansi.is_empty() {
        return inner_ansi.to_string();
    }
    let mut out = String::with_capacity(prefix_sgr.len() * 2 + inner_ansi.len() + reset_sgr.len());
    out.push_str(prefix_sgr);
    let mut rest = inner_ansi;
    while !rest.is_empty() {
        if rest.starts_with('\x1b') {
            let esc_len = ansi_escape_len(rest);
            let seq = &rest[..esc_len];
            rest = &rest[esc_len..];
            out.push_str(seq);
            let is_reset = seq
                .strip_prefix("\x1b[")
                .and_then(|body| body.strip_suffix('m'))
                .is_some_and(|params| params.is_empty() || params.bytes().all(|b| b == b'0'));
            if is_reset && !rest.is_empty() {
                out.push_str(prefix_sgr);
            }
            continue;
        }
        let seg_end = rest.find('\x1b').unwrap_or(rest.len());
        out.push_str(&rest[..seg_end]);
        rest = &rest[seg_end..];
    }
    if !reset_sgr.is_empty() && !out.ends_with(reset_sgr) {
        out.push_str(reset_sgr);
    }
    out
}

/// Returns the leading display cluster (base char plus combining marks, VS15/VS16,
/// emoji skin-tone modifiers, ZWJ chains, or Regional Indicator flag pair) from a
/// non-empty plain string so truncation and horizontal slicing never split ZWJ/VS16 glyphs.
pub(crate) fn next_display_cluster(s: &str) -> &str {
    let mut iter = s.char_indices().peekable();
    let Some((_, first)) = iter.next() else {
        return "";
    };
    let mut end = first.len_utf8();

    if ('\u{1F1E6}'..='\u{1F1FF}').contains(&first)
        && let Some(&(ri_idx, ri_ch)) = iter.peek()
        && ('\u{1F1E6}'..='\u{1F1FF}').contains(&ri_ch)
    {
        iter.next();
        end = ri_idx + ri_ch.len_utf8();
    }

    while let Some(&(idx, ch)) = iter.peek() {
        if ch == '\u{200D}' {
            iter.next();
            end = idx + ch.len_utf8();
            if let Some((next_idx, next_ch)) = iter.next() {
                end = next_idx + next_ch.len_utf8();
            }
            continue;
        }
        let extends_cluster = ch == '\u{FE0F}'
            || ch == '\u{FE0E}'
            || ch == '\u{20E3}'
            || ('\u{1F3FB}'..='\u{1F3FF}').contains(&ch)
            || ('\u{E0020}'..='\u{E007F}').contains(&ch)
            || (ch != '\t'
                && ch != '\n'
                && ch != '\r'
                && !ch.is_control()
                && UnicodeWidthChar::width(ch) == Some(0));
        if extends_cluster {
            iter.next();
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    &s[..end]
}

fn plain_segment_width(segment: &str) -> usize {
    if !segment.contains('\t') {
        return UnicodeWidthStr::width(segment);
    }
    let mut total = 0usize;
    let mut first = true;
    for part in segment.split('\t') {
        if !first {
            total += 4;
        }
        total += UnicodeWidthStr::width(part);
        first = false;
    }
    total
}

/// Strips full ANSI CSI (`\x1b[...@-~`), OSC (`\x1b]...\x07` or `\x1b\\`), and 2-byte ESC
/// sequences plus raw C0/DEL/C1 control bytes while expanding `\t` into 4 spaces so code
/// blocks and unified diffs preserve indentation cleanly without escape leftovers or tab drift.
pub fn sanitize_display_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while !rest.is_empty() {
        if rest.starts_with('\x1b') {
            let skip = ansi_escape_len(rest);
            rest = &rest[skip..];
            continue;
        }
        let seg_end = rest.find('\x1b').unwrap_or(rest.len());
        for c in rest[..seg_end].chars() {
            if c == '\t' {
                out.push_str("    ");
                continue;
            }
            let code = c as u32;
            if code >= 0x20 && code != 0x7f && !(0x80..=0x9f).contains(&code) {
                out.push(c);
            }
        }
        rest = &rest[seg_end..];
    }
    out
}

/// Truncates a plain (non-ANSI) string cleanly to `max_cols` display columns using
/// `unicode-width`, appending `…` when truncated. Safe on CJK, ZWJ/VS16 emoji, and narrow widths.
pub fn truncate_to_width(text: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let clean = sanitize_display_text(text);
    let total_width = display_width(&clean);
    if total_width <= max_cols {
        return clean;
    }
    let mut out = String::new();
    let mut used = 0usize;
    let budget = max_cols.saturating_sub(1);
    let mut rest = clean.as_str();
    while !rest.is_empty() {
        let cluster = next_display_cluster(rest);
        let w = plain_segment_width(cluster);
        if used + w > budget {
            break;
        }
        out.push_str(cluster);
        used += w;
        rest = &rest[cluster.len()..];
    }
    if max_cols >= 1 {
        out.push('…');
    }
    out
}

/// Keeps the **trailing** end of a single-line input field visible when it exceeds `max_cols`
/// (horizontal left-scroll `…tail`), so users always see what they are actively typing!
pub fn scroll_tail_to_width(text: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let clean = sanitize_display_text(text);
    if display_width(&clean) <= max_cols {
        return clean;
    }
    let budget = max_cols.saturating_sub(1);
    let mut clusters = Vec::new();
    let mut rest = clean.as_str();
    while !rest.is_empty() {
        let cluster = next_display_cluster(rest);
        clusters.push(cluster);
        rest = &rest[cluster.len()..];
    }
    let mut rev_clusters = Vec::new();
    let mut used = 0usize;
    for &cluster in clusters.iter().rev() {
        let w = plain_segment_width(cluster);
        if used + w > budget {
            break;
        }
        rev_clusters.push(cluster);
        used += w;
    }
    rev_clusters.reverse();
    let mut out = String::with_capacity(clean.len().min(max_cols * 4) + 3);
    out.push('…');
    for cluster in rev_clusters {
        out.push_str(cluster);
    }
    out
}

/// Computes display width of a plain string using `UnicodeWidthStr::width` (expanding `\t`
/// as 4 columns) so ZWJ and VS16 emoji measure accurately.
pub fn display_width(text: &str) -> usize {
    plain_segment_width(text)
}

/// Computes visible terminal column width of a string that MAY contain ANSI CSI (`\x1b[...m`)
/// and OSC (`\x1b]...ST` / `\x07`) escape sequences, measuring plain segments with
/// `UnicodeWidthStr::width` (expanding `\t` as 4 columns).
pub fn visible_width(ansi: &str) -> usize {
    let mut width = 0usize;
    let mut rest = ansi;
    while !rest.is_empty() {
        if rest.starts_with('\x1b') {
            let skip = ansi_escape_len(rest);
            rest = &rest[skip..];
            continue;
        }
        let seg_end = rest.find('\x1b').unwrap_or(rest.len());
        width += plain_segment_width(&rest[..seg_end]);
        rest = &rest[seg_end..];
    }
    width
}

/// Truncates an ANSI-styled single row cleanly to at most `max_cols` visible columns,
/// preserving escape sequences emitted before the cutoff and always closing with `\x1b[0m`
/// + OSC 8 reset when truncated. Prevents unexpected physical line wraps in `InlineDock`!
pub fn truncate_ansi_to_width(ansi: &str, max_cols: usize) -> String {
    if visible_width(ansi) <= max_cols {
        return ansi.to_string();
    }
    let mut out = String::with_capacity(ansi.len());
    let mut used = 0usize;
    let mut had_escape = false;
    let mut rest = ansi;
    while !rest.is_empty() {
        if rest.starts_with('\x1b') {
            had_escape = true;
            let esc_len = ansi_escape_len(rest);
            out.push_str(&rest[..esc_len]);
            rest = &rest[esc_len..];
            continue;
        }
        let seg_end = rest.find('\x1b').unwrap_or(rest.len());
        let mut seg = &rest[..seg_end];
        let mut clipped = false;
        while !seg.is_empty() {
            let cluster = next_display_cluster(seg);
            let w = plain_segment_width(cluster);
            if used + w > max_cols {
                clipped = true;
                break;
            }
            out.push_str(cluster);
            used += w;
            seg = &seg[cluster.len()..];
        }
        if clipped {
            break;
        }
        rest = &rest[seg_end..];
    }
    if had_escape {
        out.push_str("\x1b]8;;\x1b\\\x1b[0m");
    }
    out
}

/// Truncates an ANSI-styled string to at most `max_cols` visible display columns,
/// preserving SGR and OSC 8 sequences emitted before the cutoff. Returns `ansi`
/// unchanged when its visible width is already `<= max_cols`; otherwise truncates to
/// `max_cols.saturating_sub(1)`, appends `"…"` (or `""` if `max_cols == 0`), closes
/// any active OSC 8 hyperlink (`\x1b]8;;\x1b\\`), and appends `\x1b[0m` if any SGR
/// sequence was emitted.
pub fn truncate_ansi_with_ellipsis(ansi: &str, max_cols: usize) -> String {
    if visible_width(ansi) <= max_cols {
        return ansi.to_string();
    }
    if max_cols == 0 {
        return String::new();
    }
    let budget = max_cols.saturating_sub(1);
    let mut out = String::with_capacity(ansi.len() + 16);
    let mut used = 0usize;
    let mut had_sgr = false;
    let mut osc8_open = false;
    let mut rest = ansi;
    while !rest.is_empty() {
        if rest.starts_with('\x1b') {
            let esc_len = ansi_escape_len(rest);
            let seq = &rest[..esc_len];
            if seq.starts_with("\x1b[") && seq.ends_with('m') {
                had_sgr = true;
            } else if let Some(body) = seq.strip_prefix("\x1b]8;") {
                let payload = body
                    .strip_suffix("\x1b\\")
                    .or_else(|| body.strip_suffix('\x07'))
                    .unwrap_or(body);
                osc8_open = payload
                    .split_once(';')
                    .is_some_and(|(_, uri)| !uri.is_empty());
            }
            out.push_str(seq);
            rest = &rest[esc_len..];
            continue;
        }
        let seg_end = rest.find('\x1b').unwrap_or(rest.len());
        let mut seg = &rest[..seg_end];
        let mut clipped = false;
        while !seg.is_empty() {
            let cluster = next_display_cluster(seg);
            let w = plain_segment_width(cluster);
            if used + w > budget {
                clipped = true;
                break;
            }
            out.push_str(cluster);
            used += w;
            seg = &seg[cluster.len()..];
        }
        if clipped {
            break;
        }
        rest = &rest[seg_end..];
    }
    out.push('…');
    if osc8_open {
        out.push_str("\x1b]8;;\x1b\\");
    }
    if had_sgr {
        out.push_str("\x1b[0m");
    }
    out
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

/// OSC 7 working-directory reporting with RFC 3986 percent-encoding of spaces/`#`/`?`/`%`.
pub fn osc7_cwd(path: &str) -> String {
    let clean = sanitize_osc_param(path);
    let mut encoded = String::with_capacity(clean.len() + 16);
    for b in clean.bytes() {
        match b {
            b' ' | b'#' | b'?' | b'%' => encoded.push_str(&format!("%{b:02X}")),
            _ => encoded.push(b as char),
        }
    }
    format!("\x1b]7;file://{encoded}\x1b\\")
}

/// OSC 52 clipboard write (expects caller-provided base64 payload, sanitized).
pub fn osc52_clipboard(base64_payload: &str) -> String {
    let clean = sanitize_osc_param(base64_payload);
    format!("\x1b]52;c;{clean}\x1b\\")
}

/// OSC 52 clipboard write from raw UTF-8 text: encodes as standard base64 per xterm/Ghostty spec,
/// capping raw bytes to 74 KiB (within common 100 KiB terminal OSC 52 buffer limits).
pub fn osc52_clipboard_text(raw: &str) -> String {
    const MAX_RAW_BYTES: usize = 74 * 1024;
    let slice = if raw.len() <= MAX_RAW_BYTES {
        raw
    } else {
        let mut end = MAX_RAW_BYTES;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        &raw[..end]
    };
    let b64 = encode_base64(slice.as_bytes());
    format!("\x1b]52;c;{b64}\x1b\\")
}

/// Ghostty / Orca OSC 7501 Program Status protocol for CLI coding agents:
/// `state`: `"idle" | "working" | "done" | "blocked" | "error" | "clear"`.
/// `kind` (optional when blocked): `"permission" | "question" | "auth"`.
/// Strips `:` / `=` delimiters and caps payload per Orca protocol spec.
pub fn osc7501_program_status(
    state: &str,
    kind: Option<&str>,
    progress: Option<u8>,
    app: &str,
    msg: Option<&str>,
) -> String {
    let clean_field = |s: &str, cap: usize| -> String {
        sanitize_osc_param(s)
            .chars()
            .filter(|&c| c != ':' && c != '=' && c != ';')
            .take(cap)
            .collect()
    };
    let st = clean_field(state, 16);
    let mut parts = vec![format!("state={st}")];
    if let Some(k) = kind {
        let ck = clean_field(k, 16);
        if !ck.is_empty() {
            parts.push(format!("kind={ck}"));
        }
    }
    if let Some(p) = progress {
        parts.push(format!("progress={}", p.min(100)));
    }
    let clean_app = clean_field(app, 32);
    if !clean_app.is_empty() {
        parts.push(format!("app={clean_app}"));
    }
    if let Some(m) = msg {
        let clean_msg: String = sanitize_osc_param(m).chars().take(160).collect();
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
