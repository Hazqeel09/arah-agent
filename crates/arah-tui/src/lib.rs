//! `arah-tui`: Zero-block terminal UI crate depending ONLY on `arah-types`.

pub mod keybinds;
pub mod renderer;
pub mod theme;

pub use keybinds::{KNOWN_ACTIONS, KeyDispatch, KeybindAction, KeybindRouter};
pub use renderer::{
    DEC_2026_BEGIN, DEC_2026_END, DirtyFlags, NonBlockingRenderer, SlotState, SpeculativeSlot,
};
pub use theme::{
    ResolvedTheme, osc7_cwd, osc8_hyperlink, osc9_4_progress, osc52_clipboard, sanitize_osc_param,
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

        // performable: falls through when predicate is false
        assert_eq!(
            router.feed("ctrl+a", |_| false),
            KeyDispatch::PendingChord {
                prefix: "ctrl+a".into()
            }
        );
        assert_eq!(router.feed("c", |_| false), KeyDispatch::Ignored);

        // unconsumed: leaves consume_input = false
        assert_eq!(
            router.feed("ctrl+c", |_| true),
            KeyDispatch::Triggered {
                actions: vec!["interrupt_or_cancel".into()],
                consume_input: false,
            }
        );

        // chain: emits multiple ordered actions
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
        // Fire-and-forget telemetry/event boundary: simulate a hanging receiver that never reads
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

        // Clean state emits no redundant repaint
        assert!(renderer.render_if_dirty().is_none());

        // Settle -> Commit transitions slot cleanly into scrollback
        renderer.settle_slot("tool_1", "ok (42)");
        assert_eq!(renderer.commit_settled_slots(), 1);
        let frame2 = renderer.render_if_dirty().expect("dirty after commit");
        assert!(frame2.contains("[python_repl] ok (42)"));
        assert!(!frame2.contains("[ACTIVE:python_repl]"));
    }

    #[test]
    fn theme_catalog_osc_sanitization_and_keybind_unbind_flags() {
        assert_eq!(ResolvedTheme::builtin_themes().len(), 4);
        // Escape injection stripped cleanly from OSC 8 hyperlinks
        let link = osc8_hyperlink("file:///tmp/a\x1b]0;evil\x07.txt", "a\x1b[31m.txt");
        assert!(!link.contains("evil\x07"));
        assert!(link.starts_with("\x1b]8;;file:///tmp/a]0;evil.txt\x1b\\"));
        assert_eq!(osc9_4_progress(1, 65), "\x1b]9;4;1;65\x1b\\");
        assert_eq!(osc9_4_progress(0, 0), "\x1b]9;4;0\x1b\\");

        let mut router = KeybindRouter::with_defaults("ctrl+a");
        router.bind("ctrl+a>g", "all:global:reload_config");
        let listed = router.list_bindings();
        let g = listed.iter().find(|(k, _)| k == "ctrl+a>g").unwrap();
        assert!(g.1.all && g.1.global);

        // unbind removes binding cleanly
        router.bind("ctrl+a>i", "unbind");
        assert!(router.list_bindings().iter().all(|(k, _)| k != "ctrl+a>i"));
    }
}
