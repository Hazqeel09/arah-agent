//! Ghostty-grade chord `KeybindRouter` (`ctrl+a>i`, `performable:`, `unconsumed:`, `chain:`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const KNOWN_ACTIONS: &[(&str, &str)] = &[
    (
        "toggle_inspector",
        "Toggle live plugin/tape/guard inspector panel",
    ),
    (
        "show_tape_graph",
        "Display active TapeGraphIR slots and verification receipt",
    ),
    (
        "show_remote_status",
        "Show E2EE v2 daemon status and connected peer count",
    ),
    (
        "compact_context",
        "Run Tape-safe non-destructive context compaction",
    ),
    (
        "reload_config",
        "Reload configuration files and keybinds without restarting",
    ),
    (
        "interrupt_or_cancel",
        "Cancel active streaming turn or tool batch",
    ),
    ("save_state", "Checkpoint SQLite WAL and SessionStore state"),
    ("quit", "Shut down workers cleanly and exit"),
    (
        "unbind",
        "Remove any existing binding for the specified chord",
    ),
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeybindAction {
    pub action: String,
    pub performable: bool,
    pub unconsumed: bool,
    pub all: bool,
    pub global: bool,
    pub chain: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyDispatch {
    PendingChord {
        prefix: String,
    },
    Triggered {
        actions: Vec<String>,
        consume_input: bool,
    },
    Ignored,
}

#[derive(Debug, Default)]
pub struct KeybindRouter {
    bindings: BTreeMap<Vec<String>, KeybindAction>,
    pending_chord: Vec<String>,
}

impl KeybindRouter {
    pub fn with_defaults(leader: &str) -> Self {
        let mut r = Self::default();
        let l = leader.trim().to_ascii_lowercase();
        r.bind(&format!("{l}>i"), "toggle_inspector");
        r.bind(&format!("{l}>t"), "show_tape_graph");
        r.bind(&format!("{l}>r"), "show_remote_status");
        r.bind(&format!("{l}>c"), "performable:compact_context");
        r.bind(&format!("{l}>shift+r"), "reload_config");
        r.bind(&format!("{l}>q"), "quit");
        r.bind("ctrl+c", "unconsumed:interrupt_or_cancel");
        r
    }

    /// Binds a chord sequence like `"ctrl+a>i"` to a Ghostty-style prefixed action
    /// (`performable:`, `unconsumed:`, `all:`, `global:`, `chain:a+b`, or `unbind`).
    pub fn bind(&mut self, chord_expr: &str, action_expr: &str) {
        let seq: Vec<String> = chord_expr
            .split('>')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if seq.is_empty() {
            return;
        }
        let mut rest = action_expr.trim();
        if rest.eq_ignore_ascii_case("unbind") {
            self.bindings.remove(&seq);
            return;
        }
        let mut performable = false;
        let mut unconsumed = false;
        let mut all = false;
        let mut global = false;
        loop {
            if let Some(after) = rest.strip_prefix("performable:") {
                performable = true;
                rest = after.trim();
            } else if let Some(after) = rest.strip_prefix("unconsumed:") {
                unconsumed = true;
                rest = after.trim();
            } else if let Some(after) = rest.strip_prefix("all:") {
                all = true;
                rest = after.trim();
            } else if let Some(after) = rest.strip_prefix("global:") {
                global = true;
                rest = after.trim();
            } else {
                break;
            }
        }
        let chain = if let Some(chained) = rest.strip_prefix("chain:") {
            chained
                .split('+')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            vec![rest.to_string()]
        };

        self.bindings.insert(
            seq,
            KeybindAction {
                action: rest.to_string(),
                performable,
                unconsumed,
                all,
                global,
                chain,
            },
        );
    }

    /// Feeds one key event (e.g. `"ctrl+a"`, then `"i"`) and checks `can_perform` for
    /// `performable:` guards so unperformable chords fall through gracefully.
    pub fn feed<F>(&mut self, key: &str, can_perform: F) -> KeyDispatch
    where
        F: Fn(&str) -> bool,
    {
        let normalized = key.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return KeyDispatch::Ignored;
        }
        self.pending_chord.push(normalized);

        if let Some(binding) = self.bindings.get(&self.pending_chord).cloned() {
            self.pending_chord.clear();
            if binding.performable && !binding.chain.iter().all(|a| can_perform(a)) {
                return KeyDispatch::Ignored;
            }
            return KeyDispatch::Triggered {
                actions: binding.chain,
                consume_input: !binding.unconsumed,
            };
        }

        let is_prefix = self
            .bindings
            .keys()
            .any(|k| k.len() > self.pending_chord.len() && k.starts_with(&self.pending_chord));
        if is_prefix {
            return KeyDispatch::PendingChord {
                prefix: self.pending_chord.join(">"),
            };
        }

        self.pending_chord.clear();
        KeyDispatch::Ignored
    }

    /// Returns all registered keybind chords and their parsed actions (for Ghostty `+list-keybinds`).
    pub fn list_bindings(&self) -> Vec<(String, KeybindAction)> {
        self.bindings
            .iter()
            .map(|(seq, act)| (seq.join(">"), act.clone()))
            .collect()
    }

    /// Returns `true` if any active binding (other than bare `ctrl+c`) begins with `token`,
    /// allowing custom non-leader `[tui.keybinds]` chords to trigger cleanly.
    pub fn has_binding_starting_with(&self, token: &str) -> bool {
        let norm = token.trim().to_ascii_lowercase();
        if norm.is_empty() || norm == "ctrl+c" {
            return false;
        }
        self.bindings
            .keys()
            .any(|seq| seq.first().is_some_and(|first| first == &norm))
    }
}
