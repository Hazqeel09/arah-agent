//! Semantic TUI theme catalog (`dark`, `light`, `solarized-dark`, `high-contrast`)
//! and sanitized terminal OSC emitters (OSC 8 hyperlinks, OSC 9;4 native progress bar,
//! OSC 7 CWD reporting, OSC 52 clipboard).

use serde::{Deserialize, Serialize};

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
}

impl ResolvedTheme {
    pub fn resolve(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "light" => Self {
                name: "light".into(),
                mode: "light".into(),
                accent_sgr: "\x1b[38;2;0;102;204m".into(),
                ok_sgr: "\x1b[38;2;20;133;79m".into(),
                warn_sgr: "\x1b[38;2;179;107;0m".into(),
                error_sgr: "\x1b[38;2;204;34;41m".into(),
                muted_sgr: "\x1b[38;2;96;107;123m".into(),
                ins_sgr: "\x1b[38;2;18;128;61m".into(),
                del_sgr: "\x1b[38;2;196;38;46m".into(),
                reset_sgr: "\x1b[0m".into(),
            },
            "solarized-dark" | "solarized" => Self {
                name: "solarized-dark".into(),
                mode: "dark".into(),
                accent_sgr: "\x1b[38;2;38;139;210m".into(),
                ok_sgr: "\x1b[38;2;133;153;0m".into(),
                warn_sgr: "\x1b[38;2;181;137;0m".into(),
                error_sgr: "\x1b[38;2;220;50;47m".into(),
                muted_sgr: "\x1b[38;2;88;110;117m".into(),
                ins_sgr: "\x1b[38;2;42;161;152m".into(),
                del_sgr: "\x1b[38;2;203;75;22m".into(),
                reset_sgr: "\x1b[0m".into(),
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
            },
            _ => Self {
                name: "dark".into(),
                mode: "dark".into(),
                accent_sgr: "\x1b[38;2;89;194;255m".into(),
                ok_sgr: "\x1b[38;2;58;217;150m".into(),
                warn_sgr: "\x1b[38;2;255;180;84m".into(),
                error_sgr: "\x1b[38;2;255;107;107m".into(),
                muted_sgr: "\x1b[38;2;139;155;180m".into(),
                ins_sgr: "\x1b[38;2;82;224;142m".into(),
                del_sgr: "\x1b[38;2;242;109;120m".into(),
                reset_sgr: "\x1b[0m".into(),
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
        if text.is_empty() {
            return String::new();
        }
        text.split('\n')
            .map(|line| format!("{sgr}{line}{}", self.reset_sgr))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Strips raw ASCII control bytes (ESC, BEL, C0, DEL) so untrusted strings can never inject
/// terminal escape sequences inside OSC payloads.
pub fn sanitize_osc_param(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            let code = c as u32;
            code >= 0x20 && code != 0x7f
        })
        .collect()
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
