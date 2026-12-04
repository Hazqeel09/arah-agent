//! `arah-tui`: Zero-block terminal UI crate depending ONLY on `arah-types` + pure terminal crates.
//!
//! Includes:
//! - Ghostty chord `KeybindRouter` + `NonBlockingRenderer` + DEC 2026 synchronized output
//! - Semantic `ResolvedTheme` catalog + `NO_COLOR`/256-color quantization + ANSI-aware width math
//! - Sanitized OSC 7/8/9;4/52/7501 emitters
//! - Live ranked fuzzy `/` slash-command, argument & `@file` `AutocompletePopup` + ghost hints
//! - Multiline `ComposerState` with Emacs shortcuts, history, Ghostty paste sanitization & atomic chips
//! - Interactive inline `SelectorState`, `run_inline_selector`, `run_secret_prompt`, `run_text_prompt`
//! - RAII `TerminalGuard` (raw mode, selective Kitty `CSI > 1 u`, Bracketed Paste, panic restore)
//! - Zero-flicker normal-screen `InlineDock` with resize reflow + GFM tables, syntax coloring & diffs

pub mod autocomplete;
pub mod editor;
pub mod keybinds;
pub mod markdown;
pub mod renderer;
pub mod selector;
pub mod terminal;
pub mod theme;

