//! Clean terminal Markdown, GFM tables, zero-dep syntax-colored code blocks,
//! OSC 8 links, welcome header, tool-call cards, and colored unified diff renderers
//! styled with `ResolvedTheme` tokens (preserving tab indentation & narrow-width safety).

use crate::theme::{
    ResolvedTheme, display_width, osc8_hyperlink, sanitize_display_text, truncate_to_width,
};

pub const BRAILLE_SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// 3-tier scientific verification badge modeled on Orca's honest `unverifiable` taxonomy:
/// never claims "verified" unless an offline-auditable `arah-pce-v1` receipt exists!
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofTier {
    /// Offline-verified `arah-pce-v1` cryptographic proof bundle (Lean 4 + 3-PID isolated).
    Certified,
    /// Monotonic guards and/or live TapeStore structural verification active.
    Structural,
    /// No cryptographic proof receipt or active tape drop yet.
    Unverified,
}

impl ProofTier {
    pub fn plain_badge(self) -> &'static str {
        match self {
            Self::Certified => "✓ certified",
            Self::Structural => "◆ structural",
            Self::Unverified => "◌ unverified",
        }
    }

    pub fn styled_badge(self, theme: &ResolvedTheme) -> String {
        match self {
            Self::Certified => theme.ok("✓ certified"),
            Self::Structural => theme.accent("◆ structural"),
            Self::Unverified => theme.warn("◌ unverified"),
        }
    }
}

/// Renders a compact visual context-window usage bar (`████░░░░ 42%`).
pub fn render_context_bar(used_tokens: usize, budget_tokens: usize, slots: usize) -> String {
    let w = slots.clamp(4, 16);
    if budget_tokens == 0 {
        return format!("{} 0%", "░".repeat(w));
    }
    let ratio = (used_tokens as f64 / budget_tokens as f64).clamp(0.0, 1.0);
    let filled = ((ratio * w as f64).round() as usize).min(w);
    let pct = (ratio * 100.0).round() as u8;
    format!("{}{} {pct}%", "█".repeat(filled), "░".repeat(w - filled))
}

/// 3-state live detail disclosure tier (`Ctrl+O` cycle, modeled on `prime-agent/chrome.rs`):
/// - `Compact`: quiet tool cards + final answers only
/// - `Details`: adds thinking excerpts + inline file diffs
/// - `Expanded`: shows full reasoning traces + raw tool output previews
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailLevel {
    Compact,
    Details,
    Expanded,
}

impl DetailLevel {
    pub fn next(self) -> Self {
        match self {
            Self::Compact => Self::Details,
            Self::Details => Self::Expanded,
            Self::Expanded => Self::Compact,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Details => "details",
            Self::Expanded => "expanded",
        }
    }
}

/// Renders a crisp, 2-line borderless startup header (product register: zero boxy card clutter).
#[allow(clippy::too_many_arguments)]
pub fn render_compact_header(
    theme: &ResolvedTheme,
    version: &str,
    profile: &str,
    workspace: &str,
    tool_count: usize,
    guard_count: usize,
    provider_label: &str,
    provider_ready: bool,
    width: usize,
) -> String {
    let w = width.clamp(24, 100);
    let line1 = truncate_to_width(
        &format!("arah-agent v{version} · {profile} · {workspace}"),
        w.saturating_sub(2),
    );
    let prov_dot = if provider_ready { "●" } else { "○" };
    let prov_sgr = if provider_ready {
        &theme.ok_sgr
    } else {
        &theme.warn_sgr
    };
    let meta =
        format!(" · {tool_count} tools · {guard_count} guards · / commands · @ files · /login");
    let max_meta = w.saturating_sub(display_width(provider_label) + 4);
    let meta_trim = truncate_to_width(&meta, max_meta);
    format!(
        " {}\n {} {}{}\n",
        theme.paint(&format!("{}{}", theme.accent_sgr, theme.bold_sgr), &line1),
        theme.paint(prov_sgr, prov_dot),
        theme.paint(
            prov_sgr,
            &truncate_to_width(provider_label, w.saturating_sub(6))
        ),
        theme.paint(&theme.dim_sgr, &meta_trim),
    )
}

