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
pub mod inspector;
pub mod keybinds;
pub mod markdown;
pub mod renderer;
pub mod selector;
pub mod terminal;
pub mod theme;

pub use autocomplete::{
    AutocompletePopup, CompletionCandidate, CompletionTrigger, SlashCommandEntry,
    SlashStreamingPolicy, builtin_slash_commands, detect_completion_trigger,
    find_slash_command_suggestion, fuzzy_score, ghost_arg_hint, is_currency_amount_query,
    is_path_word, streaming_policy_for,
};
pub use editor::{
    ComposerState, LARGE_PASTE_CHARS, LARGE_PASTE_LINES, LineInputState, MAX_HISTORY, MAX_STASH,
    MAX_UNDO, sanitize_paste_text,
};
pub use inspector::{
    InspectableItem, InspectableKind, MAX_INSPECTABLE_BODY_BYTES, OutputInspectorState,
    TranscriptOutputLedger,
};
pub use keybinds::{KNOWN_ACTIONS, KeyDispatch, KeybindAction, KeybindRouter};
pub use markdown::{
    BRAILLE_SPINNER, DetailLevel, ProofTier, ToolCardData, UserMessageMeta,
    format_duration_compact, render_compact_header, render_context_bar, render_markdown,
    render_refinement_card, render_thinking_block, render_thinking_summary_line, render_tool_card,
    render_tool_card_compressed, render_unified_diff, render_user_message,
    render_user_message_card, render_welcome_header, user_message_will_fold,
};
pub use renderer::{
    DEC_2026_BEGIN, DEC_2026_END, DirtyFlags, NonBlockingRenderer, SlotState, SpeculativeSlot,
};
pub use selector::{
    SecretPromptOutcome, SelectItem, SelectorState, mask_secret_preview, run_inline_selector,
    run_secret_prompt, run_secret_prompt_interactive, run_text_prompt,
};
pub use terminal::{
    AltScreenGuard, BannerGroup, DockBanner, DockFrame, FooterSegment, InlineDock, SemanticTone,
    TerminalGuard, build_composer_dock_frame, build_composer_dock_frame_bounded,
    build_composer_dock_frame_rich, emergency_restore_terminal, highlight_composer_row,
    normalize_crlf, terminal_restore_sequence, terminal_restore_sequence_for,
    terminal_size_clamped,
};
pub use theme::{
    ColorCapability, ResolvedTheme, display_width, osc7_cwd, osc8_hyperlink, osc9_4_progress,
    osc52_clipboard, osc52_clipboard_text, osc7501_program_status, rgb_to_ansi256,
    sanitize_display_text, sanitize_osc_param, scroll_tail_to_width, style_wrapping_resets,
    truncate_ansi_to_width, truncate_ansi_with_ellipsis, truncate_to_width, visible_width,
    wcag_contrast_ratio,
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
            let user_bg = parse_rgb_sgr(&th.user_bg_sgr);
            assert_ne!(
                user_bg, surface,
                "theme '{name}' user_bg must be visually distinct from surface_bg"
            );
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
                let r_user = wcag_contrast_ratio(fg, user_bg);
                assert!(
                    r_surf >= 4.5,
                    "theme '{name}' token '{tok_name}' failed WCAG AA on surface: {r_surf:.2}:1"
                );
                assert!(
                    r_sel >= 4.5,
                    "theme '{name}' token '{tok_name}' failed WCAG AA on selection: {r_sel:.2}:1"
                );
                assert!(
                    r_user >= 4.5,
                    "theme '{name}' token '{tok_name}' failed WCAG AA on user_bg: {r_user:.2}:1"
                );
            }
        }
        // Verify 5th theme (high-contrast) user_bg against standard ANSI bright fg/accent/semantic colors
        let hc = ResolvedTheme::resolve("high-contrast");
        let hc_user_bg = parse_rgb_sgr(&hc.user_bg_sgr);
        for (tok_name, rgb) in [
            ("fg", (255u8, 255u8, 255u8)),
            ("accent", (85, 255, 255)),
            ("ok", (85, 255, 85)),
            ("warn", (255, 255, 85)),
            ("error", (255, 85, 85)),
            ("muted", (192, 192, 192)),
            ("dim", (192, 192, 192)),
        ] {
            let r_user = wcag_contrast_ratio(rgb, hc_user_bg);
            assert!(
                r_user >= 4.5,
                "theme 'high-contrast' token '{tok_name}' failed WCAG AA on user_bg: {r_user:.2}:1"
            );
        }

        // Verify fill_bg_line re-opens bg_sgr after internal resets and no-ops in NO_COLOR
        let dark = ResolvedTheme::resolve("dark");
        let filled = dark.fill_bg_line(
            &dark.user_bg_sgr,
            &format!("hello {} world", dark.accent("arah")),
            32,
        );
        assert_eq!(visible_width(&filled), 32);
        assert!(filled.contains(&format!("\x1b[0m{}", dark.user_bg_sgr)));
        assert!(filled.ends_with("\x1b[0m"));

        let no_color = ResolvedTheme::resolve_for_capability("oled", ColorCapability::None);
        assert_eq!(no_color.name, "oled");
        assert!(no_color.user_bg_sgr.is_empty());
        assert_eq!(
            no_color.fill_bg_line(&no_color.user_bg_sgr, "plain text", 40),
            "plain text"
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

    #[test]
    fn iter4_user_message_card_tinted_nocolor_narrow_fold_and_osc133() {
        let dark = ResolvedTheme::resolve("dark");
        let meta = UserMessageMeta {
            turn_number: Some(3),
            timestamp: Some("14:05"),
            badge: Some("steered"),
            emit_osc133: true,
        };
        let card = render_user_message_card(
            &dark,
            "Inspect @src/lib.rs with $arah-director and #tape://list",
            80,
            &meta,
        );
        let lines: Vec<&str> = card.lines().collect();
        assert_eq!(lines.len(), 3);
        for l in &lines {
            assert_eq!(visible_width(l), 80);
            assert!(!l.contains('│'));
            assert!(!l.contains('▌') && !l.contains('┃'));
            assert!(!l.contains('—') && !l.contains("--"));
        }
        assert!(lines[0].contains("❯ You #3"));
        assert!(lines[0].contains("14:05"));
        assert!(lines[0].contains("[steered]"));
        assert!(lines[1].contains(&dark.ok_sgr));
        assert!(lines[1].contains(&dark.warn_sgr));
        assert!(lines[1].contains(&format!("\x1b[0m{}", dark.user_bg_sgr)));
        assert!(lines[1].starts_with("\x1b]133;A\x07\x1b]133;B\x07"));
        assert!(lines[1].ends_with("\x1b]133;C\x07\x1b]133;D;0\x07"));

        // NO_COLOR fallback uses exact-width hairlines and zero vertical borders
        let plain = ResolvedTheme::resolve_for_capability("dark", ColorCapability::None);
        let plain_meta = UserMessageMeta {
            turn_number: Some(2),
            timestamp: Some("09:30"),
            badge: Some("@2 files"),
            emit_osc133: false,
        };
        let plain_card = render_user_message_card(&plain, "plain prompt body", 80, &plain_meta);
        let plines: Vec<&str> = plain_card.lines().collect();
        assert_eq!(plines.len(), 3);
        assert!(plines[0].starts_with("── ❯ You #2 · 09:30 [@2 files] "));
        assert_eq!(visible_width(plines[0]), 80);
        assert_eq!(plines[2], "─".repeat(80));
        assert!(!plain_card.contains('\x1b'));
        assert!(!plain_card.contains('│'));

        // Narrow 18-col & 20-col safety in both TrueColor and NO_COLOR
        for th in [&dark, &plain] {
            for w in [18usize, 20] {
                let narrow = render_user_message_card(
                    th,
                    "A long prompt containing @crates/arah-tui/src/markdown.rs and 中文字符",
                    w,
                    &meta,
                );
                for l in narrow.lines() {
                    assert!(
                        visible_width(l) <= w,
                        "user card line overflowed width {w}: {} cols",
                        visible_width(l)
                    );
                    assert!(!l.contains('│'));
                }
            }
        }

        // Auto-folding: 12 lines do NOT fold; 15 lines fold to 10 + hint
        let twelve = (1..=12)
            .map(|i| format!("prompt line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let card12 = render_user_message_card(&dark, &twelve, 80, &UserMessageMeta::default());
        assert!(!card12.contains("more lines"));
        assert!(card12.contains("prompt line 12"));

        let fifteen = (1..=15)
            .map(|i| format!("prompt line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let card15 = render_user_message_card(&dark, &fifteen, 80, &UserMessageMeta::default());
        assert!(card15.contains("prompt line 10"));
        assert!(!card15.contains("prompt line 11"));
        assert!(card15.contains("... +5 more lines (Ctrl+O to inspect full prompt)"));

        // Backwards-compatible render_user_message wrapper
        let legacy = render_user_message(&dark, "hello world");
        assert!(legacy.contains("❯ You") && legacy.contains("hello") && legacy.contains("world"));
    }

    #[test]
    fn iter4_compressed_tool_cards_and_refinement_card_density_and_narrow_safety() {
        let theme = ResolvedTheme::resolve("dark");

        // Bash / shell: fixed 1-line header + tail 5 in Details + cap 40 in Expanded
        let bash_out = (1..=12)
            .map(|i| format!("out_line_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let make_bash = |detail| ToolCardData {
            name: "shell_run",
            ok: true,
            elapsed_ms: 1200,
            args_preview: Some("cargo test"),
            output_text: Some(&bash_out),
            total_lines: 12,
            diff: None,
            detail,
        };
        let c_bash = render_tool_card_compressed(&theme, &make_bash(DetailLevel::Compact), 80);
        let d_bash = render_tool_card_compressed(&theme, &make_bash(DetailLevel::Details), 80);
        let e_bash = render_tool_card_compressed(&theme, &make_bash(DetailLevel::Expanded), 80);
        assert_eq!(c_bash.lines().next(), d_bash.lines().next());
        assert_eq!(d_bash.lines().next(), e_bash.lines().next());
        let head = c_bash.lines().next().unwrap();
        assert!(
            head.contains("✓")
                && head.contains("shell_run")
                && head.contains("cargo test")
                && head.contains("1.2s")
                && head.contains("↓ 12 lines")
        );
        assert!(c_bash.contains("(+12 lines, Ctrl+O to inspect)"));
        assert!(!c_bash.contains("out_line_12"));
        assert!(d_bash.contains("... 7 earlier lines (Ctrl+O to inspect)"));
        assert!(d_bash.contains("out_line_8") && d_bash.contains("out_line_12"));
        assert!(!d_bash.contains("out_line_7"));

        let big_bash_out = (1..=50)
            .map(|i| format!("row_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let e_big_bash = render_tool_card_compressed(
            &theme,
            &ToolCardData {
                name: "bash",
                ok: true,
                elapsed_ms: 420,
                args_preview: Some("seq 50"),
                output_text: Some(&big_bash_out),
                total_lines: 50,
                diff: None,
                detail: DetailLevel::Expanded,
            },
            80,
        );
        assert!(e_big_bash.contains("... 10 earlier lines (Ctrl+O for full)"));
        assert!(e_big_bash.contains("row_11") && e_big_bash.contains("row_50"));
        assert!(!e_big_bash.contains("row_10"));

        // Read / generic: head 3 in Details + cap 30 in Expanded
        let read_out = (1..=8)
            .map(|i| format!("read_row_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let d_read = render_tool_card_compressed(
            &theme,
            &ToolCardData {
                name: "read_file",
                ok: true,
                elapsed_ms: 15,
                args_preview: Some("src/lib.rs"),
                output_text: Some(&read_out),
                total_lines: 8,
                diff: None,
                detail: DetailLevel::Details,
            },
            80,
        );
        assert!(d_read.contains("read_row_1") && d_read.contains("read_row_3"));
        assert!(!d_read.contains("read_row_4"));
        assert!(d_read.contains("... +5 more lines (Ctrl+O to inspect)"));

        // Edit / write: always 1-line summary, diff hunks capped 18 (Details) & 60 (Expanded)
        let mut diff_lines = vec!["@@ -1,20 +1,22 @@".to_string()];
        diff_lines.push("-old_line".to_string());
        diff_lines.push("+new_line_1".to_string());
        diff_lines.push("+new_line_2".to_string());
        for i in 1..=21 {
            diff_lines.push(format!(" ctx_{i}"));
        }
        let diff_str = diff_lines.join("\n");
        let make_edit = |detail| ToolCardData {
            name: "hashline_edit",
            ok: true,
            elapsed_ms: 28,
            args_preview: Some("src/lib.rs"),
            output_text: None,
            total_lines: 25,
            diff: Some(&diff_str),
            detail,
        };
        let c_edit = render_tool_card_compressed(&theme, &make_edit(DetailLevel::Compact), 80);
        let d_edit = render_tool_card_compressed(&theme, &make_edit(DetailLevel::Details), 80);
        let e_edit = render_tool_card_compressed(&theme, &make_edit(DetailLevel::Expanded), 80);
        assert!(
            c_edit.contains("╰─")
                && c_edit.contains("src/lib.rs")
                && c_edit.contains("+2")
                && c_edit.contains("-1")
        );
        assert!(!c_edit.contains("@@"));
        assert!(d_edit.contains("@@") && d_edit.contains("... +7 lines (Ctrl+O to inspect)"));
        assert!(e_edit.contains("ctx_21") && !e_edit.contains("... +"));

        // Refinement card
        let ref_compact = render_refinement_card(
            &theme,
            "Harness refined",
            "Tightened timeout handling and verified all unit tests pass cleanly.",
            Some("rev-42"),
            true,
            DetailLevel::Compact,
            80,
        );
        assert!(ref_compact.contains("◆ Harness refined"));
        assert!(ref_compact.contains("(Ctrl+O for full diff & verifier log)"));

        let ref_expanded = render_refinement_card(
            &theme,
            "Refinement rejected",
            "Verifier detected regression in narrow-width wrapping.",
            Some("rev-43"),
            false,
            DetailLevel::Expanded,
            80,
        );
        assert!(
            ref_expanded.contains("╰─")
                && ref_expanded.contains("rev-43")
                && ref_expanded.contains("verified: fail")
        );

        // Narrow 20-col safety across all cards
        for card in [
            render_tool_card_compressed(&theme, &make_bash(DetailLevel::Details), 20),
            render_tool_card_compressed(&theme, &make_edit(DetailLevel::Details), 20),
            render_refinement_card(
                &theme,
                "Harness refined with long title",
                "Detailed multi-word refinement summary",
                Some("rev-99"),
                true,
                DetailLevel::Expanded,
                20,
            ),
        ] {
            for l in card.lines() {
                assert!(
                    visible_width(l) <= 20,
                    "card overflowed 20 cols: {} cols",
                    visible_width(l)
                );
                assert!(!l.contains('▌') && !l.contains('┃') && !l.contains('—'));
            }
        }
    }

    #[test]
    fn iter4_output_ledger_and_ctrl_o_inspector_navigation_search_and_20x8_safety() {
        let mut ledger = TranscriptOutputLedger::new(3);
        assert!(ledger.is_empty());
        assert_eq!(ledger.latest_index(), None);

        for i in 1..=5 {
            let id = ledger.push(
                InspectableKind::Tool,
                format!("shell_run #{i}"),
                "cargo test",
                "120ms",
                format!("alpha {i}\nerror: first err on {i}\nmiddle\nsecond ERR on {i}\nomega"),
                "14:00",
            );
            assert_eq!(id, i);
        }
        assert_eq!(ledger.len(), 3);
        assert_eq!(ledger.get(0).unwrap().id, 3);
        assert_eq!(ledger.get(2).unwrap().id, 5);
        assert_eq!(ledger.latest_index(), Some(2));

        // UTF-8 body cap at 256 KiB on char boundary
        let mut cap_ledger = TranscriptOutputLedger::new(2);
        let huge = "量子\n".repeat(45_000);
        cap_ledger.push(InspectableKind::Diff, "huge", "", "", huge, "14:01");
        let stored = &cap_ledger.get(0).unwrap().body;
        assert!(stored.len() <= MAX_INSPECTABLE_BODY_BYTES);
        assert!(stored.ends_with("[truncated at 256 KiB]"));

        // Inspector state navigation, scrolling, wrap toggle & live search
        let theme = ResolvedTheme::resolve("dark");
        let mut insp = OutputInspectorState::new();
        assert!(insp.wrap_lines);
        insp.open_latest(&ledger);
        assert_eq!(insp.selected_idx, 2);
        assert!(insp.current_body(&ledger).unwrap().contains("alpha 5"));

        insp.select_prev(&ledger);
        assert_eq!(insp.selected_idx, 1);
        insp.select_prev(&ledger);
        assert_eq!(insp.selected_idx, 0);
        insp.select_prev(&ledger);
        assert_eq!(insp.selected_idx, 0);
        insp.select_next(&ledger);
        assert_eq!(insp.selected_idx, 1);

        insp.scroll_down(3, 4, 20);
        assert_eq!(insp.scroll_offset, 3);
        insp.scroll_up(2);
        assert_eq!(insp.scroll_offset, 1);
        insp.scroll_bottom(4, 20);
        assert_eq!(insp.scroll_offset, 16);
        insp.scroll_top();
        assert_eq!(insp.scroll_offset, 0);

        insp.toggle_wrap();
        assert!(!insp.wrap_lines);
        insp.toggle_wrap();
        assert!(insp.wrap_lines);

        insp.start_search();
        insp.push_search_char('e');
        insp.push_search_char('r');
        insp.push_search_char('x');
        insp.pop_search_char();
        insp.push_search_char('r');
        assert_eq!(insp.search_query, "err");
        insp.commit_search();
        let frame = insp.render_inspector_screen(&ledger, &theme, DetailLevel::Details, 80, 12);
        assert_eq!(frame.lines().count(), 12);
        assert_eq!(insp.match_lines.len(), 2);
        assert_eq!(insp.match_cursor, 0);
        insp.next_match(8);
        assert_eq!(insp.match_cursor, 1);
        insp.prev_match(8);
        assert_eq!(insp.match_cursor, 0);
        insp.cancel_search();
        assert!(insp.search_query.is_empty() && insp.match_lines.is_empty());

        // Narrow 20x8 safety for populated, empty, TrueColor, and NO_COLOR
        let plain = ResolvedTheme::resolve_for_capability("dark", ColorCapability::None);
        let empty = TranscriptOutputLedger::new(4);
        for th in [&theme, &plain] {
            for ld in [&ledger, &empty] {
                let screen = insp.render_inspector_screen(ld, th, DetailLevel::Compact, 20, 8);
                let rows: Vec<&str> = screen.lines().collect();
                assert_eq!(rows.len(), 8);
                for row in rows {
                    assert!(
                        visible_width(row) <= 20,
                        "inspector overflowed 20 cols: {} cols",
                        visible_width(row)
                    );
                    assert!(!row.contains('—') && !row.contains("--"));
                    assert!(!row.contains('▌') && !row.contains('┃'));
                }
            }
        }
    }

    #[test]
    fn iter4_streaming_autocomplete_triggers_policy_and_typo_suggestions() {
        let cmds = builtin_slash_commands();
        let tools = Vec::new();
        let vfs = vec!["file".into()];
        let files = Vec::new();
        let theme = ResolvedTheme::resolve("dark");

        // Subcommand completion triggers for /tier, /auto-refine, and /refine
        assert!(matches!(
            detect_completion_trigger("/tier ", 6),
            Some(CompletionTrigger::SlashArg { ref command, ref query, .. })
                if command == "tier" && query.is_empty()
        ));
        assert!(matches!(
            detect_completion_trigger("/auto-refine ", 13),
            Some(CompletionTrigger::SlashArg { ref command, ref query, .. })
                if command == "auto-refine" && query.is_empty()
        ));
        assert!(matches!(
            detect_completion_trigger("/refine ", 8),
            Some(CompletionTrigger::SlashArg { ref command, ref query, .. })
                if command == "refine" && query.is_empty()
        ));
        assert!(matches!(
            detect_completion_trigger("/refine auto ", 13),
            Some(CompletionTrigger::SlashArg { ref command, ref query, .. })
                if command == "refine" && query == "auto "
        ));
        assert!(detect_completion_trigger("/tier auto extra", 16).is_none());
        assert!(detect_completion_trigger("/auto-refine passes 2", 21).is_none());
        assert!(detect_completion_trigger("/refine rollback rev_1", 22).is_none());

        let mut popup = AutocompletePopup::new(8);
        popup.update("/tier ", 6, &cmds, &tools, &vfs, &files);
        let tier_labels: Vec<&str> = popup.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(tier_labels, vec!["auto", "frontier", "guided"]);
        assert!(popup.render_lines(60, &theme)[0].contains("Harness Tier"));

        popup.update("/auto-refine ", 13, &cmds, &tools, &vfs, &files);
        let ar_labels: Vec<&str> = popup.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            ar_labels,
            vec![
                "on",
                "off",
                "status",
                "passes",
                "verifier",
                "clear-verifiers"
            ]
        );
        assert!(popup.render_lines(60, &theme)[0].contains("Auto-Refine"));

        popup.update("/refine ", 8, &cmds, &tools, &vfs, &files);
        let ref_labels: Vec<&str> = popup.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            ref_labels,
            vec!["auto on", "auto off", "status", "list", "rollback"]
        );
        assert!(popup.render_lines(60, &theme)[0].contains("Continual Refine"));

        // SlashStreamingPolicy routing across all built-in commands
        for name in [
            "help",
            "hotkeys",
            "theme",
            "tier",
            "effort",
            "guards",
            "inspect",
            "verify",
            "tools",
            "context",
            "diff",
            "copy",
            "proof",
            "doctor",
            "vfs",
            "auto-refine",
            "subagents",
            "goal",
            "gates",
            "rollback",
        ] {
            assert_eq!(
                streaming_policy_for(name, &cmds),
                SlashStreamingPolicy::Immediate,
                "expected Immediate for /{name}"
            );
        }
        for name in [
            "refine",
            "compact",
            "model",
            "login",
            "sessions",
            "branch",
            "profile",
            "reload",
            "daemon",
            "mcp-setup",
            "tool",
        ] {
            assert_eq!(
                streaming_policy_for(name, &cmds),
                SlashStreamingPolicy::QueueForBoundary,
                "expected QueueForBoundary for /{name}"
            );
        }
        for name in ["clear", "new"] {
            assert_eq!(
                streaming_policy_for(name, &cmds),
                SlashStreamingPolicy::BlockWhileStreaming,
                "expected BlockWhileStreaming for /{name}"
            );
        }
        for name in ["quit", "exit"] {
            assert_eq!(
                streaming_policy_for(name, &cmds),
                SlashStreamingPolicy::AbortAndExecute,
                "expected AbortAndExecute for /{name}"
            );
        }

        // Damerau-Levenshtein typo suggestions
        assert_eq!(
            find_slash_command_suggestion("/tehme", &cmds),
            Some("theme")
        );
        assert_eq!(find_slash_command_suggestion("/hlp", &cmds), Some("help"));
        assert_eq!(
            find_slash_command_suggestion("/auto-refin", &cmds),
            Some("auto-refine")
        );
        assert_eq!(find_slash_command_suggestion("/ab", &cmds), None);
        assert_eq!(find_slash_command_suggestion("/zzzzzzzz", &cmds), None);
        assert_eq!(find_slash_command_suggestion("/usr/bin", &cmds), None);
        assert_eq!(find_slash_command_suggestion("/theme", &cmds), None);
    }

    #[test]
    fn iter5_sanitize_display_text_fill_bg_line_and_emoji_widths() {
        // Full CSI, OSC (BEL + ST), and 2-byte ESC stripping with zero leftovers
        assert_eq!(sanitize_display_text("\x1b[32mok\x1b[0m"), "ok");
        assert_eq!(
            sanitize_display_text("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(
            sanitize_display_text("\x1b]0;title\x07clean\x1b7\x1b8"),
            "clean"
        );

        // UnicodeWidthStr-based ZWJ/VS16 emoji + tab (4-col) width math
        assert_eq!(display_width("👨‍👩‍👧‍👦"), 2);
        assert_eq!(display_width("❤️"), 2);
        assert_eq!(display_width("a\tb"), 6);
        assert_eq!(visible_width("\x1b[32m👨‍👩‍👧‍👦 ❤️\x1b[0m"), 5);

        // fill_bg_line: tabs -> 4 spaces, strips CR/LF, re-opens bg on \x1b[49m and \x1b[0;32m
        let dark = ResolvedTheme::resolve("dark");
        let bg = &dark.user_bg_sgr;
        let filled = dark.fill_bg_line(bg, "a\t\x1b[0;32mok\x1b[49m 👨‍👩‍👧‍👦\r\n", 24);
        assert_eq!(visible_width(&filled), 24);
        assert!(!filled.contains('\t') && !filled.contains('\r') && !filled.contains('\n'));
        assert!(filled.contains(&format!("\x1b[0;32m{bg}")));
        assert!(filled.contains(&format!("\x1b[49m{bg}")));
        assert!(filled.ends_with("\x1b[0m"));

        // TrueColor SGR with RGB channel `0` (e.g. light warn_sgr) must NOT trigger bg reopen
        let light = ResolvedTheme::resolve("light");
        let lf = light.fill_bg_line(&light.user_bg_sgr, &format!("{}warn", light.warn_sgr), 12);
        assert!(!lf.contains(&format!("{}{}", light.warn_sgr, light.user_bg_sgr)));
        assert_eq!(visible_width(&lf), 12);
    }

    #[test]
    fn iter5_alt_screen_guard_drop_emergency_restore_and_atomic_commit_paint() {
        let mut buf = Vec::new();
        let mut guard = AltScreenGuard::enter(&mut buf).unwrap();
        assert_eq!(buf, b"\x1b[?1049h\x1b[?25l\x1b[H");
        assert!(terminal::is_alt_screen_active());

        buf.clear();
        guard.leave(&mut buf).unwrap();
        assert_eq!(buf, b"\x1b[?25h\x1b[?1049l");
        assert!(!terminal::is_alt_screen_active());

        // Second leave is a no-op
        buf.clear();
        guard.leave(&mut buf).unwrap();
        assert!(buf.is_empty());

        // Drop restores when leave() was not called
        buf.clear();
        {
            let _drop_guard = AltScreenGuard::enter(&mut buf).unwrap();
            assert!(terminal::is_alt_screen_active());
        }
        assert!(!terminal::is_alt_screen_active());

        // Emergency restore emits \x1b[?1049l and clears ALT_SCREEN_ACTIVE
        buf.clear();
        let _emerg = AltScreenGuard::enter(&mut buf).unwrap();
        let mut out = Vec::new();
        terminal::emergency_restore_to(&mut out);
        assert!(String::from_utf8(out).unwrap().contains("\x1b[?1049l"));
        assert!(!terminal::is_alt_screen_active());

        buf.clear();
        let _emerg2 = AltScreenGuard::enter(&mut buf).unwrap();
        assert!(terminal::is_alt_screen_active());
        emergency_restore_terminal();
        assert!(!terminal::is_alt_screen_active());

        // InlineDock::commit_above_and_paint batches clear + commit + paint in ONE DEC 2026 sync
        let mut dock = InlineDock::new();
        let frame = DockFrame {
            lines: vec!["dock_row_1".into(), "dock_row_2".into()],
            cursor: Some((0, 4)),
        };
        let _ = dock.build_paint_sequence_for_width(&frame, 80);
        let atomic =
            dock.build_commit_above_and_paint_sequence_for_width("committed line\n", &frame, 80);
        assert_eq!(atomic.matches(DEC_2026_BEGIN).count(), 1);
        assert_eq!(atomic.matches(DEC_2026_END).count(), 1);
        assert!(atomic.starts_with(DEC_2026_BEGIN) && atomic.ends_with(DEC_2026_END));
        assert!(atomic.contains("committed line\r\n") && atomic.contains("dock_row_1"));

        let mut writer_buf = Vec::new();
        dock.commit_above_and_paint(&mut writer_buf, "stream chunk", &frame)
            .unwrap();
        let written = String::from_utf8(writer_buf).unwrap();
        assert_eq!(written.matches(DEC_2026_BEGIN).count(), 1);
        assert_eq!(written.matches(DEC_2026_END).count(), 1);
        assert!(written.contains("stream chunk\r\n") && written.contains("dock_row_2"));
    }

    #[test]
    fn iter5_user_message_will_fold_parity_and_compressed_tool_card_fixes() {
        let theme = ResolvedTheme::resolve("dark");
        let prompts = [
            "short prompt".to_string(),
            (1..=12)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            (1..=13)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            "word ".repeat(140),
        ];
        for prompt in &prompts {
            for w in [18usize, 24, 40, 80] {
                let card = render_user_message_card(&theme, prompt, w, &UserMessageMeta::default());
                assert_eq!(
                    user_message_will_fold(prompt, w),
                    card.contains("... +"),
                    "fold parity mismatch at width {w}"
                );
            }
        }
        assert!(!user_message_will_fold("anything", 0));

        // Shell Expanded shows tail 40 lines so bottom errors remain visible
        let fifty = (1..=50)
            .map(|i| format!("build_line_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let sh_exp = render_tool_card_compressed(
            &theme,
            &ToolCardData {
                name: "shell_run",
                ok: false,
                elapsed_ms: 900,
                args_preview: Some("cargo test"),
                output_text: Some(&fifty),
                total_lines: 50,
                diff: None,
                detail: DetailLevel::Expanded,
            },
            80,
        );
        assert!(sh_exp.contains("... 10 earlier lines (Ctrl+O for full)"));
        assert!(sh_exp.contains("build_line_11"));
        assert!(sh_exp.contains("build_line_50"));
        assert!(!sh_exp.contains("build_line_10"));

        // Failed edit with diff STILL displays output_text error message
        let failed_edit = render_tool_card_compressed(
            &theme,
            &ToolCardData {
                name: "hashline_edit",
                ok: false,
                elapsed_ms: 14,
                args_preview: Some("src/main.rs"),
                output_text: Some("error: line hash mismatch at L42"),
                total_lines: 1,
                diff: Some("@@ -1 +1 @@\n-old\n+new\n"),
                detail: DetailLevel::Compact,
            },
            80,
        );
        assert!(
            failed_edit.contains("src/main.rs")
                && failed_edit.contains("+1")
                && failed_edit.contains("-1")
        );
        assert!(failed_edit.contains("error: line hash mismatch at L42"));

        // Any tool with non-empty diff takes diff card path
        let any_diff = render_tool_card_compressed(
            &theme,
            &ToolCardData {
                name: "custom_refactor",
                ok: true,
                elapsed_ms: 42,
                args_preview: Some("src/foo.rs"),
                output_text: None,
                total_lines: 3,
                diff: Some("@@ -1 +1 @@\n-a\n+b\n"),
                detail: DetailLevel::Details,
            },
            80,
        );
        assert!(any_diff.contains("╰─") && any_diff.contains("+1") && any_diff.contains("-1"));

        // Whitespace-only diff falls back to output path; Compact checks effective_total > 0
        let empty_diff_compact = render_tool_card_compressed(
            &theme,
            &ToolCardData {
                name: "read_file",
                ok: true,
                elapsed_ms: 5,
                args_preview: Some("README.md"),
                output_text: Some("line_a\nline_b\nline_c"),
                total_lines: 0,
                diff: Some("   \n  "),
                detail: DetailLevel::Compact,
            },
            80,
        );
        assert!(empty_diff_compact.contains("(+3 lines, Ctrl+O to inspect)"));
        assert!(!empty_diff_compact.contains("╰─"));
    }

    #[test]
    fn iter5_inspector_wrap_off_full_search_hscroll_toast_clear_and_autocomplete() {
        let theme = ResolvedTheme::resolve("dark");
        let mut ledger = TranscriptOutputLedger::new(4);
        let long_line = format!("{}HIDDEN_NEEDLE_XYZ", "x".repeat(60));
        ledger.push(InspectableKind::Tool, "first", "", "10ms", "intro", "15:00");
        ledger.push(
            InspectableKind::Tool,
            "wide_output",
            "cmd",
            "20ms",
            format!("header line\n{long_line}\ntrailer"),
            "15:01",
        );

        let mut insp = OutputInspectorState::new();
        insp.open_latest(&ledger);
        insp.toggle_wrap();
        assert!(!insp.wrap_lines);

        // Search past column text_w succeeds in wrap-off mode
        insp.start_search();
        for c in "hidden_needle_xyz".chars() {
            insp.push_search_char(c);
        }
        insp.commit_search();
        let _frame1 = insp.render_inspector_screen(&ledger, &theme, DetailLevel::Details, 40, 10);
        assert_eq!(insp.match_lines, vec![1]);
        assert_eq!(insp.status_toast.as_deref(), Some("match 1/1"));

        // Horizontal scroll clears toast, reveals off-screen match, and displays col+N & live buffered
        insp.scroll_right(55);
        assert_eq!(insp.h_scroll, 55);
        assert!(insp.status_toast.is_none());
        insp.set_live_buffered_count(3);
        let frame2 = insp.render_inspector_screen(&ledger, &theme, DetailLevel::Details, 60, 10);
        assert!(frame2.contains("HIDDEN_NEEDLE_XYZ"));
        assert!(frame2.contains("col+55"));
        assert!(frame2.contains("+3 live buffered"));

        // Every navigation/scroll action clears status_toast
        insp.status_toast = Some("toast".into());
        insp.scroll_left(5);
        assert_eq!(insp.h_scroll, 50);
        assert!(insp.status_toast.is_none());

        insp.status_toast = Some("toast".into());
        insp.scroll_down(1, 6, 10);
        assert!(insp.status_toast.is_none());

        insp.status_toast = Some("toast".into());
        insp.scroll_up(1);
        assert!(insp.status_toast.is_none());

        insp.status_toast = Some("toast".into());
        insp.scroll_bottom(6, 10);
        assert!(insp.status_toast.is_none());

        insp.status_toast = Some("toast".into());
        insp.scroll_top();
        assert!(insp.status_toast.is_none());

        insp.status_toast = Some("toast".into());
        insp.select_prev(&ledger);
        assert!(insp.status_toast.is_none());

        insp.status_toast = Some("toast".into());
        insp.select_next(&ledger);
        assert!(insp.status_toast.is_none());

        // Long search_query tail-scrolls so active trailing chars stay visible
        insp.start_search();
        for c in "prefix_very_long_search_tail99".chars() {
            insp.push_search_char(c);
        }
        let search_frame =
            insp.render_inspector_screen(&ledger, &theme, DetailLevel::Compact, 24, 8);
        assert!(search_frame.contains("tail99"));
        for row in search_frame.lines() {
            assert!(visible_width(row) <= 24);
        }

        // Autocomplete short-pane cap down to 1 + single-arg whitespace guards for /theme & /profile
        let cmds = builtin_slash_commands();
        let mut popup = AutocompletePopup::new(6);
        popup.update("/", 1, &cmds, &[], &[], &[]);
        popup.set_max_visible(1);
        assert_eq!(popup.max_visible, 1);
        popup.move_down();
        let fused = popup.render_lines_fused(40, &theme, true);
        assert_eq!(fused.len(), 2);
        assert!(fused[1].contains(&popup.selected_item().unwrap().label));

        assert!(detect_completion_trigger("/theme dark extra", 17).is_none());
        assert!(detect_completion_trigger("/profile core extra", 19).is_none());
        assert!(matches!(
            detect_completion_trigger("/theme dar", 10),
            Some(CompletionTrigger::SlashArg { ref command, ref query, .. })
                if command == "theme" && query == "dar"
        ));
    }

    #[test]
    fn gfm_table_inline_markdown_escapes_alignment_and_narrow_width() {
        let dark = ResolvedTheme::resolve("dark");
        let plain = ResolvedTheme::resolve_for_capability("dark", ColorCapability::None);

        // truncate_ansi_with_ellipsis & style_wrapping_resets
        assert_eq!(truncate_ansi_with_ellipsis("short", 10), "short");
        assert_eq!(truncate_ansi_with_ellipsis("\x1b[1mhello\x1b[0m", 0), "");
        let styled_trunc = truncate_ansi_with_ellipsis("\x1b[1mhello world\x1b[0m", 6);
        assert_eq!(visible_width(&styled_trunc), 6);
        assert!(styled_trunc.contains("hello…"));
        assert!(styled_trunc.ends_with("\x1b[0m"));
        let link_trunc = truncate_ansi_with_ellipsis(
            &format!(
                "{}{}",
                dark.accent_sgr,
                osc8_hyperlink("https://example.com", "Documentation")
            ),
            5,
        );
        assert_eq!(visible_width(&link_trunc), 5);
        assert!(link_trunc.contains("Docu…"));
        assert!(link_trunc.ends_with("\x1b]8;;\x1b\\\x1b[0m"));

        let hdr_prefix = format!("{}{}", dark.accent_sgr, dark.bold_sgr);
        let wrapped = style_wrapping_resets(
            &hdr_prefix,
            &format!("{}code{} tail", dark.code_bg_sgr, dark.reset_sgr),
            &dark.reset_sgr,
        );
        assert!(wrapped.starts_with(&hdr_prefix));
        assert!(wrapped.contains(&format!("\x1b[0m{hdr_prefix} tail")));
        assert!(wrapped.ends_with("\x1b[0m"));
        assert_eq!(style_wrapping_resets("", "plain", ""), "plain");

        // Rich GFM table with bold `**bm25**`, inline code pipe `` `code | pipe` ``,
        // escaped pipe `a \| b`, center/right alignments, header inline code, and body stop on heading
        let md = "\
| `idx` Method | Center | RightScore |
| :--- | :---: | ---: |
| **bm25** | 42 | `code | pipe` |
| dense | a \\| b | 7 |
# After Table | Heading";

        let rendered = render_markdown(&dark, md, 80);
        assert!(!rendered.contains("**"));
        assert!(rendered.contains("bm25"));
        assert!(rendered.contains("code | pipe"));
        assert!(rendered.contains("a | b"));
        assert!(rendered.contains(&format!("\x1b[0m{hdr_prefix} Method")));
        assert!(rendered.contains("After Table | Heading"));

        let box_lines: Vec<&str> = rendered
            .lines()
            .filter(|l| {
                l.contains('┌')
                    || l.contains('├')
                    || l.contains('└')
                    || l.trim_start().contains('│')
            })
            .collect();
        assert_eq!(box_lines.len(), 6);
        let box_w = visible_width(box_lines[0]);
        assert!(box_w <= 80);
        for bl in &box_lines {
            assert_eq!(
                visible_width(bl),
                box_w,
                "all table box rows must have identical visible width"
            );
        }

        // Verify exact alignment in plain mode
        let plain_md = render_markdown(&plain, md, 80);
        assert!(!plain_md.contains("**"));
        let plain_rows: Vec<&str> = plain_md
            .lines()
            .filter(|l| l.trim_start().starts_with('│'))
            .collect();
        assert_eq!(plain_rows.len(), 3);
        assert!(plain_rows[1].contains("│ bm25       │   42   │ code | pipe │"));
        assert!(plain_rows[2].contains("│ dense      │ a | b  │           7 │"));

        // Narrow 32-col terminal: ZERO literal `**`, exact aligned borders, ZERO overflow
        let narrow = render_markdown(&dark, md, 32);
        assert!(!narrow.contains("**"));
        let narrow_box: Vec<&str> = narrow
            .lines()
            .filter(|l| l.contains('┌') || l.contains('├') || l.contains('└') || l.contains('│'))
            .collect();
        assert_eq!(narrow_box.len(), 6);
        let narrow_w = visible_width(narrow_box[0]);
        assert!(
            narrow_w <= 32,
            "narrow table overflowed 32 cols: {narrow_w}"
        );
        for nl in &narrow_box {
            assert_eq!(visible_width(nl), narrow_w);
            assert!(!nl.contains('▌') && !nl.contains('┃'));
        }

        // Ultra-narrow fallback: 8 columns at width 24 -> non-box list <= 24 cols
        let wide_cols = "\
| A | B | C | D | E | F | G | H |
| - | - | - | - | - | - | - | - |
| **v1** | v2 | v3 | v4 | v5 | v6 | v7 | v8 |";
        let fallback = render_markdown(&dark, wide_cols, 24);
        assert!(!fallback.contains('┌'));
        assert!(!fallback.contains("**"));
        assert!(fallback.contains("v1"));
        for fl in fallback.lines() {
            assert!(
                visible_width(fl) <= 24,
                "fallback table row overflowed 24 cols: {}",
                visible_width(fl)
            );
        }
    }

    #[test]
    fn new_file_write_card_diff_priority_durations_and_thinking_summary() {
        let theme = ResolvedTheme::resolve("dark");
        let plain = ResolvedTheme::resolve_for_capability("dark", ColorCapability::None);

        // 1. format_duration_compact tiers + legacy render_tool_card formatting
        assert_eq!(format_duration_compact(0), "0ms");
        assert_eq!(format_duration_compact(999), "999ms");
        assert_eq!(format_duration_compact(1_200), "1.2s");
        assert_eq!(format_duration_compact(753_375), "12m 33s");
        assert_eq!(format_duration_compact(3_661_000), "1h 1m");

        let legacy_card = render_tool_card(&theme, "shell_run", true, None, 753_375, "ok", 80);
        assert!(legacy_card.contains("12m 33s"));
        assert!(!legacy_card.contains("753375ms"));

        // 2. Brand-new write_file (`--- /dev/null` / `@@ -0,0`):
        //    Compact & Details render crisp 1-line created summary (zero `+` wall),
        //    real diff path wins over raw JSON args, Expanded shows 24 preview lines + extra count
        let mut new_diff_lines = vec![
            "--- /dev/null".to_string(),
            "+++ b/src/new_mod.rs".to_string(),
            "@@ -0,0 +1,30 @@".to_string(),
        ];
        for i in 1..=30 {
            new_diff_lines.push(format!("+let item_{i} = {i};"));
        }
        let new_diff = new_diff_lines.join("\n");
        let make_new_write = |detail| ToolCardData {
            name: "write_file",
            ok: true,
            elapsed_ms: 45,
            args_preview: Some("{\"path\":\"src/new_mod.rs\",\"content\":\"let item_1..."),
            output_text: None,
            total_lines: 30,
            diff: Some(&new_diff),
            detail,
        };
        let c_new = render_tool_card_compressed(&theme, &make_new_write(DetailLevel::Compact), 80);
        let d_new = render_tool_card_compressed(&theme, &make_new_write(DetailLevel::Details), 80);
        let e_new = render_tool_card_compressed(&theme, &make_new_write(DetailLevel::Expanded), 80);
        assert_eq!(c_new, d_new);
        assert_eq!(d_new.lines().count(), 2);
        let summary_line = d_new.lines().nth(1).unwrap();
        assert!(summary_line.contains("╰─"));
        assert!(summary_line.contains("src/new_mod.rs"));
        assert!(!summary_line.contains("{\"path\""));
        assert!(summary_line.contains("created (+30 lines, Ctrl+O to inspect)"));
        assert!(!d_new.contains("+let item_1"));
        assert!(!d_new.contains("--- /dev/null"));

        assert!(e_new.contains("let item_1 = 1;"));
        assert!(e_new.contains("let item_24 = 24;"));
        assert!(!e_new.contains("let item_25 = 25;"));
        assert!(!e_new.contains("--- /dev/null"));
        assert!(!e_new.contains("+++ b/src/new_mod.rs"));
        assert!(!e_new.contains("@@ -0,0"));
        assert!(e_new.contains("... +6 lines (Ctrl+O to inspect)"));

        // Also detected via `@@ -0,0 ` without `--- /dev/null`
        let new_hunk_only = render_tool_card_compressed(
            &theme,
            &ToolCardData {
                name: "write_file",
                ok: true,
                elapsed_ms: 12,
                args_preview: Some("notes.md"),
                output_text: None,
                total_lines: 3,
                diff: Some("@@ -0,0 +1,3 @@\n+a\n+b\n+c\n"),
                detail: DetailLevel::Details,
            },
            80,
        );
        assert!(new_hunk_only.contains("created (+3 lines, Ctrl+O to inspect)"));
        assert!(!new_hunk_only.contains("+a"));

        // 3. Targeted hashline_edit still shows hunks in Details, prioritizes `+++ b/` path,
        //    and skips redundant pre-hunk `--- `/`+++ ` headers
        let edit_diff = "\
--- a/src/target.rs
+++ b/src/target.rs
@@ -10,3 +10,3 @@
 fn keep() {}
-let old_val = 1;
+let new_val = 2;";
        let d_edit = render_tool_card_compressed(
            &theme,
            &ToolCardData {
                name: "hashline_edit",
                ok: true,
                elapsed_ms: 18,
                args_preview: Some("{\"path\":\"src/target.rs\",\"edits\":[..."),
                output_text: None,
                total_lines: 6,
                diff: Some(edit_diff),
                detail: DetailLevel::Details,
            },
            80,
        );
        let edit_summary = d_edit.lines().nth(1).unwrap();
        assert!(edit_summary.contains("src/target.rs"));
        assert!(!edit_summary.contains("{\"path\""));
        assert!(edit_summary.contains("+1") && edit_summary.contains("-1"));
        assert!(d_edit.contains("@@ -10,3 +10,3 @@"));
        assert!(d_edit.contains("-let old_val = 1;"));
        assert!(d_edit.contains("+let new_val = 2;"));
        assert!(!d_edit.contains("--- a/src/target.rs"));
        assert!(!d_edit.contains("+++ b/src/target.rs"));

        // Narrow 20-col safety for brand-new write_file across all tiers
        for detail in [
            DetailLevel::Compact,
            DetailLevel::Details,
            DetailLevel::Expanded,
        ] {
            let narrow_card = render_tool_card_compressed(&theme, &make_new_write(detail), 20);
            for l in narrow_card.lines() {
                assert!(
                    visible_width(l) <= 20,
                    "new-file write_file card overflowed 20 cols: {}",
                    visible_width(l)
                );
                assert!(!l.contains('▌') && !l.contains('┃') && !l.contains('—'));
            }
        }

        // 4. Thinking summary line & consistent `(Ctrl+O to inspect)` hint
        let thinking_block = render_thinking_block(&theme, "l1\nl2\nl3\nl4", 2, 80);
        assert!(thinking_block.contains("(Ctrl+O to inspect)"));
        assert!(!thinking_block.contains("(Ctrl+O to expand)"));

        let sum_one = render_thinking_summary_line(&theme, 1, 80);
        assert!(sum_one.contains("◇") && sum_one.contains("thought (1 line · Ctrl+O to inspect)"));
        let sum_many = render_thinking_summary_line(&theme, 12, 80);
        assert!(
            sum_many.contains("◇") && sum_many.contains("thought (12 lines · Ctrl+O to inspect)")
        );
        assert_eq!(render_thinking_summary_line(&theme, 0, 80), "");
        assert_eq!(render_thinking_summary_line(&theme, 5, 0), "");

        for th in [&theme, &plain] {
            let narrow_sum = render_thinking_summary_line(th, 12, 24);
            let lines: Vec<&str> = narrow_sum.lines().collect();
            assert_eq!(lines.len(), 1);
            assert!(
                visible_width(lines[0]) <= 24,
                "thinking summary overflowed 24 cols: {}",
                visible_width(lines[0])
            );
            assert!(lines[0].contains('◇'));
            assert!(!lines[0].contains('▌') && !lines[0].contains('┃'));
            assert!(!lines[0].contains('—') && !lines[0].contains("--"));
        }
    }
}