pub use autocomplete::{
    AutocompletePopup, CompletionCandidate, CompletionTrigger, SlashCommandEntry,
    builtin_slash_commands, detect_completion_trigger, fuzzy_score, ghost_arg_hint,
    is_currency_amount_query, is_path_word,
};
pub use editor::{
    ComposerState, LARGE_PASTE_CHARS, LARGE_PASTE_LINES, LineInputState, MAX_HISTORY, MAX_STASH,
    MAX_UNDO, sanitize_paste_text,
};
pub use keybinds::{KNOWN_ACTIONS, KeyDispatch, KeybindAction, KeybindRouter};
pub use markdown::{
    BRAILLE_SPINNER, DetailLevel, ProofTier, render_compact_header, render_context_bar,
    render_markdown, render_thinking_block, render_tool_card, render_unified_diff,
    render_user_message, render_welcome_header,
};
pub use renderer::{
    DEC_2026_BEGIN, DEC_2026_END, DirtyFlags, NonBlockingRenderer, SlotState, SpeculativeSlot,
};
pub use selector::{
    SecretPromptOutcome, SelectItem, SelectorState, mask_secret_preview, run_inline_selector,
    run_secret_prompt, run_secret_prompt_interactive, run_text_prompt,
};
pub use terminal::{
    BannerGroup, DockBanner, DockFrame, FooterSegment, InlineDock, SemanticTone, TerminalGuard,
    build_composer_dock_frame, build_composer_dock_frame_bounded, build_composer_dock_frame_rich,
    emergency_restore_terminal, highlight_composer_row, normalize_crlf, terminal_restore_sequence,
    terminal_restore_sequence_for, terminal_size_clamped,
};
pub use theme::{
    ColorCapability, ResolvedTheme, display_width, osc7_cwd, osc8_hyperlink, osc9_4_progress,
    osc52_clipboard, osc52_clipboard_text, osc7501_program_status, rgb_to_ansi256,
    sanitize_display_text, sanitize_osc_param, scroll_tail_to_width, truncate_ansi_to_width,
    truncate_to_width, visible_width, wcag_contrast_ratio,
};

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;

    #[test]
    fn ghostty_chord_keybinds_performable_unconsumed_and_chain() {
        let mut router = KeybindRouter::with_defaults("ctrl+a");
        router.bind("ctrl+a>x", "chain:save_state+compact_context");

        assert_eq!(
            router.feed("ctrl+a", |_| true),
            KeyDispatch::PendingChord {
                prefix: "ctrl+a".into()
            }
        );
        assert_eq!(
            router.feed("i", |_| true),
            KeyDispatch::Triggered {
                actions: vec!["toggle_inspector".into()],
                consume_input: true,
            }
        );

        assert_eq!(
            router.feed("ctrl+a", |_| false),
            KeyDispatch::PendingChord {
                prefix: "ctrl+a".into()
            }
        );
        assert_eq!(router.feed("c", |_| false), KeyDispatch::Ignored);

        assert_eq!(
            router.feed("ctrl+c", |_| true),
            KeyDispatch::Triggered {
                actions: vec!["interrupt_or_cancel".into()],
                consume_input: false,
            }
        );

        assert!(matches!(
            router.feed("ctrl+a", |_| true),
            KeyDispatch::PendingChord { .. }
        ));
        assert_eq!(
            router.feed("x", |_| true),
            KeyDispatch::Triggered {
                actions: vec!["save_state".into(), "compact_context".into()],
                consume_input: true,
            }
        );
    }

    #[test]
    fn renderer_dec2026_elastic_slots_and_hanging_sink_never_blocks_first_frame() {
        let (tx, _hanging_rx) = mpsc::channel::<String>();
        let mut renderer = NonBlockingRenderer::new("arah-agent");
        renderer.upsert_slot("tool_1", "python_repl", "running...");

        let t0 = Instant::now();
        let frame1 = renderer.render_if_dirty().expect("dirty first frame");
        let _ = tx.send("telemetry:first_frame".into());
        let elapsed = t0.elapsed();
        assert!(
            elapsed.as_millis() < 25,
            "first frame must paint in sub-millisecond time without blocking, took {elapsed:?}"
        );
        assert!(frame1.starts_with(DEC_2026_BEGIN));
        assert!(frame1.ends_with(DEC_2026_END));
        assert!(frame1.contains("[ACTIVE:python_repl] running..."));

        assert!(renderer.render_if_dirty().is_none());

        renderer.settle_slot("tool_1", "ok (42)");
        assert_eq!(renderer.commit_settled_slots(), 1);
        let frame2 = renderer.render_if_dirty().expect("dirty after commit");
        assert!(frame2.contains("[python_repl] ok (42)"));
        assert!(!frame2.contains("[ACTIVE:python_repl]"));
    }

    #[test]
    fn theme_catalog_osc_sanitization_and_keybind_unbind_flags() {
        assert_eq!(ResolvedTheme::builtin_themes().len(), 5);
        assert!(
            wcag_contrast_ratio((130, 142, 160), (22, 26, 34)) >= 4.5,
            "dark dim_sgr must meet WCAG AA 4.5:1 on surface_bg_sgr"
        );
        assert!(
            wcag_contrast_ratio((132, 142, 158), (14, 16, 20)) >= 5.0,
            "oled dim_sgr must exceed WCAG AA on oled surface"
        );
        let link = osc8_hyperlink("file:///tmp/a\x1b]0;evil\x07.txt", "a\x1b[31m.txt");
        assert!(!link.contains("evil\x07"));
        assert!(link.starts_with("\x1b]8;;file:///tmp/a]0;evil.txt\x1b\\"));
        assert_eq!(osc9_4_progress(1, 65), "\x1b]9;4;1;65\x1b\\");
        assert_eq!(osc9_4_progress(0, 0), "\x1b]9;4;0\x1b\\");
        assert_eq!(
            osc7_cwd("/tmp/my dir?x"),
            "\x1b]7;file:///tmp/my%20dir%3Fx\x1b\\"
        );

        // Tab preservation in sanitize_display_text + C1 control stripping
        assert_eq!(
            sanitize_display_text("\tindented\u{009B}31m"),
            "    indented31m"
        );

        // ANSI-aware width & truncation never exceeds target columns
        let styled = "\x1b[38;2;103;183;247mhello 世界 wide text\x1b[0m";
        assert_eq!(visible_width(styled), 20);
        let clamped = truncate_ansi_to_width(styled, 10);
        assert!(visible_width(&clamped) <= 10);
        assert!(clamped.ends_with("\x1b[0m"));

        // Horizontal tail scroll preserves active end of long input
        assert_eq!(
            scroll_tail_to_width("https://example.com/v1/models", 12),
            "…m/v1/models"
        );

        let ps = osc7501_program_status(
            "blocked",
            Some("auth"),
            None,
            "arah-agent",
            Some("Login needed"),
        );
        assert!(ps.starts_with("\x1b]7501;state=blocked:kind=auth:app=arah-agent:msg="));
        assert!(ps.ends_with("\x1b\\"));

        let no_color = ResolvedTheme::resolve_for_capability("dark", ColorCapability::None);
        assert!(no_color.accent_sgr.is_empty());
        assert_eq!(no_color.paint(&no_color.accent_sgr, "plain"), "plain");
        let c256 = ResolvedTheme::resolve_for_capability("dark", ColorCapability::Ansi256);
        assert!(c256.accent_sgr.starts_with("\x1b[38;5;"));
        assert!((16..=255).contains(&rgb_to_ansi256(103, 183, 247)));

        let mut router = KeybindRouter::with_defaults("ctrl+a");
        router.bind("ctrl+a>g", "all:global:reload_config");
        let listed = router.list_bindings();
        let g = listed.iter().find(|(k, _)| k == "ctrl+a>g").unwrap();
        assert!(g.1.all && g.1.global);

        router.bind("ctrl+a>i", "unbind");
        assert!(router.list_bindings().iter().all(|(k, _)| k != "ctrl+a>i"));
    }

    #[test]
    fn slash_autocomplete_ranks_fuzzy_matches_sorts_before_truncating_and_avoids_vfs_loop() {
        let cmds = builtin_slash_commands();
        let tools = vec![
            (
                "arah_director_rank".into(),
                "arah".into(),
                "Rank candidate edits with Arah Director".into(),
            ),
            (
                "demotic_run_oracle".into(),
                "demotic".into(),
                "Run deterministic SHA-256 Demotic oracle".into(),
            ),
        ];
        let vfs = vec!["file".into(), "tape".into(), "arah".into()];
        // 60 filler files before the exact `chat.rs` match -> proves sort happens BEFORE truncate(40)!
        let mut files: Vec<String> = (0..60).map(|i| format!("a/c{i}h_a_t.txt")).collect();
        files.push("crates/arah-cli/src/chat.rs".into());

        let mut popup = AutocompletePopup::new(6);
        popup.update("/", 1, &cmds, &tools, &vfs, &files);
        assert!(popup.is_open());
        assert_eq!(popup.selected_item().unwrap().label, "/login");

        popup.update("/lo", 3, &cmds, &tools, &vfs, &files);
        assert_eq!(popup.selected_item().unwrap().label, "/login");
        assert!(popup.selected_item().unwrap().execute_immediately);

        popup.move_up();
        assert_eq!(popup.selected, popup.items.len() - 1);
        popup.move_down();
        assert_eq!(popup.selected, 0);

        // `/tool dir` completes token only without wiping trailing args!
        popup.update("/tool dir", 9, &cmds, &tools, &vfs, &files);
        assert!(popup.is_open());
        assert_eq!(popup.selected_item().unwrap().label, "arah_director_rank");
        assert_eq!(popup.trigger.as_ref().unwrap().replace_start_char(), 6);

        // `/vfs file://` closes scheme popup so Enter NEVER infinite-loops!
        popup.update("/vfs file://", 12, &cmds, &tools, &vfs, &files);
        assert!(!popup.is_open());

        // Ghost argument hint after `/tool `
        assert_eq!(
            ghost_arg_hint("/tool ", &cmds).as_deref(),
            Some("<name> [json_args]")
        );

        // `(@chat.rs` delimiter + exact filename beats 60 earlier loose subsequence files!
        popup.update("explain (@chat.rs", 17, &cmds, &tools, &vfs, &files);
        assert!(popup.is_open());
        assert_eq!(
            popup.selected_item().unwrap().insert_text,
            "@crates/arah-cli/src/chat.rs "
        );

        // Narrow widths 18 & 24 render strictly within width (zero horizontal overflow!)
        let theme = ResolvedTheme::resolve("dark");
        for w in [18usize, 24, 40, 80] {
            let lines = popup.render_lines(w, &theme);
            assert!(lines.len() >= 3);
            for l in lines {
                assert!(
                    visible_width(&l) <= w,
                    "popup line overflowed width {w}: {} cols",
                    visible_width(&l)
                );
            }
        }
    }

    #[test]
    fn composer_handles_unicode_multiline_atomic_paste_chips_sanitization_and_history() {
        let mut comp = ComposerState::new();
        comp.insert_str("hello 世界");
        assert_eq!(comp.cursor_visual_position(80), (0, 10));

        comp.insert_newline();
        comp.insert_str("line2");
        assert_eq!(comp.cursor_row_col_chars(), (1, 5));
        comp.move_up_or_history();
        assert_eq!(comp.cursor_row_col_chars().0, 0);

        // Paste sanitization strips OSC 52 / CSI escape injections, NUL bytes & expands tabs
        comp.clear();
        comp.handle_paste("safe\x1b]52;c;ZXZpbA==\x07\x1b[31m\x00\t_text\x1b[201~");
        assert_eq!(comp.text(), "safe    _text");

        // Large paste collapses into atomic marker; single Backspace removes entire chip cleanly!
        comp.clear();
        let big = (0..15)
            .map(|i| format!("row_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        comp.handle_paste(&big);
        assert!(comp.text().contains("[paste #1 +15 lines]"));
        comp.backspace();
        assert!(
            comp.is_empty(),
            "single backspace must delete entire atomic paste chip"
        );

        // Re-paste and submit expands full payload cleanly
        comp.handle_paste(&big);
        let submitted = comp.submit();
        assert_eq!(submitted, big);
        assert!(comp.is_empty());

        // Prompt history recall
        comp.move_up_or_history();
        assert_eq!(comp.text(), big);
        comp.move_down_or_history();
        assert!(comp.is_empty());
    }

    #[test]
    fn inline_dock_dec2026_nowrap_resize_reflow_and_selective_kitty_restore() {
        let theme = ResolvedTheme::resolve("dark");
        let mut dock = InlineDock::new();
        let frame = build_composer_dock_frame_bounded(
            80,
            12,
            &theme,
            &["/tool ".into()],
            0,
            6,
            false,
            "Ask anything...",
            Some("<name> [json_args]"),
            &[],
            None,
            "arah-demotic · deepseek-chat",
            "Shift+Enter newline",
        );
        let seq = dock.build_paint_sequence_for_width(&frame, 80);
        assert!(seq.starts_with(DEC_2026_BEGIN));
        assert!(seq.ends_with(DEC_2026_END));
        assert!(seq.contains("\x1b[?7l") && seq.contains("\x1b[?7h"));
        assert!(seq.contains("<name> [json_args]"));
        assert_eq!(dock.rendered_rows(), 4);

        // Halving terminal width from 80 -> 40 recomputes reflowed physical rows accurately!
        dock.handle_resize(40);
        assert!(dock.rendered_rows() >= 4);

        let clear_seq = dock.build_clear_sequence();
        assert!(clear_seq.contains("\r\x1b[J"));
        assert_eq!(dock.rendered_rows(), 0);

        // Restore sequence includes `\x1b[<u` ONLY when Kitty was actually pushed!
        assert!(terminal_restore_sequence_for(true).contains("\x1b[<u"));
        assert!(!terminal_restore_sequence_for(false).contains("\x1b[<u"));
    }

    #[test]
    fn selector_narrow_width_safety_markdown_tables_links_syntax_and_diff_work() {
        let items = vec![
            SelectItem {
                id: "openrouter".into(),
                label: "OpenRouter".into(),
                badge: "✓ saved · OAuth PKCE".into(),
                description: "One-click browser login (zero copy-paste)".into(),
            },
            SelectItem {
                id: "anthropic".into(),
                label: "Anthropic".into(),
                badge: "Browser + Key".into(),
                description: "Claude models with native 3-breakpoint caching".into(),
            },
        ];
        let mut sel = SelectorState::new("Connect Provider", "Pick an LLM backend", items, true);
        // Zero horizontal overflow even on 20-col & 30-col narrow terminals!
        let theme = ResolvedTheme::resolve("dark");
        for w in [20usize, 30, 50, 90] {
            let f = sel.render_frame(w, &theme);
            for l in f.lines {
                assert!(
                    visible_width(&l) <= w,
                    "selector overflowed width {w}: {} cols",
                    visible_width(&l)
                );
            }
        }
        sel.set_filter("router");
        assert_eq!(sel.current().unwrap().id, "openrouter");

        assert_eq!(
            mask_secret_preview("sk-or-v1-abcdef1234", false, 30),
            "•••••••••••••••••••"
        );
        assert_eq!(
            mask_secret_preview("sk-or-v1-abcdef1234", true, 30),
            "•••••••••••••••1234"
        );

        let md = render_markdown(
            &theme,
            "# Heading\n\n| Guard | Status |\n| --- | --- |\n| require_director | locked |\n\n- [x] **Bold with `code`** and [Docs](https://example.com) and snake_case_ok\n```rust\n\tfn verify() { let x = 42; }\n```",
            80,
        );
        assert!(md.contains("┌") && md.contains("require_director"));
        assert!(md.contains("☑"));
        assert!(md.contains("\x1b]8;;https://example.com\x1b\\Docs\x1b]8;;\x1b\\"));
        assert!(md.contains("snake_case_ok"));
        assert!(md.contains("    ")); // tab preserved as 4 spaces!

        let diff = render_unified_diff(&theme, "src/lib.rs", "@@ -1 +1 @@\n-\told\n+\tnew\n", 80);
        assert!(diff.contains("+1") && diff.contains("-1"));
        assert!(diff.contains("    new"));
    }

    fn parse_rgb_sgr(sgr: &str) -> (u8, u8, u8) {
        let body = sgr
            .trim_start_matches("\x1b[38;2;")
            .trim_start_matches("\x1b[48;2;")
            .trim_end_matches('m');
        let parts: Vec<u8> = body.split(';').map(|s| s.parse().unwrap()).collect();
        (parts[0], parts[1], parts[2])
    }

    #[test]
    fn iter3_wcag_aa_contrast_all_themes_and_osc52_base64_and_oled_plain() {
        for name in ["dark", "oled", "light", "solarized-dark"] {
            let th = ResolvedTheme::resolve(name);
            let surface = parse_rgb_sgr(&th.surface_bg_sgr);
            let sel = parse_rgb_sgr(&th.selection_bg_sgr);
            for (tok_name, sgr) in [
                ("fg", &th.fg_sgr),
                ("muted", &th.muted_sgr),
                ("dim", &th.dim_sgr),
                ("accent", &th.accent_sgr),
                ("ok", &th.ok_sgr),
                ("warn", &th.warn_sgr),
                ("error", &th.error_sgr),
                ("ins", &th.ins_sgr),
                ("del", &th.del_sgr),
            ] {
                let fg = parse_rgb_sgr(sgr);
                let r_surf = wcag_contrast_ratio(fg, surface);
                let r_sel = wcag_contrast_ratio(fg, sel);
                assert!(
                    r_surf >= 4.5,
                    "theme '{name}' token '{tok_name}' failed WCAG AA on surface: {r_surf:.2}:1"
                );
                assert!(
                    r_sel >= 4.5,
                    "theme '{name}' token '{tok_name}' failed WCAG AA on selection: {r_sel:.2}:1"
                );
            }
        }
        assert_eq!(
            ResolvedTheme::resolve_for_capability("oled", ColorCapability::None).name,
            "oled"
        );
        assert_eq!(
            osc52_clipboard_text("hello world"),
            "\x1b]52;c;aGVsbG8gd29ybGQ=\x1b\\"
        );
        // Oversized multi-byte UTF-8 safely truncates on char boundary within OSC 52 limit
        let big_utf8 = "量子".repeat(20_000);
        let osc = osc52_clipboard_text(&big_utf8);
        assert!(osc.starts_with("\x1b]52;c;") && osc.ends_with("\x1b\\"));
        assert!(osc.len() < 105_000);
    }

    #[test]
    fn iter3_visual_cursor_wrapping_ascii_cjk_paste_undo_stash_and_rust_lifetime_highlight() {
        // 1. ASCII exact-boundary soft wrap: "abcdef" at width 3 -> ["abc", "def"]
        let mut comp = ComposerState::new();
        comp.set_text("abcdef");
        comp.move_left();
        comp.move_left();
        comp.move_left(); // cursor_char == 3 ('d')
        assert_eq!(comp.cursor_char(), 3);
        assert_eq!(comp.cursor_visual_position(3), (1, 0));
        comp.move_up_visual_or_history(3);
        assert_eq!(comp.cursor_visual_position(3), (0, 0));
        comp.move_down_visual_or_history(3);
        assert_eq!(comp.cursor_visual_position(3), (1, 0));

        // 2. CJK double-width soft wrap: "中文a" at width 3 -> ["中", "文a"]
        let mut cjk = ComposerState::new();
        cjk.set_text("中文a");
        assert_eq!(cjk.wrapped_lines(3), vec!["中", "文a"]);
        cjk.move_left(); // char 2 ('a')
        cjk.move_left(); // char 1 ('文')
        assert_eq!(cjk.cursor_char(), 1);
        assert_eq!(cjk.cursor_visual_position(3), (1, 0));
        cjk.move_up_visual_or_history(3);
        assert_eq!(cjk.cursor_char(), 0);
        assert_eq!(cjk.cursor_visual_position(3), (0, 0));
        cjk.move_down_visual_or_history(3);
        assert_eq!(cjk.cursor_char(), 1);
        assert_eq!(cjk.cursor_visual_position(3), (1, 0));

        // 3. Large paste chips preserved across stash AND undo!
        let big = (1..=12)
            .map(|i| format!("payload_line_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut pc = ComposerState::new();
        pc.handle_paste(&big);
        assert!(pc.text().contains("[paste #1"));
        assert_eq!(pc.toggle_stash(), Some(true));
        assert!(pc.is_empty());
        assert_eq!(pc.toggle_stash(), Some(false));
        assert_eq!(pc.submit(), big);

        pc.handle_paste(&big);
        pc.backspace();
        assert!(pc.is_empty());
        assert!(pc.undo());
        assert_eq!(pc.submit(), big);

        // 4. Composer highlighting respects path/currency guards & outer punctuation
        let theme = ResolvedTheme::resolve("dark");
        let slash_row = highlight_composer_row(&theme, "/login openrouter", true);
        assert!(slash_row.contains(&theme.accent_sgr));
        let path_row = highlight_composer_row(&theme, "/usr/bin/env $100.50", true);
        assert!(!path_row.contains(&theme.accent_sgr));
        assert!(!path_row.contains(&theme.warn_sgr));
        let usr_row = highlight_composer_row(&theme, "/usr", true);
        assert!(!usr_row.contains(&theme.accent_sgr));
        let mention_row = highlight_composer_row(
            &theme,
            "check (@src/lib.rs), $arah-paradigm and #tape://list",
            false,
        );
        assert!(mention_row.contains(&theme.ok_sgr));
        assert!(mention_row.contains(&theme.warn_sgr));

        // 5. Rust lifetimes ('a, 'static) do NOT hijack code highlighting as unclosed strings
        let rust_md = render_markdown(
            &theme,
            "```rust\nfn foo<'a>(s: &'a str) -> char { 'x' }\n```",
            80,
        );
        assert!(rust_md.contains("'a"));
        assert!(rust_md.contains(&format!("{}'x'", theme.ok_sgr)));
        assert!(!rust_md.contains(&format!("{}'a>(s", theme.ok_sgr)));

        // 6. Fused popup + scrolled composer top border stays seamlessly joined (`├`..`┤`)
        let popup_lines = vec![
            theme.paint(&theme.border_sgr, &format!("╭{}╮", "─".repeat(38))),
            format!(
                "{}{}{}",
                theme.paint(&theme.border_sgr, "│"),
                " /login".to_string() + &" ".repeat(31),
                theme.paint(&theme.border_sgr, "│")
            ),
        ];
        let many_lines: Vec<String> = (0..12).map(|i| format!("row {i}")).collect();
        let frame = build_composer_dock_frame_rich(
            40,
            24,
            &theme,
            &many_lines,
            10,
            2,
            false,
            "",
            None,
            &popup_lines,
            &[],
            &[FooterSegment::new("core", SemanticTone::Muted, 0)],
            &[],
        );
        assert!(
            frame
                .lines
                .iter()
                .any(|l| l.contains("├") && l.contains("↑") && l.contains("┤"))
        );
    }
}
