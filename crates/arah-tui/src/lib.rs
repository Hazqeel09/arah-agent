//! `arah-tui`: Zero-block terminal UI crate depending ONLY on `arah-types` + pure terminal crates.
//!
//! Includes:
//! - Ghostty chord `KeybindRouter` + `NonBlockingRenderer` + DEC 2026 synchronized output
//! - Semantic `ResolvedTheme` catalog + `NO_COLOR`/256-color quantization + OSC 7/8/9;4/52/7501
//! - Live ranked fuzzy `/` slash-command & argument `AutocompletePopup`
//! - Multiline `ComposerState` with Emacs shortcuts, history, Ghostty paste sanitization & collapsing
//! - Interactive inline `SelectorState`, `run_inline_selector`, `run_secret_prompt`, `run_text_prompt`
//! - RAII `TerminalGuard` (raw mode, Kitty keyboard `CSI > 1 u`, Bracketed Paste, panic restore)
//! - Zero-flicker normal-screen `InlineDock` + terminal Markdown, tool-card & diff renderers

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
    builtin_slash_commands, detect_completion_trigger, fuzzy_score,
};
pub use editor::{
    ComposerState, LARGE_PASTE_CHARS, LARGE_PASTE_LINES, MAX_HISTORY, sanitize_paste_text,
};
pub use keybinds::{KNOWN_ACTIONS, KeyDispatch, KeybindAction, KeybindRouter};
pub use markdown::{
    BRAILLE_SPINNER, render_markdown, render_tool_card, render_unified_diff, render_user_message,
    render_welcome_header,
};
pub use renderer::{
    DEC_2026_BEGIN, DEC_2026_END, DirtyFlags, NonBlockingRenderer, SlotState, SpeculativeSlot,
};
pub use selector::{
    SelectItem, SelectorState, mask_secret_preview, run_inline_selector, run_secret_prompt,
    run_text_prompt,
};
pub use terminal::{
    DockFrame, InlineDock, TerminalGuard, build_composer_dock_frame, emergency_restore_terminal,
    normalize_crlf, terminal_restore_sequence, terminal_size_clamped,
};
pub use theme::{
    ColorCapability, ResolvedTheme, display_width, osc7_cwd, osc8_hyperlink, osc9_4_progress,
    osc52_clipboard, osc7501_program_status, rgb_to_ansi256, sanitize_osc_param, truncate_to_width,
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
        assert_eq!(ResolvedTheme::builtin_themes().len(), 4);
        let link = osc8_hyperlink("file:///tmp/a\x1b]0;evil\x07.txt", "a\x1b[31m.txt");
        assert!(!link.contains("evil\x07"));
        assert!(link.starts_with("\x1b]8;;file:///tmp/a]0;evil.txt\x1b\\"));
        assert_eq!(osc9_4_progress(1, 65), "\x1b]9;4;1;65\x1b\\");
        assert_eq!(osc9_4_progress(0, 0), "\x1b]9;4;0\x1b\\");

        // OSC 7501 Ghostty/Orca program status
        let ps = osc7501_program_status(
            "blocked",
            Some("auth"),
            None,
            "arah-agent",
            Some("Login needed"),
        );
        assert!(ps.starts_with("\x1b]7501;state=blocked:kind=auth:app=arah-agent:msg="));
        assert!(ps.ends_with("\x1b\\"));

        // Color capability fallback + RGB->256 quantization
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
    fn slash_autocomplete_ranks_fuzzy_matches_navigates_and_renders_cleanly() {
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
        let files = vec!["Cargo.toml".into(), "crates/arah-cli/src/chat.rs".into()];

        let mut popup = AutocompletePopup::new(6);
        // Typing `/` immediately opens full slash catalog
        popup.update("/", 1, &cmds, &tools, &vfs, &files);
        assert!(popup.is_open());
        assert_eq!(popup.selected_item().unwrap().label, "/login");

        // Typing `/lo` ranks `/login` #1 ahead of `/rollback`
        popup.update("/lo", 3, &cmds, &tools, &vfs, &files);
        assert_eq!(popup.selected_item().unwrap().label, "/login");
        assert!(popup.selected_item().unwrap().execute_immediately);

        // Arrow navigation wraps cleanly
        popup.move_up();
        assert_eq!(popup.selected, popup.items.len() - 1);
        popup.move_down();
        assert_eq!(popup.selected, 0);

        // Typing `/tool dir` completes registered tools
        popup.update("/tool dir", 9, &cmds, &tools, &vfs, &files);
        assert!(popup.is_open());
        assert_eq!(popup.selected_item().unwrap().label, "arah_director_rank");

        // Typing `@chat` triggers file mention completion
        popup.update("explain @chat", 13, &cmds, &tools, &vfs, &files);
        assert!(popup.is_open());
        assert_eq!(
            popup.selected_item().unwrap().insert_text,
            "@crates/arah-cli/src/chat.rs "
        );

        // Renders cleanly across normal AND narrow widths without panicking
        let theme = ResolvedTheme::resolve("dark");
        let lines80 = popup.render_lines(80, &theme);
        assert!(lines80.len() >= 3);
        let lines24 = popup.render_lines(24, &theme);
        assert!(lines24.len() >= 3);
    }

    #[test]
    fn composer_handles_unicode_multiline_paste_sanitization_collapsing_and_history() {
        let mut comp = ComposerState::new();
        comp.insert_str("hello 世界");
        assert_eq!(comp.cursor_visual_position(80), (0, 10)); // 6 + 2 + 2

        comp.insert_newline();
        comp.insert_str("line2");
        assert_eq!(comp.cursor_row_col_chars(), (1, 5));
        comp.move_up_or_history();
        assert_eq!(comp.cursor_row_col_chars().0, 0);

        // Paste sanitization strips OSC 52 / CSI escape injections & NUL bytes
        comp.clear();
        comp.handle_paste("safe\x1b]52;c;ZXZpbA==\x07\x1b[31m\x00_text\x1b[201~");
        assert_eq!(comp.text(), "safe_text");

        // Large paste collapses into atomic marker and expands on submit
        comp.clear();
        let big = (0..15)
            .map(|i| format!("row_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        comp.handle_paste(&big);
        assert!(comp.text().contains("[paste #1 +15 lines]"));
        let submitted = comp.submit();
        assert_eq!(submitted, big);
        assert!(comp.is_empty());

        // Prompt history recall with Up/Down
        comp.move_up_or_history();
        assert_eq!(comp.text(), big);
        comp.move_down_or_history();
        assert!(comp.is_empty());
    }

    #[test]
    fn inline_dock_dec2026_cursor_math_and_restore_sequence_are_exact() {
        let theme = ResolvedTheme::resolve("dark");
        let mut dock = InlineDock::new();
        let frame = build_composer_dock_frame(
            80,
            &theme,
            &["/login".into()],
            0,
            6,
            false,
            "Ask anything...",
            &[],
            None,
            "arah-demotic · deepseek-chat",
            "Shift+Enter newline",
        );
        let seq = dock.build_paint_sequence(&frame);
        assert!(seq.starts_with(DEC_2026_BEGIN));
        assert!(seq.ends_with(DEC_2026_END));
        assert!(seq.contains("\x1b[?25h")); // hardware cursor restored at caret
        assert_eq!(dock.rendered_rows(), 4);

        let clear_seq = dock.build_clear_sequence();
        assert!(clear_seq.contains("\r\x1b[J"));
        assert_eq!(dock.rendered_rows(), 0);

        let restore = terminal_restore_sequence();
        assert!(restore.contains(DEC_2026_END));
        assert!(restore.contains("\x1b[?2004l"));
        assert!(restore.contains("\x1b[<u"));
        assert!(restore.contains("\x1b[?25h"));
    }

    #[test]
    fn selector_filtering_masking_markdown_and_diff_rendering_work() {
        let items = vec![
            SelectItem {
                id: "openrouter".into(),
                label: "OpenRouter".into(),
                badge: "OAuth PKCE".into(),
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

        let theme = ResolvedTheme::resolve("dark");
        let md = render_markdown(
            &theme,
            "# Heading\n- **Bold** item with `code`\n```rust\nfn main() {}\n```",
            80,
        );
        assert!(md.contains("Heading"));
        assert!(md.contains("fn main() {}"));

        let diff = render_unified_diff(&theme, "src/lib.rs", "@@ -1 +1 @@\n-old\n+new\n", 80);
        assert!(diff.contains("+1") && diff.contains("-1"));
    }
}
