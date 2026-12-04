//! Clean terminal Markdown, welcome header, tool-call card, and colored diff renderers
//! styled with `ResolvedTheme` tokens (zero clutter, clear hierarchy, width-safe).

use crate::theme::{ResolvedTheme, display_width, sanitize_osc_param, truncate_to_width};

pub const BRAILLE_SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Renders a refined, uncluttered welcome header block committed once into scrollback.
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
    let w = width.clamp(36, 92);
    let inner_w = w.saturating_sub(2);
    let mut out = String::new();

    let title = format!(" arah-agent v{version} ");
    let badge = format!(" {profile} ");
    let fill = inner_w.saturating_sub(display_width(&title) + display_width(&badge));
    out.push_str(&format!(
        "{}{}{}{}{}\n",
        theme.paint(&theme.border_sgr, "╭"),
        theme.paint(&format!("{}{}", theme.accent_sgr, theme.bold_sgr), &title),
        theme.paint(&theme.border_sgr, &"─".repeat(fill)),
        theme.paint(&theme.ok_sgr, &badge),
        theme.paint(&theme.border_sgr, "╮"),
    ));

    let row = |k: &str, v: &str, v_sgr: &str| -> String {
        let key_col = format!("  {k:<10} ");
        let budget = inner_w.saturating_sub(display_width(&key_col) + 1);
        let val = truncate_to_width(v, budget);
        let pad = inner_w.saturating_sub(display_width(&key_col) + display_width(&val));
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

    let tip = " Type / for live commands · @ for workspace files · /login to connect ";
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
                &sanitize_osc_param(line)
            )
        ));
    }
    out
}

/// Renders assistant Markdown into clean, well-hierarchized terminal output:
/// headings, fenced code blocks, bold/inline-code spans, bullet lists, and rules.
pub fn render_markdown(theme: &ResolvedTheme, md: &str, width: usize) -> String {
    let w = width.clamp(30, 120);
    let mut out = String::new();
    let mut in_code = false;
    let mut code_lang = String::new();

    for raw_line in md.lines() {
        let trimmed = raw_line.trim_start();
        if let Some(fence) = trimmed.strip_prefix("```") {
            if !in_code {
                in_code = true;
                code_lang = sanitize_osc_param(fence.trim());
                let label = if code_lang.is_empty() {
                    " code ".to_string()
                } else {
                    format!(" {code_lang} ")
                };
                let bar = "─".repeat(w.saturating_sub(display_width(&label) + 4).min(64));
                out.push_str(&format!(
                    "  {}{}{}\n",
                    theme.paint(&theme.border_sgr, "╭─"),
                    theme.paint(&theme.muted_sgr, &label),
                    theme.paint(&theme.border_sgr, &bar)
                ));
            } else {
                in_code = false;
                code_lang.clear();
                let bar = "─".repeat(w.saturating_sub(4).min(68));
                out.push_str(&format!(
                    "  {}\n",
                    theme.paint(&theme.border_sgr, &format!("╰{bar}"))
                ));
            }
            continue;
        }

        if in_code {
            let safe = sanitize_osc_param(raw_line);
            out.push_str(&format!(
                "  {} {}{}{}\n",
                theme.paint(&theme.border_sgr, "│"),
                theme.code_bg_sgr,
                theme.paint(&theme.fg_sgr, &safe),
                theme.reset_sgr
            ));
            continue;
        }

        // Headings
        if let Some(h) = trimmed.strip_prefix("### ") {
            out.push_str(&format!(
                "{}\n",
                theme.paint(
                    &format!("{}{}", theme.accent_sgr, theme.bold_sgr),
                    &sanitize_osc_param(h)
                )
            ));
            continue;
        }
        if let Some(h) = trimmed.strip_prefix("## ") {
            out.push_str(&format!(
                "\n{}\n",
                theme.paint(
                    &format!("{}{}", theme.accent_sgr, theme.bold_sgr),
                    &sanitize_osc_param(h)
                )
            ));
            continue;
        }
        if let Some(h) = trimmed.strip_prefix("# ") {
            let clean = sanitize_osc_param(h);
            out.push_str(&format!(
                "\n{}\n{}\n",
                theme.paint(&format!("{}{}", theme.fg_sgr, theme.bold_sgr), &clean),
                theme.paint(
                    &theme.border_sgr,
                    &"─".repeat(display_width(&clean).clamp(8, w.min(72)))
                )
            ));
            continue;
        }

        // Horizontal rule
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            out.push_str(&format!(
                "{}\n",
                theme.paint(&theme.border_sgr, &"─".repeat(w.min(68)))
            ));
            continue;
        }

        // Blockquote
        if let Some(q) = trimmed.strip_prefix("> ") {
            out.push_str(&format!(
                "  {} {}\n",
                theme.paint(&theme.border_sgr, "│"),
                theme.paint(
                    &format!("{}{}", theme.muted_sgr, theme.italic_sgr),
                    &sanitize_osc_param(q)
                )
            ));
            continue;
        }

        // Bullet list
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let indent_len = raw_line.len() - trimmed.len();
            let indent = " ".repeat(indent_len);
            out.push_str(&format!(
                "{indent}{} {}\n",
                theme.paint(&theme.accent_sgr, "•"),
                render_inline_spans(theme, rest)
            ));
            continue;
        }

        out.push_str(&format!("{}\n", render_inline_spans(theme, raw_line)));
    }

    if in_code {
        let bar = "─".repeat(w.saturating_sub(4).min(68));
        out.push_str(&format!(
            "  {}\n",
            theme.paint(&theme.border_sgr, &format!("╰{bar}"))
        ));
    }
    out
}