/// Renders a quiet, collapsible-style thinking / reasoning excerpt block (`Ctrl+O`).
pub fn render_thinking_block(
    theme: &ResolvedTheme,
    thinking: &str,
    max_lines: usize,
    width: usize,
) -> String {
    let clean_lines: Vec<&str> = thinking.lines().filter(|l| !l.trim().is_empty()).collect();
    if clean_lines.is_empty() {
        return String::new();
    }
    let w = width.clamp(24, 76);
    let mut out = format!(
        "  {} {}\n",
        theme.paint(&theme.dim_sgr, "╭─"),
        theme.paint(
            &format!("{}{}", theme.dim_sgr, theme.italic_sgr),
            &format!("thinking ({} lines)", clean_lines.len())
        )
    );
    for l in clean_lines.iter().take(max_lines) {
        let safe = truncate_to_width(&sanitize_display_text(l), w.saturating_sub(6));
        out.push_str(&format!(
            "  {} {}\n",
            theme.paint(&theme.border_sgr, "│"),
            theme.paint(&format!("{}{}", theme.dim_sgr, theme.italic_sgr), &safe)
        ));
    }
    if clean_lines.len() > max_lines {
        out.push_str(&format!(
            "  {} {}\n",
            theme.paint(&theme.border_sgr, "╰─"),
            theme.paint(
                &theme.dim_sgr,
                &format!(
                    "… +{} more lines (Ctrl+O to expand)",
                    clean_lines.len() - max_lines
                )
            )
        ));
    } else {
        out.push_str(&format!("  {}\n", theme.paint(&theme.border_sgr, "╰────")));
    }
    out
}

/// Renders a refined, uncluttered welcome header block committed once into scrollback.
/// Safely clamps down to narrow terminals (`width.min(92)` without ever exceeding `width`).
#[allow(clippy::too_many_arguments)]
pub fn render_welcome_header(
    theme: &ResolvedTheme,
    version: &str,
    profile: &str,
    workspace: &str,
    plugins: &[String],
    tool_count: usize,
    guard_count: usize,
    provider_label: &str,
    provider_ready: bool,
    width: usize,
) -> String {
    let w = width.clamp(20, 92).min(width.max(20));
    let inner_w = w.saturating_sub(2);
    let mut out = String::new();

    let title = format!(" arah-agent v{version} ");
    let badge = format!(" {profile} ");
    let tw = display_width(&title);
    let bw = display_width(&badge);
    if tw + bw <= inner_w {
        let fill = inner_w - tw - bw;
        out.push_str(&format!(
            "{}{}{}{}{}\n",
            theme.paint(&theme.border_sgr, "╭"),
            theme.paint(&format!("{}{}", theme.accent_sgr, theme.bold_sgr), &title),
            theme.paint(&theme.border_sgr, &"─".repeat(fill)),
            theme.paint(&theme.ok_sgr, &badge),
            theme.paint(&theme.border_sgr, "╮"),
        ));
    } else {
        let t = truncate_to_width(&title, inner_w);
        let fill = inner_w.saturating_sub(display_width(&t));
        out.push_str(&format!(
            "{}{}{}{}\n",
            theme.paint(&theme.border_sgr, "╭"),
            theme.paint(&format!("{}{}", theme.accent_sgr, theme.bold_sgr), &t),
            theme.paint(&theme.border_sgr, &"─".repeat(fill)),
            theme.paint(&theme.border_sgr, "╮"),
        ));
    }

    let row = |k: &str, v: &str, v_sgr: &str| -> String {
        let key_col = format!("  {k:<10} ");
        let kw = display_width(&key_col);
        if kw + 4 > inner_w {
            let compact = truncate_to_width(&format!(" {k}: {v}"), inner_w);
            let pad = inner_w.saturating_sub(display_width(&compact));
            return format!(
                "{}{}{}{}\n",
                theme.paint(&theme.border_sgr, "│"),
                theme.paint(v_sgr, &compact),
                " ".repeat(pad),
                theme.paint(&theme.border_sgr, "│"),
            );
        }
        let budget = inner_w.saturating_sub(kw + 1);
        let val = truncate_to_width(v, budget);
        let pad = inner_w.saturating_sub(kw + display_width(&val));
        format!(
            "{}{}{}{}{}\n",
            theme.paint(&theme.border_sgr, "│"),
            theme.paint(&theme.muted_sgr, &key_col),
            theme.paint(v_sgr, &val),
            " ".repeat(pad),
            theme.paint(&theme.border_sgr, "│"),
        )
    };

    out.push_str(&row("workspace", workspace, &theme.fg_sgr));
    let plug_summary = format!(
        "{} ({tool_count} tools · {guard_count} monotonic guards)",
        plugins.join(", ")
    );
    out.push_str(&row("plugins", &plug_summary, &theme.fg_sgr));
    let prov_sgr = if provider_ready {
        &theme.ok_sgr
    } else {
        &theme.warn_sgr
    };
    let prov_dot = if provider_ready { "● " } else { "○ " };
    out.push_str(&row(
        "provider",
        &format!("{prov_dot}{provider_label}"),
        prov_sgr,
    ));

    let tip = " Type / for live commands · @ to attach files · /login to connect ";
    let tip_trim = truncate_to_width(tip, inner_w.saturating_sub(2));
    let tfill = inner_w.saturating_sub(display_width(&tip_trim));
    out.push_str(&format!(
        "{}{}{}{}\n",
        theme.paint(&theme.border_sgr, "╰"),
        theme.paint(&theme.dim_sgr, &tip_trim),
        theme.paint(&theme.border_sgr, &"─".repeat(tfill)),
        theme.paint(&theme.border_sgr, "╯"),
    ));
    out
}

