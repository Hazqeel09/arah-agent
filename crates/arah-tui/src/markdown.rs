//! Clean terminal Markdown, GFM tables, zero-dep syntax-colored code blocks,
//! OSC 8 links, welcome header, tool-call cards, and colored unified diff renderers
//! styled with `ResolvedTheme` tokens (preserving tab indentation & narrow-width safety).

use crate::autocomplete::is_currency_amount_query;
use crate::theme::{
    ResolvedTheme, display_width, next_display_cluster, osc8_hyperlink, sanitize_display_text,
    style_wrapping_resets, truncate_ansi_to_width, truncate_ansi_with_ellipsis, truncate_to_width,
    visible_width,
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
                    "… +{} more lines (Ctrl+O to inspect)",
                    clean_lines.len() - max_lines
                )
            )
        ));
    } else {
        out.push_str(&format!("  {}\n", theme.paint(&theme.border_sgr, "╰────")));
    }
    out
}

/// Renders a quiet single-line per-turn thinking summary
/// (`  ◇ thought (N lines · Ctrl+O to inspect)`), clamped cleanly to `width`.
pub fn render_thinking_summary_line(
    theme: &ResolvedTheme,
    line_count: usize,
    width: usize,
) -> String {
    if width == 0 || line_count == 0 {
        return String::new();
    }
    let unit = if line_count == 1 { "line" } else { "lines" };
    let styled = format!(
        "  {} {}",
        theme.paint(&theme.dim_sgr, "◇"),
        theme.paint(
            &format!("{}{}", theme.dim_sgr, theme.italic_sgr),
            &format!("thought ({line_count} {unit} · Ctrl+O to inspect)"),
        ),
    );
    format!("{}\n", truncate_ansi_with_ellipsis(&styled, width))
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

/// Optional metadata attached to a rendered user prompt card.
#[derive(Debug, Clone, Default)]
pub struct UserMessageMeta<'a> {
    pub turn_number: Option<usize>,
    pub timestamp: Option<&'a str>,
    pub badge: Option<&'a str>, // e.g. "steered", "queued", "@2 files"
    pub emit_osc133: bool,
}

/// Renders a committed user prompt block with clean visual distinction.
pub fn render_user_message(theme: &ResolvedTheme, prompt: &str) -> String {
    render_user_message_card(theme, prompt, 80, &UserMessageMeta::default())
}

fn user_message_body_width(width: usize) -> usize {
    width
        .saturating_sub(4)
        .max(10)
        .min(width.saturating_sub(2).max(1))
}

/// Returns `true` iff `render_user_message_card` at `width` will fold `prompt`
/// (more than 12 soft-wrapped visual lines). Uses the exact same `body_w` and
/// `soft_wrap_text` calculation as `render_user_message_card`.
pub fn user_message_will_fold(prompt: &str, width: usize) -> bool {
    if width == 0 {
        return false;
    }
    let body_w = user_message_body_width(width);
    soft_wrap_text(prompt, body_w).len() > 12
}

/// Renders a user prompt as a full-width tinted band (TrueColor / 256-color) or borderless
/// hairline block (`NO_COLOR` / 16-color fallback), with zero vertical side borders (`│`) so
/// mouse drag-select copies pure prompt text cleanly.
pub fn render_user_message_card(
    theme: &ResolvedTheme,
    prompt: &str,
    width: usize,
    meta: &UserMessageMeta<'_>,
) -> String {
    if width == 0 {
        return String::new();
    }
    let w = width;
    let body_w = user_message_body_width(w);
    let wrapped = soft_wrap_text(prompt, body_w);
    let folded = wrapped.len() > 12;
    let visible_count = if folded { 10 } else { wrapped.len() };

    let left_label = match meta.turn_number {
        Some(n) => format!("❯ You #{n}"),
        None => "❯ You".to_string(),
    };
    let clean_ts = meta
        .timestamp
        .map(sanitize_display_text)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let clean_badge = meta
        .badge
        .map(sanitize_display_text)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut out = String::new();
    if !theme.user_bg_sgr.is_empty() {
        let mut right_parts = Vec::new();
        if let Some(ts) = &clean_ts {
            right_parts.push(ts.clone());
        }
        if let Some(badge) = &clean_badge {
            right_parts.push(format!("[{badge}]"));
        }
        let right_plain = right_parts.join(" ");

        let header_inner = if w < 6 {
            let left_fit = truncate_to_width(&left_label, w);
            theme.paint(
                &format!("{}{}", theme.accent_sgr, theme.bold_sgr),
                &left_fit,
            )
        } else {
            let inner_w = w.saturating_sub(4);
            let left_fit = truncate_to_width(&left_label, inner_w);
            let lw = display_width(&left_fit);
            let left_styled = theme.paint(
                &format!("{}{}", theme.accent_sgr, theme.bold_sgr),
                &left_fit,
            );
            let right_budget = inner_w.saturating_sub(lw + 1);
            if !right_plain.is_empty() && right_budget >= 4 {
                let right_fit = truncate_to_width(&right_plain, right_budget);
                let rw = display_width(&right_fit);
                let gap = inner_w.saturating_sub(lw + rw);
                format!(
                    "  {left_styled}{}{}  ",
                    " ".repeat(gap),
                    theme.dim(&right_fit),
                )
            } else {
                format!("  {left_styled}")
            }
        };
        out.push_str(&theme.fill_bg_line(&theme.user_bg_sgr, &header_inner, w));
        out.push('\n');

        let left_inset = if w >= 4 { "  " } else { "" };
        for (idx, line) in wrapped.iter().take(visible_count).enumerate() {
            let highlighted = highlight_user_prompt_line(theme, line);
            let row =
                theme.fill_bg_line(&theme.user_bg_sgr, &format!("{left_inset}{highlighted}"), w);
            if idx == 0 && meta.emit_osc133 {
                out.push_str(&format!(
                    "\x1b]133;A\x07\x1b]133;B\x07{row}\x1b]133;C\x07\x1b]133;D;0\x07\n"
                ));
            } else {
                out.push_str(&row);
                out.push('\n');
            }
        }

        if folded {
            let hidden = wrapped.len() - 10;
            let note = truncate_to_width(
                &format!("... +{hidden} more lines (Ctrl+O to inspect full prompt)"),
                body_w,
            );
            let row = theme.fill_bg_line(
                &theme.user_bg_sgr,
                &format!("{left_inset}{}", theme.muted(&note)),
                w,
            );
            out.push_str(&row);
            out.push('\n');
        }

        out.push_str(&theme.fill_bg_line(&theme.user_bg_sgr, "", w));
        out.push('\n');
    } else {
        // NO_COLOR / 16-color hairline fallback (still zero side borders)
        let mut header_meta = left_label;
        if let Some(ts) = &clean_ts {
            header_meta.push_str(&format!(" · {ts}"));
        }
        if let Some(badge) = &clean_badge {
            header_meta.push_str(&format!(" [{badge}]"));
        }
        let top_rule = if w <= 4 {
            "─".repeat(w)
        } else {
            let fit = truncate_to_width(&header_meta, w.saturating_sub(4));
            let rem = w.saturating_sub(3 + display_width(&fit) + 1);
            format!("── {fit} {}", "─".repeat(rem))
        };
        out.push_str(&top_rule);
        out.push('\n');

        let left_inset = if w >= 4 { "  " } else { "" };
        let plain_body_w = w.saturating_sub(left_inset.len()).max(1);
        for (idx, line) in wrapped.iter().take(visible_count).enumerate() {
            let row = format!("{left_inset}{}", truncate_to_width(line, plain_body_w));
            if idx == 0 && meta.emit_osc133 {
                out.push_str(&format!(
                    "\x1b]133;A\x07\x1b]133;B\x07{row}\x1b]133;C\x07\x1b]133;D;0\x07\n"
                ));
            } else {
                out.push_str(&row);
                out.push('\n');
            }
        }

        if folded {
            let hidden = wrapped.len() - 10;
            let note = truncate_to_width(
                &format!("... +{hidden} more lines (Ctrl+O to inspect full prompt)"),
                plain_body_w,
            );
            out.push_str(&format!("{left_inset}{note}\n"));
        }

        out.push_str(&"─".repeat(w));
        out.push('\n');
    }

    out
}

