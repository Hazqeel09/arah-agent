//! Live ranked fuzzy slash-command, argument, and `@file` autocomplete engine
//! modeled on `oh-my-pi` and `prime-agent` composer popups:
//! - Exact > prefix > word-boundary > substring > subsequence multi-token ranking (sorted BEFORE truncation!)
//! - Token-range replacement so trailing arguments (e.g. JSON args) are never wiped
//! - Exact-match / scheme-prefix loop prevention (`/tool <exact>`, `/vfs file://`)
//! - Right-border scrollbar thumb (`█`/`│`), `PageUp`/`PageDown`/`Home`/`End` navigation
//! - Live dim inline ghost argument hints (`ghost_arg_hint`)

use serde::{Deserialize, Serialize};

use crate::theme::{ResolvedTheme, display_width, truncate_to_width};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommandEntry {
    pub name: String,        // without leading '/', e.g. "login"
    pub args_hint: String,   // e.g. "[provider]" or "<name> [json]"
    pub category: String,    // e.g. "Auth", "Verify", "Session", "Tools", "System"
    pub description: String, // crisp 1-line summary
    pub takes_required_arg: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionCandidate {
    /// Text inserted into the replacement range (`[replace_start_char..cursor_char]`).
    pub insert_text: String,
    pub label: String,
    pub detail: String,
    pub description: String,
    pub category: String,
    pub execute_immediately: bool,
    pub score: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionTrigger {
    SlashCommand {
        query: String,
        token_start_char: usize,
    },
    SlashArg {
        command: String,
        query: String,
        token_start_char: usize,
    },
    FileMention {
        start_char: usize,
        query: String,
    },
}

impl CompletionTrigger {
    pub fn replace_start_char(&self) -> usize {
        match self {
            Self::SlashCommand {
                token_start_char, ..
            }
            | Self::SlashArg {
                token_start_char, ..
            } => *token_start_char,
            Self::FileMention { start_char, .. } => *start_char,
        }
    }
}

/// Complete built-in slash command catalog exposed immediately when typing `/`.
pub fn builtin_slash_commands() -> Vec<SlashCommandEntry> {
    vec![
        SlashCommandEntry {
            name: "login".into(),
            args_hint: "[provider|status|logout]".into(),
            category: "Auth".into(),
            description:
                "Connect provider (OpenRouter OAuth PKCE, Browser+Key, Local Ollama, Device Flow)"
                    .into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "model".into(),
            args_hint: "[model_id]".into(),
            category: "Auth".into(),
            description: "Discover and switch active LLM model interactively".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "profile".into(),
            args_hint: "[core|arah|demotic|arah-demotic]".into(),
            category: "System".into(),
            description: "Inspect or switch specialization profile".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "theme".into(),
            args_hint: "[dark|light|solarized-dark|high-contrast]".into(),
            category: "System".into(),
            description: "Switch TUI theme with live preview".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "doctor".into(),
            args_hint: "".into(),
            category: "Verify".into(),
            description:
                "Check config, credentials, Arah/Demotic venvs, Lean 4, DAG & GPU watchdog".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "inspect".into(),
            args_hint: "".into(),
            category: "Verify".into(),
            description: "Show loaded plugins, chains, tools, VFS schemes & monotonic guards"
                .into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "verify".into(),
            args_hint: "".into(),
            category: "Verify".into(),
            description: "Live Arah/Demotic verification dashboard (guards, isolation, Lean 4 & latest proof bundle)".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "gates".into(),
            args_hint: "".into(),
            category: "Verify".into(),
            description: "Inspect and approve/reject pending SQLite WAL Decision Gates interactively".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "guards".into(),
            args_hint: "".into(),
            category: "Verify".into(),
            description: "Show locked append-only monotonic security & scientific guards".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "proof".into(),
            args_hint: "[bundle.json]".into(),
            category: "Verify".into(),
            description: "Audit arah-pce-v1 proof-carrying execution bundles offline".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "tools".into(),
            args_hint: "[filter]".into(),
            category: "Tools".into(),
            description: "Search and pick any registered tool interactively".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "tool".into(),
            args_hint: "<name> [json_args]".into(),
            category: "Tools".into(),
            description: "Invoke any registered tool directly with JSON arguments".into(),
            takes_required_arg: true,
        },
        SlashCommandEntry {
            name: "vfs".into(),
            args_hint: "<uri>".into(),
            category: "Tools".into(),
            description:
                "Read internal VFS URI (file://, tape://, session://, arah://, demotic://)".into(),
            takes_required_arg: true,
        },
        SlashCommandEntry {
            name: "sessions".into(),
            args_hint: "".into(),
            category: "Session".into(),
            description: "Browse and switch workspace JSONL sessions interactively".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "branch".into(),
            args_hint: "[entry_id]".into(),
            category: "Session".into(),
            description: "Non-destructively branch active session head to an earlier entry".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "compact".into(),
            args_hint: "".into(),
            category: "Session".into(),
            description: "Preview Tape-safe observation masking & context compaction budget".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "refine".into(),
            args_hint: "<key> <value>".into(),
            category: "Session".into(),
            description: "Commit a verified ContinualHarness skill or guideline".into(),
            takes_required_arg: true,
        },
        SlashCommandEntry {
            name: "rollback".into(),
            args_hint: "<revision_id>".into(),
            category: "Session".into(),
            description: "Atomically roll back a ContinualHarness revision".into(),
            takes_required_arg: true,
        },
        SlashCommandEntry {
            name: "subagents".into(),
            args_hint: "".into(),
            category: "Tools".into(),
            description: "Inspect parallel child subagents & coalesced inbox".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "goal".into(),
            args_hint: "<objective|clear>".into(),
            category: "Session".into(),
            description: "Set or clear an active autonomous goal".into(),
            takes_required_arg: true,
        },
        SlashCommandEntry {
            name: "daemon".into(),
            args_hint: "".into(),
            category: "Remote".into(),
            description: "Start E2EE v2 remote daemon & issue a pairing token".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "reload".into(),
            args_hint: "".into(),
            category: "System".into(),
            description: "Hot-reload provider, profile & TUI settings from config.toml".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "clear".into(),
            args_hint: "".into(),
            category: "System".into(),
            description: "Clear terminal viewport".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "help".into(),
            args_hint: "".into(),
            category: "System".into(),
            description: "Show command reference and keybindings".into(),
            takes_required_arg: false,
        },
        SlashCommandEntry {
            name: "quit".into(),
            args_hint: "".into(),
            category: "System".into(),
            description: "Shut down workers cleanly and exit arah-agent".into(),
            takes_required_arg: false,
        },
    ]
}

/// Returns a subtle dim inline argument hint (like `oh-my-pi`'s composer hint) when
/// the user has typed `/cmd ` with no argument yet (e.g. `/tool ` -> `<name> [json_args]`).
pub fn ghost_arg_hint(text: &str, commands: &[SlashCommandEntry]) -> Option<String> {
    if text.contains('\n') {
        return None;
    }
    let after_slash = text.strip_prefix('/')?;
    if let Some((cmd, rest)) = after_slash.split_once(' ') {
        if rest.trim().is_empty() {
            let cmd_l = cmd.to_ascii_lowercase();
            let entry = commands.iter().find(|c| c.name == cmd_l)?;
            if !entry.args_hint.is_empty() {
                return Some(entry.args_hint.clone());
            }
        }
        return None;
    }
    None
}

/// Ranked fuzzy subsequence score (higher is better; `None` means no match).
/// Combines `oh-my-pi` tiering (exact > prefix > word-boundary > substring > subsequence)
/// with `prime-agent` multi-token AND matching.
pub fn fuzzy_score(candidate: &str, query: &str) -> Option<i32> {
    let q_trim = query.trim().to_ascii_lowercase();
    if q_trim.is_empty() {
        return Some(1);
    }
    let hay = candidate.to_ascii_lowercase();
    if hay == q_trim {
        return Some(10_000);
    }
    if hay.starts_with(&q_trim) {
        return Some(8_000 - (hay.len() as i32 - q_trim.len() as i32).min(500));
    }

    let mut total_score = 0i32;
    for token in q_trim.split_whitespace() {
        let token_score = single_token_fuzzy_score(&hay, token)?;
        total_score += token_score;
    }
    Some(total_score)
}

fn single_token_fuzzy_score(hay: &str, needle: &str) -> Option<i32> {
    if hay == needle {
        return Some(5_000);
    }
    if let Some(pos) = hay.find(needle) {
        let boundary_bonus = if pos == 0
            || hay
                .as_bytes()
                .get(pos.saturating_sub(1))
                .is_some_and(|b| matches!(*b, b'/' | b'_' | b'-' | b'.' | b' ' | b':'))
        {
            800
        } else {
            0
        };
        return Some(4_000 + boundary_bonus - (pos as i32 * 8).min(600));
    }

    let hay_chars: Vec<char> = hay.chars().collect();
    let needle_chars: Vec<char> = needle.chars().collect();
    let mut hi = 0usize;
    let mut last_match: Option<usize> = None;
    let mut score = 1_500i32;
    for &nc in &needle_chars {
        let mut found = None;
        while hi < hay_chars.len() {
            if hay_chars[hi] == nc {
                found = Some(hi);
                hi += 1;
                break;
            }
            hi += 1;
        }
        let pos = found?;
        if pos == 0 || matches!(hay_chars[pos - 1], '/' | '_' | '-' | '.' | ' ' | ':') {
            score += 90;
        }
        if let Some(prev) = last_match {
            let gap = pos.saturating_sub(prev + 1);
            if gap == 0 {
                score += 65;
            } else {
                score -= (gap as i32 * 18).min(360);
            }
        } else {
            score -= (pos as i32 * 5).min(200);
        }
        last_match = Some(pos);
    }
    Some(score.max(10))
}

/// Detects whether the current composer text up to cursor triggers `/` command,
/// `/cmd <arg>`, or `@file` autocomplete (including inside `(@file)` or `[@file]`).
pub fn detect_completion_trigger(text: &str, cursor_char: usize) -> Option<CompletionTrigger> {
    let prefix: String = text.chars().take(cursor_char).collect();
    let is_first_line = !prefix.contains('\n');

    if is_first_line && let Some(after_slash) = prefix.strip_prefix('/') {
        if let Some((cmd, rest)) = after_slash.split_once(char::is_whitespace) {
            let cmd_clean = cmd.trim().to_ascii_lowercase();
            if !cmd_clean.is_empty()
                && matches!(
                    cmd_clean.as_str(),
                    "tool" | "vfs" | "theme" | "profile" | "login"
                )
            {
                let leading_ws = rest.chars().take_while(|c| c.is_whitespace()).count();
                let arg_query = &rest[rest
                    .char_indices()
                    .nth(leading_ws)
                    .map(|(b, _)| b)
                    .unwrap_or(rest.len())..];
                let token_start_char = 1 + cmd.chars().count() + 1 + leading_ws;

                // For `/vfs file://path` once `://` is already present, close scheme completion so
                // pressing Enter submits instead of looping!
                if cmd_clean == "vfs" && arg_query.contains("://") {
                    return None;
                }
                if cmd_clean == "tool" && arg_query.contains(char::is_whitespace) {
                    return None;
                }
                if cmd_clean == "login" && arg_query.contains(char::is_whitespace) {
                    return None;
                }
                return Some(CompletionTrigger::SlashArg {
                    command: cmd_clean,
                    query: arg_query.to_string(),
                    token_start_char,
                });
            }
            return None;
        }
        return Some(CompletionTrigger::SlashCommand {
            query: after_slash.to_string(),
            token_start_char: 0,
        });
    }

    // Check for `@path` token ending at cursor (allows whitespace, `(`, `[`, `,` before `@`)
    let chars: Vec<char> = prefix.chars().collect();
    let mut i = chars.len();
    while i > 0 {
        let c = chars[i - 1];
        if c == '@' {
            let prev_ok = i == 1
                || chars[i - 2].is_whitespace()
                || matches!(chars[i - 2], '(' | '[' | '{' | ',' | ':');
            if prev_ok {
                let query: String = chars[i..].iter().collect();
                return Some(CompletionTrigger::FileMention {
                    start_char: i - 1,
                    query,
                });
            }
            return None;
        }
        if c.is_whitespace() {
            return None;
        }
        i -= 1;
    }
    None
}

/// Interactive dropdown popup state holding ranked candidates & scroll window.
#[derive(Debug, Clone)]
pub struct AutocompletePopup {
    pub trigger: Option<CompletionTrigger>,
    pub items: Vec<CompletionCandidate>,
    pub selected: usize,
    pub scroll_offset: usize,
    pub max_visible: usize,
    pub dismissed_for_text: Option<String>,
}

impl Default for AutocompletePopup {
    fn default() -> Self {
        Self::new(8)
    }
}

impl AutocompletePopup {
    pub fn new(max_visible: usize) -> Self {
        Self {
            trigger: None,
            items: Vec::new(),
            selected: 0,
            scroll_offset: 0,
            max_visible: max_visible.clamp(3, 14),
            dismissed_for_text: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.trigger.is_some() && !self.items.is_empty()
    }

    pub fn dismiss(&mut self, current_text: &str) {
        self.trigger = None;
        self.items.clear();
        self.selected = 0;
        self.scroll_offset = 0;
        self.dismissed_for_text = Some(current_text.to_string());
    }

    pub fn close(&mut self) {
        self.trigger = None;
        self.items.clear();
        self.selected = 0;
        self.scroll_offset = 0;
    }

    pub fn move_up(&mut self) {
        if self.items.is_empty() {
            return;
        }
        if self.selected == 0 {
            self.selected = self.items.len() - 1;
        } else {
            self.selected -= 1;
        }
        self.ensure_selected_visible();
    }

    pub fn move_down(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.items.len();
        self.ensure_selected_visible();
    }

    pub fn page_up(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = self.selected.saturating_sub(self.max_visible);
        self.ensure_selected_visible();
    }

    pub fn page_down(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = (self.selected + self.max_visible).min(self.items.len() - 1);
        self.ensure_selected_visible();
    }

    pub fn move_home(&mut self) {
        self.selected = 0;
        self.ensure_selected_visible();
    }

    pub fn move_end(&mut self) {
        if !self.items.is_empty() {
            self.selected = self.items.len() - 1;
            self.ensure_selected_visible();
        }
    }

    pub fn selected_item(&self) -> Option<&CompletionCandidate> {
        self.items.get(self.selected)
    }

    /// Returns `true` when the user has already typed the exact selected candidate
    /// (prevents double-Enter traps on `/tool arah_director_rank`!).
    pub fn exact_query_matches_selected(&self) -> bool {
        let Some(sel) = self.selected_item() else {
            return false;
        };
        match &self.trigger {
            Some(CompletionTrigger::SlashArg { query, .. }) => {
                !query.is_empty() && query.eq_ignore_ascii_case(&sel.label)
            }
            Some(CompletionTrigger::SlashCommand { query, .. }) => {
                !query.is_empty()
                    && format!("/{query}").eq_ignore_ascii_case(&sel.label)
                    && sel.execute_immediately
            }
            _ => false,
        }
    }

    fn ensure_selected_visible(&mut self) {
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + self.max_visible {
            self.scroll_offset = self.selected + 1 - self.max_visible;
        }
    }

    /// Recomputes candidates from slash commands + dynamic tool/VFS/theme/file providers.
    /// Always sorts ALL ranked matches BEFORE capping so exact matches are never dropped!
    pub fn update(
        &mut self,
        full_text: &str,
        cursor_char: usize,
        commands: &[SlashCommandEntry],
        tools: &[(String, String, String)],
        vfs_schemes: &[String],
        file_candidates: &[String],
    ) {
        if self.dismissed_for_text.as_deref() == Some(full_text) {
            return;
        }
        self.dismissed_for_text = None;

        let Some(trigger) = detect_completion_trigger(full_text, cursor_char) else {
            self.close();
            return;
        };

        let mut ranked: Vec<CompletionCandidate> = match &trigger {
            CompletionTrigger::SlashCommand { query, .. } => {
                let mut out = Vec::new();
                for cmd in commands {
                    let name_score = fuzzy_score(&cmd.name, query);
                    let desc_score = if name_score.is_none() && query.trim().len() >= 3 {
                        fuzzy_score(&cmd.description, query).map(|s| s / 4)
                    } else {
                        None
                    };
                    if let Some(score) = name_score.or(desc_score) {
                        out.push(CompletionCandidate {
                            insert_text: if cmd.takes_required_arg {
                                format!("/{} ", cmd.name)
                            } else {
                                format!("/{}", cmd.name)
                            },
                            label: format!("/{}", cmd.name),
                            detail: cmd.args_hint.clone(),
                            description: cmd.description.clone(),
                            category: cmd.category.clone(),
                            execute_immediately: !cmd.takes_required_arg,
                            score,
                        });
                    }
                }
                out
            }
            CompletionTrigger::SlashArg { command, query, .. } => match command.as_str() {
                "tool" => tools
                    .iter()
                    .filter_map(|(name, plugin, desc)| {
                        let s = fuzzy_score(name, query)
                            .or_else(|| fuzzy_score(desc, query).map(|v| v / 4))?;
                        Some(CompletionCandidate {
                            insert_text: format!("{name} "),
                            label: name.clone(),
                            detail: format!("[{plugin}]"),
                            description: desc.clone(),
                            category: plugin.clone(),
                            execute_immediately: false,
                            score: s,
                        })
                    })
                    .collect(),
                "vfs" => vfs_schemes
                    .iter()
                    .filter_map(|scheme| {
                        let uri = format!("{scheme}://");
                        let s = fuzzy_score(&uri, query)?;
                        let desc = match scheme.as_str() {
                            "file" => "Read workspace file via VFS",
                            "tape" => "Inspect live TapeStore slot (tape://list or tape://<uid>)",
                            "session" => "Inspect spilled SessionStore blob (session://blob/<sha>)",
                            "arah" => "Read Arah journal & proof bundles (arah://bundles)",
                            "demotic" => "Inspect Demotic toolbox metadata",
                            _ => "Plugin-provided VFS scheme",
                        };
                        Some(CompletionCandidate {
                            insert_text: uri.clone(),
                            label: uri,
                            detail: "vfs".into(),
                            description: desc.into(),
                            category: "VFS".into(),
                            execute_immediately: false,
                            score: s,
                        })
                    })
                    .collect(),
                "theme" => ResolvedTheme::builtin_themes()
                    .into_iter()
                    .filter_map(|th| {
                        let s = fuzzy_score(&th.name, query)?;
                        Some(CompletionCandidate {
                            insert_text: th.name.clone(),
                            label: th.name.clone(),
                            detail: th.mode.clone(),
                            description: format!("Switch terminal theme to '{}'", th.name),
                            category: "Theme".into(),
                            execute_immediately: true,
                            score: s,
                        })
                    })
                    .collect(),
                "profile" => [
                    ("core", "Standalone verification-first bare harness"),
                    ("arah", "Arah OS-isolated Author/Verifier + MCP + Director"),
                    (
                        "demotic",
                        "Demotic 85-tool toolbox + 38 theorems + SHA-256 oracles",
                    ),
                    (
                        "arah-demotic",
                        "Combined Arah + Demotic + Proof-Carrying Execution",
                    ),
                ]
                .into_iter()
                .filter_map(|(name, desc)| {
                    let s = fuzzy_score(name, query)?;
                    Some(CompletionCandidate {
                        insert_text: name.into(),
                        label: name.into(),
                        detail: "profile".into(),
                        description: desc.into(),
                        category: "Profile".into(),
                        execute_immediately: true,
                        score: s,
                    })
                })
                .collect(),
                "login" => [
                    (
                        "status",
                        "Inspect saved credentials & active provider health",
                        true,
                    ),
                    (
                        "logout",
                        "Remove a saved provider credential interactively",
                        true,
                    ),
                    (
                        "openrouter",
                        "Connect or switch to OpenRouter (OAuth PKCE)",
                        true,
                    ),
                    ("deepseek", "Connect or switch to DeepSeek", true),
                    ("anthropic", "Connect or switch to Anthropic Claude", true),
                    ("openai", "Connect or switch to OpenAI", true),
                    ("gemini", "Connect or switch to Google Gemini", true),
                    ("ollama", "Connect or switch to local Ollama", true),
                ]
                .into_iter()
                .filter_map(|(sub, desc, exec)| {
                    let s = fuzzy_score(sub, query)?;
                    Some(CompletionCandidate {
                        insert_text: sub.into(),
                        label: sub.into(),
                        detail: "auth".into(),
                        description: desc.into(),
                        category: "Auth".into(),
                        execute_immediately: exec,
                        score: s,
                    })
                })
                .collect(),
                _ => Vec::new(),
            },
            CompletionTrigger::FileMention { query, .. } => file_candidates
                .iter()
                .filter_map(|path| {
                    // Bonus when query matches filename itself (like `prime-agent` ranking)
                    let fname = path.rsplit('/').next().unwrap_or(path);
                    let fname_score = fuzzy_score(fname, query).map(|s| s + 2_000);
                    let path_score = fuzzy_score(path, query);
                    let depth_penalty = (path.matches('/').count() as i32) * 15;
                    let best = fname_score.into_iter().chain(path_score).max()?;
                    Some(CompletionCandidate {
                        insert_text: format!("@{path} "),
                        label: format!("@{path}"),
                        detail: "file".into(),
                        description: "Attach workspace file context".into(),
                        category: "File".into(),
                        execute_immediately: false,
                        score: best - depth_penalty,
                    })
                })
                .collect(),
        };

        let is_empty_query = match &trigger {
            CompletionTrigger::SlashCommand { query, .. }
            | CompletionTrigger::SlashArg { query, .. }
            | CompletionTrigger::FileMention { query, .. } => query.trim().is_empty(),
        };
        if !is_empty_query {
            ranked.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
        }
        // Truncate AFTER sorting so exact matches in large repos are NEVER discarded!
        if matches!(trigger, CompletionTrigger::FileMention { .. }) {
            ranked.truncate(40);
        }

        let trigger_changed = self.trigger.as_ref() != Some(&trigger);
        let prev_label = self.selected_item().map(|i| i.label.clone());
        self.trigger = Some(trigger);
        self.items = ranked;
        if !trigger_changed
            && let Some(prev) = prev_label
            && let Some(idx) = self.items.iter().position(|i| i.label == prev)
        {
            self.selected = idx;
        } else {
            self.selected = 0;
        }
        self.scroll_offset = 0;
        self.ensure_selected_visible();
    }

    /// Renders the live popup panel cleanly width-clamped down to 16 columns, with
    /// right-border scrollbar thumb (`█` / `│`) when scrollable.
    pub fn render_lines(&self, width: usize, theme: &ResolvedTheme) -> Vec<String> {
        if !self.is_open() || width < 16 {
            return Vec::new();
        }
        let inner_w = width.saturating_sub(2);
        let visible_count = self.items.len().min(self.max_visible);
        let end = (self.scroll_offset + visible_count).min(self.items.len());
        let header_title = match &self.trigger {
            Some(CompletionTrigger::SlashCommand { .. }) => "Commands",
            Some(CompletionTrigger::SlashArg { command, .. }) => match command.as_str() {
                "tool" => "Tools",
                "vfs" => "VFS Schemes",
                "theme" => "Themes",
                "profile" => "Profiles",
                "login" => "Sign-In Options",
                _ => "Options",
            },
            Some(CompletionTrigger::FileMention { .. }) => "Workspace Files (@attach)",
            None => "Options",
        };
        let counter = format!("{}/{}", self.selected + 1, self.items.len());
        let enter_verb = if self.selected_item().is_some_and(|i| i.execute_immediately) {
            "Enter run"
        } else {
            "Enter complete"
        };
        let hint = if inner_w >= 50 {
            format!("↑↓ navigate · Tab complete · {enter_verb} · Esc close")
        } else {
            "↑↓ · Tab · Enter".to_string()
        };

        let mut lines = Vec::with_capacity(visible_count + 2);
        let left_meta = format!(" {header_title} ({counter}) ");
        let right_meta = format!(" {hint} ");
        let lw = display_width(&left_meta);
        let rw = display_width(&right_meta);
        let top_rule = if lw + rw + 2 <= inner_w {
            let fill = "─".repeat(inner_w - lw - rw);
            format!(
                "{}{}{}{}{}",
                theme.paint(&theme.border_sgr, "╭"),
                theme.paint(&theme.muted_sgr, &left_meta),
                theme.paint(&theme.border_sgr, &fill),
                theme.paint(&theme.dim_sgr, &right_meta),
                theme.paint(&theme.border_sgr, "╮"),
            )
        } else {
            let truncated = truncate_to_width(&left_meta, inner_w);
            let pad = "─".repeat(inner_w.saturating_sub(display_width(&truncated)));
            format!(
                "{}{}{}{}",
                theme.paint(&theme.border_sgr, "╭"),
                theme.paint(&theme.muted_sgr, &truncated),
                theme.paint(&theme.border_sgr, &pad),
                theme.paint(&theme.border_sgr, "╮"),
            )
        };
        lines.push(top_rule);

        // Safe column cap so `3 + max_label_col <= inner_w` even on 16-col terminals!
        let max_possible_label = inner_w.saturating_sub(3).max(4);
        let max_label_col = self.items[self.scroll_offset..end]
            .iter()
            .map(|c| {
                let mut w = display_width(&c.label);
                if !c.detail.is_empty() && inner_w >= 54 {
                    w += 1 + display_width(&c.detail).min(18);
                }
                w
            })
            .max()
            .unwrap_or(8)
            .min((inner_w / 2).max(10))
            .min(max_possible_label);

        let scrollable = self.items.len() > visible_count;
        let thumb_pos = if scrollable && visible_count > 0 {
            let max_off = self.items.len().saturating_sub(visible_count).max(1);
            (self.scroll_offset * (visible_count.saturating_sub(1))) / max_off
        } else {
            0
        };

        for (offset, item) in self.items[self.scroll_offset..end].iter().enumerate() {
            let abs_idx = self.scroll_offset + offset;
            let is_sel = abs_idx == self.selected;
            let marker = if is_sel { "▸" } else { " " };
            let raw_left = if !item.detail.is_empty() && inner_w >= 54 {
                format!("{} {}", item.label, truncate_to_width(&item.detail, 18))
            } else {
                item.label.clone()
            };
            let left_trimmed = truncate_to_width(&raw_left, max_label_col);
            let left_pad = max_label_col.saturating_sub(display_width(&left_trimmed));

            let desc_budget = inner_w.saturating_sub(3 + max_label_col + 2);
            let desc_trimmed = if desc_budget >= 8 {
                truncate_to_width(&item.description, desc_budget)
            } else {
                String::new()
            };
            let used = 3
                + display_width(&left_trimmed)
                + left_pad
                + if desc_trimmed.is_empty() {
                    0
                } else {
                    2 + display_width(&desc_trimmed)
                };
            let right_pad = inner_w.saturating_sub(used);

            let spaces_left = " ".repeat(left_pad);
            let spaces_right = " ".repeat(right_pad);
            let desc_part = if desc_trimmed.is_empty() {
                String::new()
            } else {
                format!("  {desc_trimmed}")
            };
            let row_body = if is_sel {
                format!(
                    "{} {}{}{marker} {left_trimmed}{spaces_left}{}{}{}{desc_part}{spaces_right}{}",
                    theme.selection_bg_sgr,
                    theme.accent_sgr,
                    theme.bold_sgr,
                    theme.reset_sgr,
                    theme.selection_bg_sgr,
                    theme.fg_sgr,
                    theme.reset_sgr
                )
            } else {
                let desc_colored = if desc_trimmed.is_empty() {
                    String::new()
                } else {
                    format!("  {}{desc_trimmed}", theme.muted_sgr)
                };
                format!(
                    " {}{marker} {}{left_trimmed}{spaces_left}{desc_colored}{spaces_right}{}",
                    theme.accent_sgr, theme.fg_sgr, theme.reset_sgr
                )
            };

            let right_border = if scrollable && offset == thumb_pos {
                theme.paint(&theme.accent_sgr, "█")
            } else {
                theme.paint(&theme.border_sgr, "│")
            };

            lines.push(format!(
                "{}{}{}",
                theme.paint(&theme.border_sgr, "│"),
                row_body,
                right_border
            ));
        }

        lines.push(theme.paint(&theme.border_sgr, &format!("╰{}╯", "─".repeat(inner_w))));
        lines
    }
}