/// Renders a committed user prompt block with clean visual distinction.
pub fn render_user_message(theme: &ResolvedTheme, prompt: &str) -> String {
    let mut out = String::new();
    for (idx, line) in prompt.lines().enumerate() {
        let prefix = if idx == 0 { "❯ " } else { "  " };
        out.push_str(&format!(
            "{}{}\n",
            theme.paint(&format!("{}{}", theme.accent_sgr, theme.bold_sgr), prefix),
            theme.paint(
                &format!("{}{}", theme.fg_sgr, theme.bold_sgr),
                &sanitize_display_text(line)
            )
        ));
    }
    out
}

/// Renders assistant Markdown into clean terminal output:
/// headings (`#`–`####`), GFM box-drawn tables, syntax-colored fenced code blocks,
/// recursive inline formatting (`**bold**`, `*italic*`, `` `code` ``, `~~strike~~`, `[link](url)` OSC 8),
/// task checkboxes, bullet & numbered lists, blockquotes, and rules.
pub fn render_markdown(theme: &ResolvedTheme, md: &str, width: usize) -> String {
    let w = width.clamp(24, 120);
    let raw_lines: Vec<&str> = md.lines().collect();
    let mut out = String::new();
    let mut i = 0usize;
    let mut in_code = false;
    let mut code_lang = String::new();

    while i < raw_lines.len() {
        let raw_line = raw_lines[i];
        let trimmed = raw_line.trim_start();

        // Fenced code blocks
        if let Some(fence) = trimmed.strip_prefix("```") {
            if !in_code {
                in_code = true;
                code_lang = sanitize_display_text(fence.trim()).to_ascii_lowercase();
                let label = if code_lang.is_empty() {
                    " code ".to_string()
                } else {
                    format!(" {code_lang} ")
                };
                let bar = "─".repeat(w.saturating_sub(display_width(&label) + 4).min(72));
                out.push_str(&format!(
                    "  {}{}{}\n",
                    theme.paint(&theme.border_sgr, "╭─"),
                    theme.paint(&theme.muted_sgr, &label),
                    theme.paint(&theme.border_sgr, &bar)
                ));
            } else {
                in_code = false;
                code_lang.clear();
                let bar = "─".repeat(w.saturating_sub(4).min(76));
                out.push_str(&format!(
                    "  {}\n",
                    theme.paint(&theme.border_sgr, &format!("╰{bar}"))
                ));
            }
            i += 1;
            continue;
        }

        if in_code {
            let safe = sanitize_display_text(raw_line);
            let inner_code_w = w.saturating_sub(6).clamp(16, 86);
            if display_width(&safe) <= inner_code_w {
                let colored = highlight_code_line(theme, &code_lang, &safe);
                let pad = inner_code_w.saturating_sub(display_width(&safe));
                out.push_str(&format!(
                    "  {} {}{colored}{}{}\n",
                    theme.paint(&theme.border_sgr, "│"),
                    theme.code_bg_sgr,
                    " ".repeat(pad),
                    theme.reset_sgr
                ));
            } else {
                // Strictly wrap long code lines inside the `│` gutter so borders never tear!
                let mut cur = String::new();
                let mut cur_w = 0usize;
                for ch in safe.chars() {
                    let cw = display_width(&ch.to_string());
                    if cur_w + cw > inner_code_w && !cur.is_empty() {
                        let colored = highlight_code_line(theme, &code_lang, &cur);
                        let pad = inner_code_w.saturating_sub(cur_w);
                        out.push_str(&format!(
                            "  {} {}{colored}{}{}\n",
                            theme.paint(&theme.border_sgr, "│"),
                            theme.code_bg_sgr,
                            " ".repeat(pad),
                            theme.reset_sgr
                        ));
                        cur.clear();
                        cur_w = 0;
                    }
                    cur.push(ch);
                    cur_w += cw;
                }
                if !cur.is_empty() {
                    let colored = highlight_code_line(theme, &code_lang, &cur);
                    let pad = inner_code_w.saturating_sub(cur_w);
                    out.push_str(&format!(
                        "  {} {}{colored}{}{}\n",
                        theme.paint(&theme.border_sgr, "│"),
                        theme.code_bg_sgr,
                        " ".repeat(pad),
                        theme.reset_sgr
                    ));
                }
            }
            i += 1;
            continue;
        }

        // GFM pipe tables (header row + separator row `|---|---|`)
        if trimmed.contains('|')
            && i + 1 < raw_lines.len()
            && is_table_separator_row(raw_lines[i + 1])
        {
            let mut table_rows = Vec::new();
            table_rows.push(parse_table_cells(raw_line));
            i += 2; // skip separator
            while i < raw_lines.len() && raw_lines[i].trim().contains('|') {
                let row_t = raw_lines[i].trim();
                if row_t.is_empty() {
                    break;
                }
                table_rows.push(parse_table_cells(raw_lines[i]));
                i += 1;
            }
            out.push_str(&render_gfm_table(theme, &table_rows, w));
            continue;
        }

        // Headings (`#` .. `####`) with inline spans preserved
        if let Some(h) = trimmed
            .strip_prefix("#### ")
            .or_else(|| trimmed.strip_prefix("### "))
        {
            out.push_str(&format!(
                "{}{}{}{}\n",
                theme.accent_sgr,
                theme.bold_sgr,
                render_inline_spans(theme, h),
                theme.reset_sgr
            ));
            i += 1;
            continue;
        }
        if let Some(h) = trimmed.strip_prefix("## ") {
            out.push_str(&format!(
                "\n{}{}{}{}\n",
                theme.accent_sgr,
                theme.bold_sgr,
                render_inline_spans(theme, h),
                theme.reset_sgr
            ));
            i += 1;
            continue;
        }
        if let Some(h) = trimmed.strip_prefix("# ") {
            let clean = sanitize_display_text(h);
            out.push_str(&format!(
                "\n{}{}{}{}\n{}\n",
                theme.fg_sgr,
                theme.bold_sgr,
                render_inline_spans(theme, h),
                theme.reset_sgr,
                theme.paint(
                    &theme.border_sgr,
                    &"─".repeat(display_width(&clean).clamp(8, w.min(72)))
                )
            ));
            i += 1;
            continue;
        }

        // Horizontal rule
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            out.push_str(&format!(
                "{}\n",
                theme.paint(&theme.border_sgr, &"─".repeat(w.min(68)))
            ));
            i += 1;
            continue;
        }

        // Blockquote
        if let Some(q) = trimmed.strip_prefix("> ") {
            out.push_str(&format!(
                "  {} {}{}{}{}\n",
                theme.paint(&theme.border_sgr, "│"),
                theme.muted_sgr,
                theme.italic_sgr,
                render_inline_spans(theme, q),
                theme.reset_sgr
            ));
            i += 1;
            continue;
        }

        // Task list checkboxes (`- [x] ...` / `- [ ] ...`)
        if let Some(rest) = trimmed
            .strip_prefix("- [x] ")
            .or_else(|| trimmed.strip_prefix("- [X] "))
        {
            let indent = " ".repeat(raw_line.len() - trimmed.len());
            out.push_str(&format!(
                "{indent}{} {}\n",
                theme.ok("☑"),
                render_inline_spans(theme, rest)
            ));
            i += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- [ ] ") {
            let indent = " ".repeat(raw_line.len() - trimmed.len());
            out.push_str(&format!(
                "{indent}{} {}\n",
                theme.muted("☐"),
                render_inline_spans(theme, rest)
            ));
            i += 1;
            continue;
        }

        // Bullet list
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let indent = " ".repeat(raw_line.len() - trimmed.len());
            out.push_str(&format!(
                "{indent}{} {}\n",
                theme.paint(&theme.accent_sgr, "•"),
                render_inline_spans(theme, rest)
            ));
            i += 1;
            continue;
        }

        // Ordered list (`1. item`)
        if let Some((num_prefix, rest)) = split_ordered_list(trimmed) {
            let indent = " ".repeat(raw_line.len() - trimmed.len());
            out.push_str(&format!(
                "{indent}{} {}\n",
                theme.paint(&theme.accent_sgr, num_prefix),
                render_inline_spans(theme, rest)
            ));
            i += 1;
            continue;
        }

        out.push_str(&format!("{}\n", render_inline_spans(theme, raw_line)));
        i += 1;
    }

    if in_code {
        let bar = "─".repeat(w.saturating_sub(4).min(76));
        out.push_str(&format!(
            "  {}\n",
            theme.paint(&theme.border_sgr, &format!("╰{bar}"))
        ));
    }
    out
}