/// Word-boundary & Unicode-width-aware soft wrapper for a single line.
/// Guarantees every returned visual line has `display_width <= max_width.max(1)`.
pub(crate) fn soft_wrap_line(raw: &str, max_width: usize) -> Vec<String> {
    let clean = sanitize_display_text(raw);
    let max_w = max_width.max(1);
    if clean.is_empty() || display_width(&clean) <= max_w {
        return vec![clean];
    }

    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;

    let mut chars = clean.char_indices().peekable();
    while let Some(&(start, ch)) = chars.peek() {
        if ch == ' ' {
            let mut end = start;
            while let Some(&(i, c)) = chars.peek() {
                if c != ' ' {
                    break;
                }
                end = i + c.len_utf8();
                chars.next();
            }
            let spaces = &clean[start..end];
            let sw = spaces.len();
            if cur.is_empty() {
                if lines.is_empty() && sw < max_w {
                    cur.push_str(spaces);
                    cur_w += sw;
                }
            } else if cur_w + sw <= max_w {
                cur.push_str(spaces);
                cur_w += sw;
            } else {
                lines.push(cur.trim_end().to_string());
                cur.clear();
                cur_w = 0;
            }
            continue;
        }

        let mut end = start;
        while let Some(&(i, c)) = chars.peek() {
            if c == ' ' {
                break;
            }
            end = i + c.len_utf8();
            chars.next();
        }
        let word = &clean[start..end];
        let word_w = display_width(word);

        if cur_w + word_w <= max_w {
            cur.push_str(word);
            cur_w += word_w;
        } else if word_w <= max_w {
            let flushed = cur.trim_end().to_string();
            if !flushed.is_empty() || !lines.is_empty() {
                lines.push(flushed);
            }
            cur.clear();
            cur.push_str(word);
            cur_w = word_w;
        } else {
            if !cur.trim().is_empty() {
                lines.push(cur.trim_end().to_string());
            }
            cur.clear();
            cur_w = 0;
            let mut rest = word;
            while !rest.is_empty() {
                let cluster = next_display_cluster(rest);
                let cw = display_width(cluster);
                if cur_w + cw > max_w && !cur.is_empty() {
                    lines.push(cur);
                    cur = String::new();
                    cur_w = 0;
                }
                cur.push_str(cluster);
                cur_w += cw;
                rest = &rest[cluster.len()..];
            }
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur.trim_end().to_string());
    }
    lines
}