fn render_inline_spans(theme: &ResolvedTheme, line: &str) -> String {
    let safe = sanitize_osc_param(line);
    let chars: Vec<char> = safe.chars().collect();
    let mut out = String::with_capacity(safe.len() + 32);
    let mut i = 0;
    while i < chars.len() {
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
        // Bold **text**
        if i + 1 < chars.len()
            && chars[i] == '*'
            && chars[i + 1] == '*'
            && let Some(end_rel) = chars[i + 2..].windows(2).position(|w| w == ['*', '*'])
        {
            let bold_txt: String = chars[i + 2..i + 2 + end_rel].iter().collect();
            out.push_str(&format!(
                "{}{}{}{}",
                theme.bold_sgr, theme.fg_sgr, bold_txt, theme.reset_sgr
            ));
            i += end_rel + 4;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Renders a compact, informative tool execution card (modeled on `prime-agent` / `oh-my-pi`).
pub fn render_tool_card(
    theme: &ResolvedTheme,
    tool_name: &str,
    ok: bool,
    blocked_by: Option<&str>,
    elapsed_ms: u64,
    summary: &str,
    width: usize,
) -> String {
    let w = width.clamp(30, 100);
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
            &sanitize_osc_param(tool_name)
        ),
        theme.paint(&theme.dim_sgr, &format!("· {status_txt}"))
    );
    if summary.trim().is_empty() {
        format!("{head}\n")
    } else {
        let clean = truncate_to_width(summary.trim(), w.saturating_sub(6));
        format!(
            "{head}\n    {} {}\n",
            theme.paint(&theme.border_sgr, "╰─"),
            theme.paint(&theme.muted_sgr, &clean)
        )
    }
}

/// Renders a unified diff snippet with colored `+`/`-` gutters and line tints.
pub fn render_unified_diff(
    theme: &ResolvedTheme,
    path: &str,
    diff_text: &str,
    width: usize,
) -> String {
    let w = width.clamp(30, 110);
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
        theme.paint(&theme.fg_sgr, &sanitize_osc_param(path)),
        theme.paint(&theme.ins_sgr, &format!("+{added}")),
        theme.paint(&theme.del_sgr, &format!("-{removed}"))
    );
    for l in diff_text.lines().take(40) {
        let safe = truncate_to_width(l, w.saturating_sub(4));
        if l.starts_with('+') && !l.starts_with("+++") {
            out.push_str(&format!(
                "    {}{}{}{}\n",
                theme.ins_bg_sgr, theme.ins_sgr, safe, theme.reset_sgr
            ));
        } else if l.starts_with('-') && !l.starts_with("---") {
            out.push_str(&format!(
                "    {}{}{}{}\n",
                theme.del_bg_sgr, theme.del_sgr, safe, theme.reset_sgr
            ));
        } else if l.starts_with("@@") {
            out.push_str(&format!("    {}\n", theme.paint(&theme.accent_sgr, &safe)));
        } else {
            out.push_str(&format!("    {}\n", theme.paint(&theme.muted_sgr, &safe)));
        }
    }
    out
}