fn split_ordered_list(trimmed: &str) -> Option<(&str, &str)> {
    let dot = trimmed.find(". ")?;
    if dot > 0 && dot <= 4 && trimmed[..dot].chars().all(|c| c.is_ascii_digit()) {
        Some((&trimmed[..=dot], &trimmed[dot + 2..]))
    } else {
        None
    }
}

fn is_table_separator_row(line: &str) -> bool {
    let t = line.trim();
    if !t.contains('-') || !t.contains('|') {
        return false;
    }
    t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn parse_table_cells(line: &str) -> Vec<String> {
    let mut s = line.trim();
    if let Some(rest) = s.strip_prefix('|') {
        s = rest;
    }
    if let Some(rest) = s.strip_suffix('|') {
        s = rest;
    }
    s.split('|')
        .map(|c| sanitize_display_text(c.trim()))
        .collect()
}

fn render_gfm_table(theme: &ResolvedTheme, rows: &[Vec<String>], width: usize) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let col_count = rows.iter().map(Vec::len).max().unwrap_or(0);
    if col_count == 0 {
        return String::new();
    }
    let mut widths = vec![3usize; col_count];
    for r in rows {
        for (c, cell) in r.iter().enumerate() {
            widths[c] = widths[c].max(display_width(cell));
        }
    }
    // Proportionally shrink columns if wider than terminal
    let chrome = 2 + col_count * 3 + 1;
    let max_cells_w = width.saturating_sub(chrome).max(col_count * 4);
    let total_w: usize = widths.iter().sum();
    if total_w > max_cells_w {
        for cw in &mut widths {
            *cw = ((*cw * max_cells_w) / total_w).max(4);
        }
    }

    let make_border = |left: &str, mid: &str, right: &str| -> String {
        let segs: Vec<String> = widths.iter().map(|&w| "─".repeat(w + 2)).collect();
        format!(
            "  {}\n",
            theme.paint(
                &theme.border_sgr,
                &format!("{left}{}{right}", segs.join(mid))
            )
        )
    };

    let mut out = String::new();
    out.push_str(&make_border("┌", "┬", "┐"));
    for (r_idx, row) in rows.iter().enumerate() {
        out.push_str("  ");
        out.push_str(&theme.paint(&theme.border_sgr, "│"));
        for (c, &col_w) in widths.iter().enumerate() {
            let raw = row.get(c).map(String::as_str).unwrap_or("");
            let trimmed = truncate_to_width(raw, col_w);
            let pad = col_w.saturating_sub(display_width(&trimmed));
            if r_idx == 0 {
                out.push_str(&format!(
                    " {}{}{trimmed}{}{}",
                    theme.accent_sgr,
                    theme.bold_sgr,
                    " ".repeat(pad),
                    theme.reset_sgr
                ));
            } else {
                out.push_str(&format!(" {trimmed}{}", " ".repeat(pad)));
            }
            out.push(' ');
            out.push_str(&theme.paint(&theme.border_sgr, "│"));
        }
        out.push('\n');
        if r_idx == 0 && rows.len() > 1 {
            out.push_str(&make_border("├", "┼", "┤"));
        }
    }
    out.push_str(&make_border("└", "┴", "┘"));
    out
}