fn soft_wrap_text(text: &str, max_width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    for line in text.lines() {
        out.extend(soft_wrap_line(line, max_width));
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn highlight_user_prompt_line(theme: &ResolvedTheme, line: &str) -> String {
    if theme.is_plain() || line.is_empty() {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len() + 32);
    let mut fg_active = false;
    let mut chars = line.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch.is_whitespace() {
            out.push(ch);
            continue;
        }
        if ch == '[' && line[idx..].starts_with("[paste #") {
            let mut end = line.len();
            for (ci, cc) in chars.by_ref() {
                if cc == ']' {
                    end = ci + cc.len_utf8();
                    break;
                }
            }
            let tok = &line[idx..end];
            out.push_str(&format!(
                "{}{}{tok}{}",
                theme.accent_sgr, theme.bold_sgr, theme.reset_sgr
            ));
            fg_active = false;
            continue;
        }
        let mut end = idx + ch.len_utf8();
        while let Some(&(ni, nc)) = chars.peek() {
            if nc.is_whitespace() {
                break;
            }
            end = ni + nc.len_utf8();
            chars.next();
        }
        let tok = &line[idx..end];
        let trimmed_start = tok.trim_start_matches(['(', '[', '{', '"', '\'']);
        let lead_len = tok.len() - trimmed_start.len();
        let core = trimmed_start
            .trim_end_matches([')', ']', '}', ',', '.', ';', ':', '!', '?', '"', '\'']);
        let trail_start = lead_len + core.len();
        let lead = &tok[..lead_len];
        let trail = &tok[trail_start..];

        let is_file = core.strip_prefix('@').is_some_and(|rel| {
            !rel.is_empty() && !rel.contains('@') && !rel.starts_with('/') && !rel.contains("..")
        });
        let is_skill_or_anchor = core
            .strip_prefix('$')
            .is_some_and(|q| !q.is_empty() && !is_currency_amount_query(q))
            || core
                .strip_prefix('#')
                .is_some_and(|q| !q.is_empty() && !q.chars().all(|c| c.is_ascii_digit()));

        if is_file || is_skill_or_anchor {
            if !lead.is_empty() {
                if !fg_active {
                    out.push_str(&theme.fg_sgr);
                }
                out.push_str(lead);
            }
            let color = if is_file {
                &theme.ok_sgr
            } else {
                &theme.warn_sgr
            };
            out.push_str(&format!("{color}{core}{}", theme.reset_sgr));
            fg_active = false;
            if !trail.is_empty() {
                out.push_str(&theme.fg_sgr);
                out.push_str(trail);
                fg_active = true;
            }
        } else {
            if !fg_active {
                out.push_str(&theme.fg_sgr);
                fg_active = true;
            }
            out.push_str(tok);
        }
    }
    out
}

/// Renders assistant Markdown into clean terminal output:
/// headings (`#`–`####`), GFM box-drawn tables, syntax-colored fenced code blocks,
/// recursive inline formatting (`**bold**`, `*italic*`, `` `code` ``, `~~strike~~`, `[link](url)` OSC 8),
/// task checkboxes, bullet & numbered lists, blockquotes, and rules.
pub fn render_markdown(theme: &ResolvedTheme, md: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let w = width.clamp(1, 120);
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
                let raw_label = if code_lang.is_empty() {
                    " code ".to_string()
                } else {
                    format!(" {code_lang} ")
                };
                let label = truncate_to_width(&raw_label, w.saturating_sub(4));
                let bar = "─".repeat(w.saturating_sub(display_width(&label) + 4).min(72));
                let hdr = format!(
                    "  {}{}{}",
                    theme.paint(&theme.border_sgr, "╭─"),
                    theme.paint(&theme.muted_sgr, &label),
                    theme.paint(&theme.border_sgr, &bar)
                );
                out.push_str(&truncate_ansi_to_width(&hdr, w));
                out.push('\n');
            } else {
                in_code = false;
                code_lang.clear();
                let bar = "─".repeat(w.saturating_sub(4).min(76));
                let ftr = format!("  {}", theme.paint(&theme.border_sgr, &format!("╰{bar}")));
                out.push_str(&truncate_ansi_to_width(&ftr, w));
                out.push('\n');
            }
            i += 1;
            continue;
        }

        if in_code {
            let safe = sanitize_display_text(raw_line);
            let inner_code_w = w.saturating_sub(6).clamp(1, 86);
            if display_width(&safe) <= inner_code_w {
                let colored = highlight_code_line(theme, &code_lang, &safe);
                let pad = inner_code_w.saturating_sub(display_width(&safe));
                let row = format!(
                    "  {} {}{colored}{}{}",
                    theme.paint(&theme.border_sgr, "│"),
                    theme.code_bg_sgr,
                    " ".repeat(pad),
                    theme.reset_sgr
                );
                out.push_str(&truncate_ansi_to_width(&row, w));
                out.push('\n');
            } else {
                // Strictly wrap long code lines inside the `│` gutter so borders never tear!
                let mut cur = String::new();
                let mut cur_w = 0usize;
                for ch in safe.chars() {
                    let cw = display_width(&ch.to_string());
                    if cur_w + cw > inner_code_w && !cur.is_empty() {
                        let colored = highlight_code_line(theme, &code_lang, &cur);
                        let pad = inner_code_w.saturating_sub(cur_w);
                        let row = format!(
                            "  {} {}{colored}{}{}",
                            theme.paint(&theme.border_sgr, "│"),
                            theme.code_bg_sgr,
                            " ".repeat(pad),
                            theme.reset_sgr
                        );
                        out.push_str(&truncate_ansi_to_width(&row, w));
                        out.push('\n');
                        cur.clear();
                        cur_w = 0;
                    }
                    cur.push(ch);
                    cur_w += cw;
                }
                if !cur.is_empty() {
                    let colored = highlight_code_line(theme, &code_lang, &cur);
                    let pad = inner_code_w.saturating_sub(cur_w);
                    let row = format!(
                        "  {} {}{colored}{}{}",
                        theme.paint(&theme.border_sgr, "│"),
                        theme.code_bg_sgr,
                        " ".repeat(pad),
                        theme.reset_sgr
                    );
                    out.push_str(&truncate_ansi_to_width(&row, w));
                    out.push('\n');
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
            let alignments = parse_table_alignments(raw_lines[i + 1]);
            let mut table_rows = Vec::new();
            table_rows.push(parse_table_cells(raw_line));
            i += 2; // skip separator
            while i < raw_lines.len() {
                let row_t = raw_lines[i].trim_start();
                if row_t.is_empty()
                    || row_t.starts_with("```")
                    || row_t.starts_with('#')
                    || row_t.starts_with('>')
                    || !row_t.contains('|')
                {
                    break;
                }
                table_rows.push(parse_table_cells(raw_lines[i]));
                i += 1;
            }
            out.push_str(&render_gfm_table(theme, &table_rows, &alignments, w));
            continue;
        }

        // Headings (`#` .. `######`) with inline spans preserved
        if let Some(h) = trimmed
            .strip_prefix("###### ")
            .or_else(|| trimmed.strip_prefix("##### "))
            .or_else(|| trimmed.strip_prefix("#### "))
            .or_else(|| trimmed.strip_prefix("### "))
        {
            let heading_sgr = format!("{}{}", theme.accent_sgr, theme.bold_sgr);
            out.push_str(&format!(
                "{}\n",
                style_wrapping_resets(
                    &heading_sgr,
                    &render_inline_spans(theme, h),
                    &theme.reset_sgr
                )
            ));
            i += 1;
            continue;
        }
        if let Some(h) = trimmed.strip_prefix("## ") {
            let heading_sgr = format!("{}{}", theme.accent_sgr, theme.bold_sgr);
            out.push_str(&format!(
                "\n{}\n",
                style_wrapping_resets(
                    &heading_sgr,
                    &render_inline_spans(theme, h),
                    &theme.reset_sgr
                )
            ));
            i += 1;
            continue;
        }
        if let Some(h) = trimmed.strip_prefix("# ") {
            let clean = sanitize_display_text(h);
            let heading_sgr = format!("{}{}", theme.fg_sgr, theme.bold_sgr);
            let rule_max = w.min(72);
            let rule_min = 8.min(rule_max);
            out.push_str(&format!(
                "\n{}\n{}\n",
                style_wrapping_resets(
                    &heading_sgr,
                    &render_inline_spans(theme, h),
                    &theme.reset_sgr
                ),
                theme.paint(
                    &theme.border_sgr,
                    &"─".repeat(display_width(&clean).clamp(rule_min, rule_max))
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
            let quote_sgr = format!("{}{}", theme.muted_sgr, theme.italic_sgr);
            out.push_str(&format!(
                "  {} {}\n",
                theme.paint(&theme.border_sgr, "│"),
                style_wrapping_resets(&quote_sgr, &render_inline_spans(theme, q), &theme.reset_sgr)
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
        let ftr = format!("  {}", theme.paint(&theme.border_sgr, &format!("╰{bar}")));
        out.push_str(&truncate_ansi_to_width(&ftr, w));
        out.push('\n');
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableAlign {
    Left,
    Center,
    Right,
}

fn is_separator_cell(cell: &str) -> bool {
    let s = cell.trim();
    let inner = s.strip_prefix(':').unwrap_or(s);
    let inner = inner.strip_suffix(':').unwrap_or(inner);
    !inner.is_empty() && inner.bytes().all(|b| b == b'-')
}

fn is_table_separator_row(line: &str) -> bool {
    let t = line.trim();
    if !t.contains('-') || !t.contains('|') {
        return false;
    }
    let cells = parse_table_cells(t);
    !cells.is_empty() && cells.iter().map(String::as_str).all(is_separator_cell)
}

fn parse_table_alignments(line: &str) -> Vec<TableAlign> {
    parse_table_cells(line)
        .into_iter()
        .map(|cell| {
            let s = cell.trim();
            match (s.starts_with(':'), s.ends_with(':')) {
                (true, true) => TableAlign::Center,
                (false, true) => TableAlign::Right,
                _ => TableAlign::Left,
            }
        })
        .collect()
}

fn parse_table_cells(line: &str) -> Vec<String> {
    let s = line.trim();
    if s.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = s.chars().collect();
    let started_with_pipe = chars[0] == '|';
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut i = 0usize;
    let mut code_ticks = 0usize;
    let mut last_was_split = false;

    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() {
            let next = chars[i + 1];
            if next == '|' {
                cur.push('|');
                i += 2;
                last_was_split = false;
                continue;
            }
            if code_ticks == 0 && (next == '\\' || next == '`') {
                cur.push('\\');
                cur.push(next);
                i += 2;
                last_was_split = false;
                continue;
            }
        }
        if ch == '`' {
            let mut run = 0usize;
            while i + run < chars.len() && chars[i + run] == '`' {
                run += 1;
            }
            if code_ticks == 0 {
                let mut j = i + run;
                let mut has_close = false;
                while j < chars.len() {
                    if chars[j] == '`' {
                        let mut close_run = 0usize;
                        while j + close_run < chars.len() && chars[j + close_run] == '`' {
                            close_run += 1;
                        }
                        if close_run == run {
                            has_close = true;
                            break;
                        }
                        j += close_run;
                    } else {
                        j += 1;
                    }
                }
                if has_close {
                    code_ticks = run;
                }
            } else if run == code_ticks {
                code_ticks = 0;
            }
            for _ in 0..run {
                cur.push('`');
            }
            i += run;
            last_was_split = false;
            continue;
        }
        if ch == '|' && code_ticks == 0 {
            cells.push(sanitize_display_text(cur.trim()));
            cur.clear();
            i += 1;
            last_was_split = true;
            continue;
        }
        cur.push(ch);
        i += 1;
        last_was_split = false;
    }

    if !last_was_split {
        cells.push(sanitize_display_text(cur.trim()));
    }
    if started_with_pipe && !cells.is_empty() {
        cells.remove(0);
    }
    cells
}

fn render_gfm_table(
    theme: &ResolvedTheme,
    rows: &[Vec<String>],
    alignments: &[TableAlign],
    width: usize,
) -> String {
    if rows.is_empty() || width == 0 {
        return String::new();
    }
    let col_count = rows.iter().map(Vec::len).max().unwrap_or(0);
    if col_count == 0 {
        return String::new();
    }

    let header_prefix = format!("{}{}", theme.accent_sgr, theme.bold_sgr);
    let rendered_rows: Vec<Vec<String>> = rows
        .iter()
        .enumerate()
        .map(|(r_idx, row)| {
            (0..col_count)
                .map(|c| {
                    let raw = row.get(c).map_or("", String::as_str);
                    let inline = render_inline_spans(theme, raw);
                    if r_idx == 0 {
                        style_wrapping_resets(&header_prefix, &inline, &theme.reset_sgr)
                    } else {
                        inline
                    }
                })
                .collect()
        })
        .collect();

    // Box chrome: 2-space indent + leading `│` + (` ` + cell + ` ` + `│`) per column
    let chrome = 2 + col_count * 3 + 1;
    if width < chrome + col_count {
        // Ultra-narrow terminal fallback: render clean non-box list strictly within `width`
        let mut out = String::new();
        if rendered_rows.len() == 1 {
            for cell in &rendered_rows[0] {
                let line = format!("  {} {cell}", theme.paint(&theme.accent_sgr, "•"));
                out.push_str(&truncate_ansi_with_ellipsis(&line, width));
                out.push('\n');
            }
        } else {
            let headers = &rendered_rows[0];
            for row in &rendered_rows[1..] {
                for (c, cell) in row.iter().enumerate() {
                    let hdr = headers.get(c).map_or("", String::as_str);
                    let prefix = if c == 0 {
                        format!("  {} ", theme.paint(&theme.accent_sgr, "•"))
                    } else {
                        "    ".to_string()
                    };
                    let line = if hdr.is_empty() {
                        format!("{prefix}{cell}")
                    } else {
                        format!("{prefix}{hdr}: {cell}")
                    };
                    out.push_str(&truncate_ansi_with_ellipsis(&line, width));
                    out.push('\n');
                }
            }
        }
        return out;
    }

    let mut widths = vec![1usize; col_count];
    for r in &rendered_rows {
        for (c, cell) in r.iter().enumerate() {
            widths[c] = widths[c].max(visible_width(cell));
        }
    }

    // Proportionally shrink columns when `chrome + widths.sum() > width`, enforcing exact fit
    let max_cells_w = width - chrome;
    let total_w: usize = widths.iter().sum();
    if total_w > max_cells_w {
        let natural = widths.clone();
        let floor = (max_cells_w / col_count).clamp(1, 3);
        for (cw, &nat) in widths.iter_mut().zip(natural.iter()) {
            let lo = floor.min(nat);
            *cw = ((nat * max_cells_w) / total_w).clamp(lo, nat);
        }
        while widths.iter().sum::<usize>() > max_cells_w {
            let Some((max_idx, _)) = widths
                .iter()
                .enumerate()
                .filter(|&(_, &cw)| cw > 1)
                .max_by_key(|&(_, &cw)| cw)
            else {
                break;
            };
            widths[max_idx] -= 1;
        }
        while widths.iter().sum::<usize>() < max_cells_w {
            let Some((best_idx, _)) = widths
                .iter()
                .zip(natural.iter())
                .enumerate()
                .filter(|&(_, (&cw, &nat))| cw < nat)
                .max_by_key(|&(_, (&cw, &nat))| nat - cw)
            else {
                break;
            };
            widths[best_idx] += 1;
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
    for (r_idx, row) in rendered_rows.iter().enumerate() {
        out.push_str("  ");
        out.push_str(&theme.paint(&theme.border_sgr, "│"));
        for (c, &col_w) in widths.iter().enumerate() {
            let rendered = row.get(c).map_or("", String::as_str);
            let clipped = truncate_ansi_with_ellipsis(rendered, col_w);
            let pad = col_w.saturating_sub(visible_width(&clipped));
            let align = alignments.get(c).copied().unwrap_or(TableAlign::Left);
            let (left_pad, right_pad) = match align {
                TableAlign::Left => (0, pad),
                TableAlign::Right => (pad, 0),
                TableAlign::Center => (pad / 2, pad - pad / 2),
            };
            out.push(' ');
            if left_pad > 0 {
                out.push_str(&" ".repeat(left_pad));
            }
            out.push_str(&clipped);
            if right_pad > 0 {
                out.push_str(&" ".repeat(right_pad));
            }
            out.push(' ');
            out.push_str(&theme.paint(&theme.border_sgr, "│"));
        }
        out.push('\n');
        if r_idx == 0 && rendered_rows.len() > 1 {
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
            let bold_sgr = format!("{}{}", theme.bold_sgr, theme.fg_sgr);
            out.push_str(&style_wrapping_resets(
                &bold_sgr,
                &rendered_inner,
                &theme.reset_sgr,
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
                    out.push_str(&style_wrapping_resets(
                        &theme.italic_sgr,
                        &rendered_inner,
                        &theme.reset_sgr,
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
    let dur = format_duration_compact(elapsed_ms);
    let (glyph, status_sgr, status_txt) = if let Some(guard) = blocked_by {
        ("⊘", &theme.warn_sgr, format!("blocked by {guard}"))
    } else if ok {
        ("✓", &theme.ok_sgr, dur)
    } else {
        ("✗", &theme.error_sgr, format!("failed · {dur}"))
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

/// Structured input for density-aware compressed tool cards (`Compact` / `Details` / `Expanded`).
#[derive(Debug, Clone)]
pub struct ToolCardData<'a> {
    pub name: &'a str,
    pub ok: bool,
    pub elapsed_ms: u64,
    pub args_preview: Option<&'a str>,
    pub output_text: Option<&'a str>,
    pub total_lines: usize,
    pub diff: Option<&'a str>,
    pub detail: DetailLevel,
}

/// Formats a millisecond duration into a compact human-readable string:
/// `< 1s` -> `Xms`, `< 60s` -> `X.Ys`, `< 1h` -> `Xm Ys`, `>= 1h` -> `Xh Ym`.
pub fn format_duration_compact(elapsed_ms: u64) -> String {
    if elapsed_ms >= 3_600_000 {
        let total_secs = elapsed_ms / 1_000;
        let hours = total_secs / 3_600;
        let mins = (total_secs % 3_600) / 60;
        format!("{hours}h {mins}m")
    } else if elapsed_ms >= 60_000 {
        let total_secs = elapsed_ms / 1_000;
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        format!("{mins}m {secs}s")
    } else if elapsed_ms >= 1_000 {
        format!("{:.1}s", elapsed_ms as f64 / 1_000.0)
    } else {
        format!("{elapsed_ms}ms")
    }
}

fn extract_diff_path(diff_text: &str) -> Option<String> {
    for line in diff_text.lines() {
        if let Some(rest) = line.strip_prefix("+++ ") {
            let trimmed = rest.trim();
            if trimmed != "/dev/null" && !trimmed.is_empty() {
                let clean = trimmed.strip_prefix("b/").unwrap_or(trimmed);
                return Some(sanitize_display_text(clean));
            }
        }
    }
    None
}

/// Renders a density-compressed tool card whose 1-line header NEVER shifts across
/// `Compact`, `Details`, and `Expanded` detail tiers, pairing with the `Ctrl+O` output inspector.
pub fn render_tool_card_compressed(
    theme: &ResolvedTheme,
    data: &ToolCardData<'_>,
    width: usize,
) -> String {
    if width == 0 {
        return String::new();
    }
    let w = width;
    let glyph = if data.ok { "✓" } else { "✗" };
    let glyph_sgr = if data.ok {
        &theme.ok_sgr
    } else {
        &theme.error_sgr
    };
    let clean_name = sanitize_display_text(data.name.trim());
    let dur = format_duration_compact(data.elapsed_ms);
    let clean_args = data
        .args_preview
        .map(sanitize_display_text)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let lines_tag = match data.total_lines {
        0 => None,
        1 => Some("↓ 1 line".to_string()),
        n => Some(format!("↓ {n} lines")),
    };

    // Build fixed 1-line header (purely independent of `data.detail` so it never shifts)
    let name_budget = w.saturating_sub(4).max(1);
    let name_fit = truncate_to_width(&clean_name, name_budget);
    let mut header = format!(
        "  {} {}",
        theme.paint(glyph_sgr, glyph),
        theme.paint(&format!("{}{}", theme.fg_sgr, theme.bold_sgr), &name_fit)
    );
    let mut rem = w.saturating_sub(4 + display_width(&name_fit));

    let tail_plain = match &lines_tag {
        Some(lt) => format!(" · {dur} · {lt}"),
        None => format!(" · {dur}"),
    };
    let tail_w = display_width(&tail_plain);

    if let Some(args) = &clean_args {
        let args_budget = rem.saturating_sub(tail_w + 3);
        if args_budget >= 4 {
            let args_fit = truncate_to_width(args, args_budget);
            let seg = format!(" · {args_fit}");
            let seg_w = display_width(&seg);
            header.push_str(&theme.paint(&theme.muted_sgr, &seg));
            rem = rem.saturating_sub(seg_w);
        }
    }
    if rem >= 4 {
        let tail_fit = truncate_to_width(&tail_plain, rem);
        header.push_str(&theme.paint(&theme.dim_sgr, &tail_fit));
    }

    let mut out = String::new();
    out.push_str(&truncate_ansi_to_width(&header, w));
    out.push('\n');

    let name_l = data.name.trim().to_ascii_lowercase();
    let is_shell = matches!(
        name_l.as_str(),
        "shell_run" | "bash" | "python_repl" | "sh" | "exec"
    );
    let body_w = w.saturating_sub(4).max(1);
    let hint_w = w.saturating_sub(2).max(1);

    if let Some(diff_text) = data.diff.filter(|d| !d.trim().is_empty()) {
        let mut added = 0usize;
        let mut removed = 0usize;
        for l in diff_text.lines() {
            if l.starts_with('+') && !l.starts_with("+++") {
                added += 1;
            } else if l.starts_with('-') && !l.starts_with("---") {
                removed += 1;
            }
        }
        let path_raw = extract_diff_path(diff_text)
            .or_else(|| clean_args.clone())
            .unwrap_or_else(|| "file".to_string());
        let is_new_file = name_l == "write_file"
            && removed == 0
            && (diff_text.contains("--- /dev/null") || diff_text.contains("@@ -0,0 "));

        if is_new_file {
            let suffix_plain = format!(" · created (+{added} lines, Ctrl+O to inspect)");
            let suffix_w = display_width(&suffix_plain);
            let path_budget = if w >= 5 + suffix_w + 4 {
                w - 5 - suffix_w
            } else {
                w.saturating_sub(5).max(1)
            };
            let path_fit = truncate_to_width(&path_raw, path_budget);
            let summary_row = format!(
                "  {} {}{}",
                theme.paint(&theme.border_sgr, "╰─"),
                theme.paint(&theme.fg_sgr, &path_fit),
                theme.paint(&theme.ins_sgr, &suffix_plain),
            );
            out.push_str(&truncate_ansi_with_ellipsis(&summary_row, w));
            out.push('\n');

            if data.detail == DetailLevel::Expanded {
                let preview_cap = 24usize;
                let mut seen_hunk = false;
                let preview_lines: Vec<&str> = diff_text
                    .lines()
                    .filter(|l| {
                        if l.starts_with("@@") {
                            seen_hunk = true;
                            return false;
                        }
                        seen_hunk || (!l.starts_with("---") && !l.starts_with("+++"))
                    })
                    .collect();
                for l in preview_lines.iter().take(preview_cap) {
                    let content = l.strip_prefix('+').unwrap_or(l);
                    let safe = truncate_to_width(content, body_w);
                    out.push_str(&truncate_ansi_to_width(
                        &format!("    {}", theme.muted(&safe)),
                        w,
                    ));
                    out.push('\n');
                }
                if preview_lines.len() > preview_cap {
                    let extra = preview_lines.len() - preview_cap;
                    let note = truncate_to_width(
                        &format!("... +{extra} lines (Ctrl+O to inspect)"),
                        hint_w,
                    );
                    out.push_str(&truncate_ansi_to_width(
                        &format!("  {}", theme.dim(&note)),
                        w,
                    ));
                    out.push('\n');
                }
            }
        } else {
            let add_txt = format!("+{added}");
            let del_txt = format!("-{removed}");
            let stats_w = 1 + display_width(&add_txt) + 1 + display_width(&del_txt);
            let path_budget = w.saturating_sub(5 + stats_w).max(1);
            let path_fit = truncate_to_width(&path_raw, path_budget);
            let summary_row = format!(
                "  {} {} {} {}",
                theme.paint(&theme.border_sgr, "╰─"),
                theme.paint(&theme.fg_sgr, &path_fit),
                theme.paint(&theme.ins_sgr, &add_txt),
                theme.paint(&theme.del_sgr, &del_txt),
            );
            out.push_str(&truncate_ansi_to_width(&summary_row, w));
            out.push('\n');

            let hunk_cap = match data.detail {
                DetailLevel::Compact => 0,
                DetailLevel::Details => 18,
                DetailLevel::Expanded => 60,
            };
            if hunk_cap > 0 {
                let mut seen_hunk = false;
                let diff_lines: Vec<&str> = diff_text
                    .lines()
                    .filter(|l| {
                        if l.starts_with("@@") {
                            seen_hunk = true;
                            return true;
                        }
                        seen_hunk || (!l.starts_with("--- ") && !l.starts_with("+++ "))
                    })
                    .collect();
                for l in diff_lines.iter().take(hunk_cap) {
                    let safe = truncate_to_width(l, body_w);
                    if l.starts_with('+') && !l.starts_with("+++") {
                        let colored = theme.fill_bg_line(
                            &theme.ins_bg_sgr,
                            &format!("{}{safe}", theme.ins_sgr),
                            body_w,
                        );
                        out.push_str(&truncate_ansi_to_width(&format!("    {colored}"), w));
                        out.push('\n');
                    } else if l.starts_with('-') && !l.starts_with("---") {
                        let colored = theme.fill_bg_line(
                            &theme.del_bg_sgr,
                            &format!("{}{safe}", theme.del_sgr),
                            body_w,
                        );
                        out.push_str(&truncate_ansi_to_width(&format!("    {colored}"), w));
                        out.push('\n');
                    } else if l.starts_with("@@") {
                        out.push_str(&truncate_ansi_to_width(
                            &format!("    {}", theme.paint(&theme.accent_sgr, &safe)),
                            w,
                        ));
                        out.push('\n');
                    } else {
                        out.push_str(&truncate_ansi_to_width(
                            &format!("    {}", theme.paint(&theme.muted_sgr, &safe)),
                            w,
                        ));
                        out.push('\n');
                    }
                }
                if diff_lines.len() > hunk_cap {
                    let extra = diff_lines.len() - hunk_cap;
                    let note = truncate_to_width(
                        &format!("... +{extra} lines (Ctrl+O to inspect)"),
                        body_w,
                    );
                    out.push_str(&format!("    {}\n", theme.dim(&note)));
                }
            }
        }
        if !data.ok
            && let Some(err_text) = data.output_text
            && !err_text.trim().is_empty()
        {
            let err_lines: Vec<String> = err_text
                .lines()
                .map(sanitize_display_text)
                .filter(|l| !l.trim().is_empty())
                .collect();
            let err_cap = match data.detail {
                DetailLevel::Compact => 1usize,
                DetailLevel::Details => 3usize,
                DetailLevel::Expanded => 20usize,
            };
            for line in err_lines.iter().take(err_cap) {
                let safe = truncate_to_width(line, body_w);
                out.push_str(&truncate_ansi_to_width(
                    &format!("    {}", theme.error(&safe)),
                    w,
                ));
                out.push('\n');
            }
            let more_err = err_lines.len().saturating_sub(err_cap);
            if more_err > 0 {
                let note = truncate_to_width(
                    &format!("... +{more_err} more error lines (Ctrl+O to inspect)"),
                    hint_w,
                );
                out.push_str(&truncate_ansi_to_width(
                    &format!("  {}", theme.dim(&note)),
                    w,
                ));
                out.push('\n');
            }
        }
        return out;
    }

    let raw_lines: Vec<String> = data
        .output_text
        .unwrap_or("")
        .lines()
        .map(sanitize_display_text)
        .collect();
    let effective_total = data.total_lines.max(raw_lines.len());

    if is_shell {
        match data.detail {
            DetailLevel::Compact => {
                if effective_total > 0 {
                    let note = truncate_to_width(
                        &format!("(+{effective_total} lines, Ctrl+O to inspect)"),
                        body_w,
                    );
                    out.push_str(&format!("    {}\n", theme.dim(&note)));
                }
            }
            DetailLevel::Details => {
                let tail_start = raw_lines.len().saturating_sub(5);
                let shown = &raw_lines[tail_start..];
                let earlier = effective_total.saturating_sub(shown.len());
                if earlier > 0 {
                    let note = truncate_to_width(
                        &format!("... {earlier} earlier lines (Ctrl+O to inspect)"),
                        hint_w,
                    );
                    out.push_str(&format!("  {}\n", theme.dim(&note)));
                }
                for line in shown {
                    let safe = truncate_to_width(line, body_w);
                    out.push_str(&format!("    {}\n", theme.muted(&safe)));
                }
            }
            DetailLevel::Expanded => {
                let cap = 40usize;
                let tail_start = raw_lines.len().saturating_sub(cap);
                let shown = &raw_lines[tail_start..];
                let earlier = effective_total.saturating_sub(shown.len());
                if earlier > 0 {
                    let note = truncate_to_width(
                        &format!("... {earlier} earlier lines (Ctrl+O for full)"),
                        hint_w,
                    );
                    out.push_str(&format!("  {}\n", theme.dim(&note)));
                }
                for line in shown {
                    let safe = truncate_to_width(line, body_w);
                    out.push_str(&format!("    {}\n", theme.muted(&safe)));
                }
            }
        }
    } else {
        match data.detail {
            DetailLevel::Compact => {
                if effective_total > 0 {
                    let note = truncate_to_width(
                        &format!("(+{effective_total} lines, Ctrl+O to inspect)"),
                        body_w,
                    );
                    out.push_str(&format!("    {}\n", theme.dim(&note)));
                }
            }
            DetailLevel::Details => {
                let cap = 3usize;
                for line in raw_lines.iter().take(cap) {
                    let safe = truncate_to_width(line, body_w);
                    out.push_str(&format!("    {}\n", theme.muted(&safe)));
                }
                let more = effective_total.saturating_sub(raw_lines.len().min(cap));
                if more > 0 {
                    let note = truncate_to_width(
                        &format!("... +{more} more lines (Ctrl+O to inspect)"),
                        hint_w,
                    );
                    out.push_str(&format!("  {}\n", theme.dim(&note)));
                }
            }
            DetailLevel::Expanded => {
                let cap = 30usize;
                for line in raw_lines.iter().take(cap) {
                    let safe = truncate_to_width(line, body_w);
                    out.push_str(&format!("    {}\n", theme.muted(&safe)));
                }
                let more = effective_total.saturating_sub(raw_lines.len().min(cap));
                if more > 0 {
                    let note = truncate_to_width(
                        &format!("... +{more} more lines (Ctrl+O for full)"),
                        hint_w,
                    );
                    out.push_str(&format!("  {}\n", theme.dim(&note)));
                }
            }
        }
    }

    out
}

/// Renders an auto-refinement outcome card (`◆ <title>`) styled for `Compact` / `Details`
/// vs `Expanded` views without vertical side-stripes.
pub fn render_refinement_card(
    theme: &ResolvedTheme,
    title: &str,
    summary: &str,
    revision_id: Option<&str>,
    verifier_passed: bool,
    detail: DetailLevel,
    width: usize,
) -> String {
    if width == 0 {
        return String::new();
    }
    let w = width;
    let title_sgr = if verifier_passed {
        format!("{}{}", theme.accent_sgr, theme.bold_sgr)
    } else {
        format!("{}{}", theme.error_sgr, theme.bold_sgr)
    };
    let title_budget = w.saturating_sub(4).max(1);
    let clean_title = truncate_to_width(&sanitize_display_text(title.trim()), title_budget);
    let mut out = format!(
        "  {}\n",
        truncate_ansi_to_width(
            &theme.paint(&title_sgr, &format!("◆ {clean_title}")),
            w.saturating_sub(2).max(1)
        )
    );

    match detail {
        DetailLevel::Compact | DetailLevel::Details => {
            let body_w = w.saturating_sub(4).max(1);
            let wrapped = soft_wrap_text(summary, body_w);
            for line in wrapped.iter().filter(|l| !l.trim().is_empty()).take(2) {
                let safe = truncate_to_width(line, body_w);
                out.push_str(&format!("    {}\n", theme.muted(&safe)));
            }
            let hint = truncate_to_width(
                "(Ctrl+O for full diff & verifier log)",
                w.saturating_sub(2).max(1),
            );
            out.push_str(&format!("  {}\n", theme.dim(&hint)));
        }
        DetailLevel::Expanded => {
            let body_w = w.saturating_sub(5).max(1);
            let wrapped: Vec<String> = soft_wrap_text(summary, body_w)
                .into_iter()
                .filter(|l| !l.trim().is_empty())
                .collect();
            let mut printed_branch = false;
            for (idx, line) in wrapped.iter().enumerate() {
                let safe = truncate_to_width(line, body_w);
                if idx == 0 {
                    printed_branch = true;
                    out.push_str(&truncate_ansi_to_width(
                        &format!(
                            "  {} {}",
                            theme.paint(&theme.border_sgr, "╰─"),
                            theme.paint(&theme.fg_sgr, &safe)
                        ),
                        w,
                    ));
                    out.push('\n');
                } else {
                    out.push_str(&format!("     {}\n", theme.paint(&theme.fg_sgr, &safe)));
                }
            }
            let verified_label = if verifier_passed {
                "verified: pass"
            } else {
                "verified: fail"
            };
            let meta_plain = match revision_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(rev) => format!("id: {} · {verified_label}", sanitize_display_text(rev)),
                None => verified_label.to_string(),
            };
            let meta_fit = truncate_to_width(&meta_plain, body_w);
            let meta_sgr = if verifier_passed {
                &theme.ok_sgr
            } else {
                &theme.error_sgr
            };
            if printed_branch {
                out.push_str(&format!("     {}\n", theme.paint(meta_sgr, &meta_fit)));
            } else {
                out.push_str(&truncate_ansi_to_width(
                    &format!(
                        "  {} {}",
                        theme.paint(&theme.border_sgr, "╰─"),
                        theme.paint(meta_sgr, &meta_fit)
                    ),
                    w,
                ));
                out.push('\n');
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use crate::theme::{ColorCapability, ResolvedTheme, visible_width};

    use super::render_markdown;

    #[test]
    fn narrow_terminal_gfm_table_never_overflows_18_columns() {
        let dark = ResolvedTheme::resolve("dark");
        let plain = ResolvedTheme::resolve_for_capability("dark", ColorCapability::None);

        // 2-column table (box mode at width 18: chrome = 2 + 2*3 + 1 = 9, 9 + 2 = 11 <= 18)
        let two_col = "\
| KeyName | LongValueColumn |
| :--- | ---: |
| **alpha** | `code_span_value` |
| beta_row | 1234567890 |";

        // 4-column table (ultra-narrow list fallback at width 18: chrome = 2 + 4*3 + 1 = 15, 15 + 4 = 19 > 18)
        let four_col = "\
| ColA | ColB | ColC | ColD |
| --- | --- | --- | --- |
| **val1** | val2 | `val3` | val4_long |";

        for width in [18usize, 16, 12, 8] {
            for (label, md) in [("2-col", two_col), ("4-col", four_col)] {
                for theme in [&dark, &plain] {
                    let rendered = render_markdown(theme, md, width);
                    assert!(
                        !rendered.trim().is_empty(),
                        "{label} table at width {width} must render output"
                    );
                    for line in rendered.lines() {
                        let vw = visible_width(line);
                        assert!(
                            vw <= width,
                            "{label} table ({}) at width {width} overflowed with visible_width {vw}: {line:?}",
                            theme.name
                        );
                    }
                }
            }
        }

        // Heading underline at width < 8 must never panic on clamp(min, max)
        let tiny_h1 = render_markdown(&dark, "# Tiny", 6);
        assert!(tiny_h1.contains("Tiny"));
    }

    #[test]
    fn nested_inline_code_restores_outer_bold_and_italic_ansi_styling() {
        let dark = ResolvedTheme::resolve("dark");
        let plain = ResolvedTheme::resolve_for_capability("dark", ColorCapability::None);

        let rendered_bold = render_markdown(&dark, "**before `code` after**", 80);
        let bold_sgr = format!("{}{}", dark.bold_sgr, dark.fg_sgr);
        let expected_restore = format!("{}{bold_sgr} after", dark.reset_sgr);
        assert!(
            rendered_bold.contains(&expected_restore),
            "expected bold ANSI styling restored before ` after`, got: {rendered_bold:?}"
        );
        assert!(
            rendered_bold.contains(&format!("{bold_sgr}before ")),
            "expected bold ANSI styling on `before `, got: {rendered_bold:?}"
        );

        let rendered_italic = render_markdown(&dark, "*before `code` after*", 80);
        let expected_italic_restore = format!("{}{} after", dark.reset_sgr, dark.italic_sgr);
        assert!(
            rendered_italic.contains(&expected_italic_restore),
            "expected italic ANSI styling restored before ` after`, got: {rendered_italic:?}"
        );

        // Plain mode produces clean unstyled text with zero escape sequences
        let plain_bold = render_markdown(&plain, "**before `code` after**", 80);
        assert_eq!(plain_bold.trim(), "before code after");
        assert!(!plain_bold.contains('\x1b'));
    }
}