/// Zero-dependency keyword/comment/string syntax coloring for code fences
/// (`rust`, `python`, `bash`/`sh`, `json`, `toml`, `lean`).
fn highlight_code_line(theme: &ResolvedTheme, lang: &str, line: &str) -> String {
    if theme.is_plain() {
        return line.to_string();
    }
    let trimmed = line.trim_start();
    // Full-line comments
    let is_comment = match lang {
        "rust" | "rs" | "ts" | "js" | "c" | "cpp" | "go" => trimmed.starts_with("//"),
        "lean" | "lean4" => trimmed.starts_with("--"),
        "python" | "py" | "bash" | "sh" | "zsh" | "toml" | "yaml" => trimmed.starts_with('#'),
        _ => false,
    };
    if is_comment {
        return format!("{}{line}{}", theme.dim_sgr, theme.reset_sgr);
    }

    let keywords: &[&str] = match lang {
        "rust" | "rs" => &[
            "fn", "pub", "let", "mut", "struct", "enum", "impl", "trait", "match", "if", "else",
            "for", "while", "loop", "return", "async", "await", "use", "mod", "const", "where",
        ],
        "python" | "py" => &[
            "def", "class", "import", "from", "return", "if", "elif", "else", "for", "while",
            "with", "as", "async", "await", "try", "except", "raise", "True", "False", "None",
        ],
        "lean" | "lean4" => &[
            "theorem",
            "lemma",
            "def",
            "structure",
            "inductive",
            "axiom",
            "by",
            "where",
            "import",
            "namespace",
            "open",
            "example",
            "fun",
            "match",
            "with",
            "Prop",
            "Type",
        ],
        "bash" | "sh" | "zsh" => &[
            "if", "then", "else", "fi", "for", "do", "done", "export", "local", "set", "return",
        ],
        "json" => &["true", "false", "null"],
        _ => &[],
    };

    let is_rust = matches!(lang, "rust" | "rs");
    let mut out = String::with_capacity(line.len() + 32);
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        // Double-quoted strings (all languages) or single-quoted strings (non-Rust)
        if chars[i] == '"' || (!is_rust && chars[i] == '\'') {
            let q = chars[i];
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if chars[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let s: String = chars[start..i].iter().collect();
            out.push_str(&format!("{}{s}{}", theme.ok_sgr, theme.fg_sgr));
            continue;
        }
        // Rust single quote: distinguish char literals ('a', '\n', '\u{1F600}') from lifetimes ('a, 'static)
        if is_rust && chars[i] == '\'' {
            let start = i;
            // Escaped char literal: '\x' or '\xNN' or '\u{...}'
            if i + 2 < chars.len() && chars[i + 1] == '\\' {
                let mut j = i + 2;
                while j < chars.len() && j < i + 14 && chars[j] != '\'' {
                    j += 1;
                }
                if j < chars.len() && chars[j] == '\'' {
                    let s: String = chars[start..=j].iter().collect();
                    out.push_str(&format!("{}{s}{}", theme.ok_sgr, theme.fg_sgr));
                    i = j + 1;
                    continue;
                }
            }
            // Single-char literal: 'x'
            if i + 2 < chars.len() && chars[i + 1] != '\'' && chars[i + 2] == '\'' {
                let s: String = chars[start..=i + 2].iter().collect();
                out.push_str(&format!("{}{s}{}", theme.ok_sgr, theme.fg_sgr));
                i += 3;
                continue;
            }
            // Rust lifetime ('a, 'static, '_)
            if i + 1 < chars.len() && (chars[i + 1].is_ascii_alphabetic() || chars[i + 1] == '_') {
                i += 1;
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let lt: String = chars[start..i].iter().collect();
                out.push_str(&format!("{}{lt}{}", theme.warn_sgr, theme.fg_sgr));
                continue;
            }
            out.push('\'');
            i += 1;
            continue;
        }
        // Identifiers / keywords
        if chars[i].is_ascii_alphabetic() || chars[i] == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if keywords.contains(&word.as_str()) {
                out.push_str(&format!(
                    "{}{}{word}{}{}",
                    theme.accent_sgr, theme.bold_sgr, theme.reset_sgr, theme.code_bg_sgr
                ));
            } else {
                out.push_str(&format!("{}{word}", theme.fg_sgr));
            }
            continue;
        }
        // Numbers
        if chars[i].is_ascii_digit() {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.') {
                i += 1;
            }
            let num: String = chars[start..i].iter().collect();
            out.push_str(&format!("{}{num}{}", theme.warn_sgr, theme.fg_sgr));
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Recursive inline Markdown span renderer supporting:
/// - `` `code` ``
/// - `[label](https://...)` -> OSC 8 clickable hyperlink (or `label (url)` in plain mode)
/// - `**bold**` (recursively handles nested `` `code` `` & `*italic*`!)
/// - `~~strikethrough~~`
/// - Flanking-aware `*italic*` / `_italic_` (never mangles `snake_case_names`)
/// - Backslash escapes (`\*`, `\_`, `` \` ``)
fn render_inline_spans(theme: &ResolvedTheme, line: &str) -> String {
    let safe = sanitize_display_text(line);
    render_inline_recursive(theme, &safe, 0)
}

fn render_inline_recursive(theme: &ResolvedTheme, text: &str, depth: usize) -> String {
    if depth > 4 {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 32);
    let mut i = 0;
    while i < chars.len() {
        // Backslash escape
        if chars[i] == '\\'
            && i + 1 < chars.len()
            && matches!(chars[i + 1], '*' | '_' | '`' | '[' | ']' | '~' | '\\')
        {
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        // Inline `code`
        if chars[i] == '`'
            && let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '`')
        {
            let code: String = chars[i + 1..i + 1 + end_rel].iter().collect();
            out.push_str(&format!(
                "{}{}{}{}",
                theme.code_bg_sgr, theme.accent_sgr, code, theme.reset_sgr
            ));
            i += end_rel + 2;
            continue;
        }
        // Markdown link `[label](url)` -> OSC 8 clickable hyperlink!
        if chars[i] == '['
            && let Some(close_br) = chars[i + 1..].iter().position(|&c| c == ']')
        {
            let after_br = i + 1 + close_br + 1;
            if after_br < chars.len()
                && chars[after_br] == '('
                && let Some(close_par) = chars[after_br + 1..].iter().position(|&c| c == ')')
            {
                let label: String = chars[i + 1..i + 1 + close_br].iter().collect();
                let url: String = chars[after_br + 1..after_br + 1 + close_par]
                    .iter()
                    .collect();
                if url.starts_with("http://")
                    || url.starts_with("https://")
                    || url.starts_with("file://")
                {
                    if theme.is_plain() {
                        out.push_str(&format!("{label} ({url})"));
                    } else {
                        out.push_str(&format!(
                            "{}\x1b[4m{}\x1b[24m{}",
                            theme.accent_sgr,
                            osc8_hyperlink(&url, &label),
                            theme.reset_sgr
                        ));
                    }
                    i = after_br + 1 + close_par + 1;
                    continue;
                }
            }
        }
        // Bold **text** (recursive!)
        if i + 1 < chars.len()
            && chars[i] == '*'
            && chars[i + 1] == '*'
            && let Some(end_rel) = chars[i + 2..].windows(2).position(|w| w == ['*', '*'])
            && end_rel > 0
        {
            let inner: String = chars[i + 2..i + 2 + end_rel].iter().collect();
            let rendered_inner = render_inline_recursive(theme, &inner, depth + 1);
            out.push_str(&format!(
                "{}{}{rendered_inner}{}",
                theme.bold_sgr, theme.fg_sgr, theme.reset_sgr
            ));
            i += end_rel + 4;
            continue;
        }
        // Strikethrough ~~text~~
        if i + 1 < chars.len()
            && chars[i] == '~'
            && chars[i + 1] == '~'
            && let Some(end_rel) = chars[i + 2..].windows(2).position(|w| w == ['~', '~'])
            && end_rel > 0
        {
            let inner: String = chars[i + 2..i + 2 + end_rel].iter().collect();
            if theme.is_plain() {
                out.push_str(&inner);
            } else {
                out.push_str(&format!(
                    "\x1b[9m{}{inner}{}",
                    theme.dim_sgr, theme.reset_sgr
                ));
            }
            i += end_rel + 4;
            continue;
        }
        // Flanking-aware *italic* or _italic_ (never breaks snake_case!)
        if (chars[i] == '*' || chars[i] == '_')
            && i + 1 < chars.len()
            && !chars[i + 1].is_whitespace()
        {
            let delim = chars[i];
            let prev_ok = i == 0 || !chars[i - 1].is_alphanumeric();
            if prev_ok
                && let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == delim)
                && end_rel > 0
                && !chars[i + end_rel].is_whitespace()
            {
                let after = i + 1 + end_rel + 1;
                let next_ok = after >= chars.len() || !chars[after].is_alphanumeric();
                if next_ok {
                    let inner: String = chars[i + 1..i + 1 + end_rel].iter().collect();
                    let rendered_inner = render_inline_recursive(theme, &inner, depth + 1);
                    out.push_str(&format!(
                        "{}{rendered_inner}{}",
                        theme.italic_sgr, theme.reset_sgr
                    ));
                    i = after;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Renders a compact, informative tool execution card with real millisecond timings.
pub fn render_tool_card(
    theme: &ResolvedTheme,
    tool_name: &str,
    ok: bool,
    blocked_by: Option<&str>,
    elapsed_ms: u64,
    summary: &str,
    width: usize,
) -> String {
    let w = width.clamp(24, 100);
    let (glyph, status_sgr, status_txt) = if let Some(guard) = blocked_by {
        ("⊘", &theme.warn_sgr, format!("blocked by {guard}"))
    } else if ok {
        ("✓", &theme.ok_sgr, format!("{elapsed_ms}ms"))
    } else {
        ("✗", &theme.error_sgr, format!("failed · {elapsed_ms}ms"))
    };
    let head = format!(
        "  {} {} {}",
        theme.paint(status_sgr, glyph),
        theme.paint(
            &format!("{}{}", theme.fg_sgr, theme.bold_sgr),
            &sanitize_display_text(tool_name)
        ),
        theme.paint(&theme.dim_sgr, &format!("· {status_txt}"))
    );
    if summary.trim().is_empty() || summary.trim() == "ok" {
        format!("{head}\n")
    } else {
        let clean = truncate_to_width(summary.trim(), w.saturating_sub(8));
        format!(
            "{head}\n    {} {}\n",
            theme.paint(&theme.border_sgr, "╰─"),
            theme.paint(&theme.muted_sgr, &clean)
        )
    }
}

/// Renders a unified diff snippet with uniformly padded tinted `+`/`-` rows and preserved tabs.
pub fn render_unified_diff(
    theme: &ResolvedTheme,
    path: &str,
    diff_text: &str,
    width: usize,
) -> String {
    let w = width.clamp(24, 110);
    let row_w = w.saturating_sub(6);
    let mut added = 0usize;
    let mut removed = 0usize;
    for l in diff_text.lines() {
        if l.starts_with('+') && !l.starts_with("+++") {
            added += 1;
        } else if l.starts_with('-') && !l.starts_with("---") {
            removed += 1;
        }
    }
    let mut out = format!(
        "  {} {} {} {}\n",
        theme.paint(&theme.border_sgr, "╰─"),
        theme.paint(&theme.fg_sgr, &sanitize_display_text(path)),
        theme.paint(&theme.ins_sgr, &format!("+{added}")),
        theme.paint(&theme.del_sgr, &format!("-{removed}"))
    );
    let all_lines: Vec<&str> = diff_text.lines().collect();
    let cap = 40usize;
    for l in all_lines.iter().take(cap) {
        let safe = truncate_to_width(l, row_w);
        let pad = row_w.saturating_sub(display_width(&safe));
        if l.starts_with('+') && !l.starts_with("+++") {
            out.push_str(&format!(
                "    {}{}{safe}{}{}\n",
                theme.ins_bg_sgr,
                theme.ins_sgr,
                " ".repeat(pad),
                theme.reset_sgr
            ));
        } else if l.starts_with('-') && !l.starts_with("---") {
            out.push_str(&format!(
                "    {}{}{safe}{}{}\n",
                theme.del_bg_sgr,
                theme.del_sgr,
                " ".repeat(pad),
                theme.reset_sgr
            ));
        } else if l.starts_with("@@") {
            out.push_str(&format!("    {}\n", theme.paint(&theme.accent_sgr, &safe)));
        } else {
            out.push_str(&format!("    {}\n", theme.paint(&theme.muted_sgr, &safe)));
        }
    }
    if all_lines.len() > cap {
        out.push_str(&format!(
            "    {}\n",
            theme.paint(
                &theme.dim_sgr,
                &format!(
                    "… +{} more diff lines (run /diff for full view)",
                    all_lines.len() - cap
                )
            )
        ));
    }
    out
}
