//! Live ranked fuzzy slash-command, argument, and `@file` autocomplete engine
//! modeled on `oh-my-pi` and `prime-agent` composer popups:
//! - Exact > prefix > word-boundary > substring > subsequence multi-token ranking (sorted BEFORE truncation!)
//! - Token-range replacement so trailing arguments (e.g. JSON args) are never wiped
//! - Exact-match / scheme-prefix loop prevention (`/tool <exact>`, `/vfs file://`)
//! - Right-border scrollbar thumb (`█`/`│`), `PageUp`/`PageDown`/`Home`/`End` navigation
//! - Live dim inline ghost argument hints (`ghost_arg_hint`)

use serde::{Deserialize, Serialize};

use crate::theme::{ResolvedTheme, display_width, truncate_to_width};

/// Execution policy for a slash command submitted while an LLM turn is actively streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlashStreamingPolicy {
    /// Safe read-only or UI-state command: execute immediately even mid-stream.
    #[default]
    Immediate,
    /// Session-mutating or interactive command: queue until the active turn boundary.
    QueueForBoundary,
    /// Destructive viewport/session reset: block while streaming and ask user to cancel first.
    BlockWhileStreaming,
    /// Explicit shutdown command (`/quit`, `/exit`): abort stream and execute immediately.
    AbortAndExecute,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommandEntry {
    pub name: String,        // without leading '/', e.g. "login"
    pub args_hint: String,   // e.g. "[provider]" or "<name> [json]"
    pub category: String,    // e.g. "Auth", "Verify", "Session", "Tools", "System"
    pub description: String, // crisp 1-line summary
    pub takes_required_arg: bool,
    #[serde(default)]
    pub streaming_policy: SlashStreamingPolicy,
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
    SkillMention {
        start_char: usize,
        query: String,
    },
    TapeAnchor {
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
            Self::FileMention { start_char, .. }
            | Self::SkillMention { start_char, .. }
            | Self::TapeAnchor { start_char, .. } => *start_char,
        }
    }
}

/// Guards `/` slash popup against Unix paths like `/usr/local/bin` or `/home/user` (modeled on `t3code` `isPathWord`).
pub fn is_path_word(after_slash: &str) -> bool {
    let trimmed = after_slash.trim_start();
    if trimmed.contains('/') {
        return true;
    }
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "usr" | "etc" | "var" | "tmp" | "home" | "opt" | "bin" | "dev" | "proc" | "sys" | "mnt"
    )
}

/// Guards `$` skill popup against currency amounts like `$100` or `$42.50` (modeled on `t3code` `isCurrencyAmountQuery`).
pub fn is_currency_amount_query(query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return false;
    }
    q.chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || c == '.')
        && q.chars().all(|c| {
            c.is_ascii_digit() || matches!(c, '.' | ',' | '_' | 'k' | 'K' | 'm' | 'M' | 'b' | 'B')
        })
}

/// Complete built-in slash command catalog exposed immediately when typing `/`.
pub fn builtin_slash_commands() -> Vec<SlashCommandEntry> {
    vec![
        SlashCommandEntry {
            name: "login".into(),
            args_hint: "[provider|status|logout]".into(),
            category: "Auth".into(),
            description:
                "Connect subscription (Antigravity/Codex/Kimi/Claude BYOS), OpenRouter PKCE, or API key"
                    .into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::QueueForBoundary,
        },
        SlashCommandEntry {
            name: "model".into(),
            args_hint: "[model_id]".into(),
            category: "Auth".into(),
            description: "Discover and switch active LLM model interactively".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::QueueForBoundary,
        },
        SlashCommandEntry {
            name: "effort".into(),
            args_hint: "[off|low|medium|high|max]".into(),
            category: "Auth".into(),
            description: "Set reasoning / thinking effort level (also Shift+Tab)".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "mcp-setup".into(),
            args_hint: "[antigravity|claude|codex|kimi]".into(),
            category: "Auth".into(),
            description: "Install arah-agent MCP bridge + Arah skill into Antigravity, Claude, Codex, or Kimi".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::QueueForBoundary,
        },
        SlashCommandEntry {
            name: "profile".into(),
            args_hint: "[core|arah|demotic|arah-demotic]".into(),
            category: "System".into(),
            description: "Inspect or switch specialization profile".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::QueueForBoundary,
        },
        SlashCommandEntry {
            name: "tier".into(),
            args_hint: "[auto|frontier|guided]".into(),
            category: "System".into(),
            description: "Switch FreeHand adaptive harness tier (frontier lean vs guided scaffold)"
                .into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "theme".into(),
            args_hint: "[dark|oled|light|solarized-dark|high-contrast]".into(),
            category: "System".into(),
            description: "Switch TUI theme with live preview".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "doctor".into(),
            args_hint: "".into(),
            category: "Verify".into(),
            description:
                "Check config, credentials, Arah/Demotic venvs, Lean 4, DAG & GPU watchdog".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "inspect".into(),
            args_hint: "".into(),
            category: "Verify".into(),
            description: "Show loaded plugins, chains, tools, VFS schemes & monotonic guards"
                .into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "verify".into(),
            args_hint: "".into(),
            category: "Verify".into(),
            description: "Live Arah/Demotic verification dashboard (guards, isolation, Lean 4 & latest proof bundle)".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "gates".into(),
            args_hint: "".into(),
            category: "Verify".into(),
            description: "Inspect and approve/reject pending SQLite WAL Decision Gates interactively".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "guards".into(),
            args_hint: "".into(),
            category: "Verify".into(),
            description: "Show locked append-only monotonic security & scientific guards".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "proof".into(),
            args_hint: "[bundle.json]".into(),
            category: "Verify".into(),
            description: "Audit arah-pce-v1 proof-carrying execution bundles offline".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "tools".into(),
            args_hint: "[filter]".into(),
            category: "Tools".into(),
            description: "Search and pick any registered tool interactively".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "tool".into(),
            args_hint: "<name> [json_args]".into(),
            category: "Tools".into(),
            description: "Invoke any registered tool directly with JSON arguments".into(),
            takes_required_arg: true,
            streaming_policy: SlashStreamingPolicy::QueueForBoundary,
        },
        SlashCommandEntry {
            name: "vfs".into(),
            args_hint: "<uri>".into(),
            category: "Tools".into(),
            description:
                "Read internal VFS URI (file://, tape://, session://, arah://, demotic://)".into(),
            takes_required_arg: true,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "diff".into(),
            args_hint: "[path]".into(),
            category: "Tools".into(),
            description: "Inspect workspace git diff & recent Hashline edits with syntax colors".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "copy".into(),
            args_hint: "[last|code|diff]".into(),
            category: "Tools".into(),
            description: "Copy last assistant response, code block, or diff to clipboard (OSC 52 + native)".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "context".into(),
            args_hint: "".into(),
            category: "Session".into(),
            description: "Inspect structured context-window tree breakdown & token budget".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "new".into(),
            args_hint: "".into(),
            category: "Session".into(),
            description: "Start a fresh JSONL session and clear viewport".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::BlockWhileStreaming,
        },
        SlashCommandEntry {
            name: "sessions".into(),
            args_hint: "".into(),
            category: "Session".into(),
            description: "Browse and switch workspace JSONL sessions interactively".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::QueueForBoundary,
        },
        SlashCommandEntry {
            name: "branch".into(),
            args_hint: "[entry_id]".into(),
            category: "Session".into(),
            description: "Non-destructively branch active session head to an earlier entry".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::QueueForBoundary,
        },
        SlashCommandEntry {
            name: "compact".into(),
            args_hint: "".into(),
            category: "Session".into(),
            description: "Run Tape-safe context compaction and save summary checkpoint".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::QueueForBoundary,
        },
        SlashCommandEntry {
            name: "refine".into(),
            args_hint: "<key> <value>".into(),
            category: "Session".into(),
            description: "Commit a verified ContinualHarness skill or guideline".into(),
            takes_required_arg: true,
            streaming_policy: SlashStreamingPolicy::QueueForBoundary,
        },
        SlashCommandEntry {
            name: "auto-refine".into(),
            args_hint: "[on|off|status|passes <n>|verifier <cmd>]".into(),
            category: "Session".into(),
            description: "Configure autonomous post-turn self-refinement & verifier commands".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "rollback".into(),
            args_hint: "<revision_id>".into(),
            category: "Session".into(),
            description: "Atomically roll back a ContinualHarness revision".into(),
            takes_required_arg: true,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "subagents".into(),
            args_hint: "".into(),
            category: "Tools".into(),
            description: "Inspect parallel child subagents & coalesced inbox".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "goal".into(),
            args_hint: "<objective>|status|pause|resume|clear".into(),
            category: "Session".into(),
            description:
                "Drive a durable multi-round autonomous goal (/goal <objective>|status|pause|resume|clear)"
                    .into(),
            takes_required_arg: true,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "swarm".into(),
            args_hint: "<goal>|status|board|post|diff|merge|stop".into(),
            category: "Session".into(),
            description:
                "Run or manage a multi-agent stigmergic swarm (/swarm <goal>|status|board|post|diff|merge|stop)"
                    .into(),
            takes_required_arg: true,
            streaming_policy: SlashStreamingPolicy::QueueForBoundary,
        },
        SlashCommandEntry {
            name: "daemon".into(),
            args_hint: "".into(),
            category: "Remote".into(),
            description: "Start E2EE v2 remote daemon & issue a pairing token".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::QueueForBoundary,
        },
        SlashCommandEntry {
            name: "reload".into(),
            args_hint: "".into(),
            category: "System".into(),
            description: "Hot-reload provider, profile & TUI settings from config.toml".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::QueueForBoundary,
        },
        SlashCommandEntry {
            name: "clear".into(),
            args_hint: "".into(),
            category: "System".into(),
            description: "Clear terminal viewport".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::BlockWhileStreaming,
        },
        SlashCommandEntry {
            name: "hotkeys".into(),
            args_hint: "".into(),
            category: "System".into(),
            description: "Show active Ghostty chords & composer keyboard shortcuts".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "help".into(),
            args_hint: "".into(),
            category: "System".into(),
            description: "Show command reference and keybindings".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::Immediate,
        },
        SlashCommandEntry {
            name: "quit".into(),
            args_hint: "".into(),
            category: "System".into(),
            description: "Shut down workers cleanly and exit arah-agent".into(),
            takes_required_arg: false,
            streaming_policy: SlashStreamingPolicy::AbortAndExecute,
        },
    ]
}

/// Resolves the active streaming policy for a slash command name (with or without leading `/`).
pub fn streaming_policy_for(name: &str, commands: &[SlashCommandEntry]) -> SlashStreamingPolicy {
    let clean = name.trim().trim_start_matches('/').to_ascii_lowercase();
    if clean == "exit" {
        return SlashStreamingPolicy::AbortAndExecute;
    }
    commands
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(&clean))
        .map_or(SlashStreamingPolicy::QueueForBoundary, |c| {
            c.streaming_policy
        })
}

/// Suggests the closest valid slash command for a typo using Optimal String Alignment
/// (Damerau-Levenshtein) distance `<= 2` (minimum token length `>= 3`) so mistyped commands
/// like `/tehme` during streaming are caught instead of routed as LLM steering prose.
pub fn find_slash_command_suggestion<'a>(
    typed: &str,
    commands: &'a [SlashCommandEntry],
) -> Option<&'a str> {
    let raw = typed.trim().trim_start_matches('/');
    if raw.is_empty() || is_path_word(raw) {
        return None;
    }
    let token = raw
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let typed_chars: Vec<char> = token.chars().collect();
    if typed_chars.len() < 3 {
        return None;
    }
    if commands.iter().any(|c| c.name.eq_ignore_ascii_case(&token)) {
        return None;
    }

    let mut best: Option<(usize, usize, &'a str)> = None;
    for cmd in commands {
        let cand_chars: Vec<char> = cmd.name.to_ascii_lowercase().chars().collect();
        let dist = damerau_levenshtein(&typed_chars, &cand_chars);
        if dist == 0 || dist > 2 {
            continue;
        }
        let len_diff = typed_chars.len().abs_diff(cand_chars.len());
        let key = (dist, len_diff, cmd.name.as_str());
        if best.is_none_or(|cur| key < cur) {
            best = Some(key);
        }
    }
    best.map(|(_, _, name)| name)
}

fn damerau_levenshtein(a: &[char], b: &[char]) -> usize {
    let m = a.len();
    let n = b.len();
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for (i, row) in dp.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(dp[i - 2][j - 2] + 1);
            }
            dp[i][j] = best;
        }
    }
    dp[m][n]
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
                    "tool"
                        | "vfs"
                        | "theme"
                        | "tier"
                        | "profile"
                        | "login"
                        | "effort"
                        | "mcp-setup"
                        | "copy"
                        | "refine"
                        | "auto-refine"
                        | "goal"
                        | "swarm"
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
                if matches!(
                    cmd_clean.as_str(),
                    "tool"
                        | "login"
                        | "effort"
                        | "mcp-setup"
                        | "copy"
                        | "tier"
                        | "theme"
                        | "profile"
                        | "auto-refine"
                        | "goal"
                        | "swarm"
                ) && arg_query.contains(char::is_whitespace)
                {
                    return None;
                }
                if cmd_clean == "refine" && arg_query.contains(char::is_whitespace) {
                    let arg_l = arg_query.to_ascii_lowercase();
                    let still_auto_sub = arg_l
                        .strip_prefix("auto ")
                        .is_some_and(|tail| !tail.contains(char::is_whitespace));
                    if !still_auto_sub {
                        return None;
                    }
                }
                return Some(CompletionTrigger::SlashArg {
                    command: cmd_clean,
                    query: arg_query.to_string(),
                    token_start_char,
                });
            }
            return None;
        }
        if is_path_word(after_slash) {
            return None;
        }
        return Some(CompletionTrigger::SlashCommand {
            query: after_slash.to_string(),
            token_start_char: 0,
        });
    }

    // Check for `@path`, `$skill`, or `#anchor` token ending at cursor
    let chars: Vec<char> = prefix.chars().collect();
    let mut i = chars.len();
    while i > 0 {
        let c = chars[i - 1];
        if matches!(c, '@' | '$' | '#') {
            let prev_ok = i == 1
                || chars[i - 2].is_whitespace()
                || matches!(chars[i - 2], '(' | '[' | '{' | ',' | ':');
            if !prev_ok {
                return None;
            }
            let query: String = chars[i..].iter().collect();
            return match c {
                '@' => Some(CompletionTrigger::FileMention {
                    start_char: i - 1,
                    query,
                }),
                '$' => {
                    if is_currency_amount_query(&query) {
                        None
                    } else {
                        Some(CompletionTrigger::SkillMention {
                            start_char: i - 1,
                            query,
                        })
                    }
                }
                '#' => Some(CompletionTrigger::TapeAnchor {
                    start_char: i - 1,
                    query,
                }),
                _ => None,
            };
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
            max_visible: max_visible.clamp(1, 20),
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

    pub fn ensure_selected_visible(&mut self) {
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + self.max_visible {
            self.scroll_offset = self.selected + 1 - self.max_visible;
        }
    }

    /// Updates `max_visible` safely and keeps `selected` strictly inside the visible scroll window.
    pub fn set_max_visible(&mut self, max_vis: usize) {
        self.max_visible = max_vis.clamp(1, 20);
        self.ensure_selected_visible();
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
                            "arah" => "Read Arah v1.2.0 journal, procedures, prediction_cache & bundles",
                            "demotic" => "Read Demotic v0.15.0 capabilities, poses, ledger, theorems & oracles",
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
                "tier" => [
                    ("auto", "Auto-select frontier vs guided based on active model"),
                    ("frontier", "FreeHand lean prompt, progressive tool search & self-editable context"),
                    ("guided", "Full structured tool catalog & automatic compaction"),
                ]
                .into_iter()
                .filter_map(|(name, desc)| {
                    let s = fuzzy_score(name, query)?;
                    Some(CompletionCandidate {
                        insert_text: name.into(),
                        label: name.into(),
                        detail: "tier".into(),
                        description: desc.into(),
                        category: "Tier".into(),
                        execute_immediately: true,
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
                    ("arah", "Arah v1.2.0: 36 MCP tools, Author/Verifier, kernel verifier & zero-SGD"),
                    (
                        "demotic",
                        "Demotic v0.15.0: 98 tools, 56 Lean-4 proofs & 14 SHA-256 oracles",
                    ),
                    (
                        "arah-demotic",
                        "Combined Arah v1.2.0 + Demotic v0.15.0 + Proof-Carrying Execution",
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
                        "antigravity",
                        "Use your Google Antigravity subscription (official agy acp + MCP)",
                        true,
                    ),
                    (
                        "codex",
                        "Use your ChatGPT Plus/Pro subscription (official codex app-server + MCP)",
                        true,
                    ),
                    (
                        "kimi",
                        "Use your Kimi Code subscription (official kimi acp + MCP)",
                        true,
                    ),
                    (
                        "claude",
                        "Claude Code CLI / MCP bridge (or ANTHROPIC_API_KEY)",
                        true,
                    ),
                    (
                        "openrouter",
                        "Connect or switch to OpenRouter (1-click OAuth PKCE)",
                        true,
                    ),
                    ("deepseek", "Connect or switch to DeepSeek API", true),
                    ("anthropic", "Connect or switch to Anthropic API", true),
                    ("openai", "Connect or switch to OpenAI API", true),
                    ("gemini", "Connect or switch to Google Gemini API", true),
                    ("ollama", "Connect or switch to local Ollama", true),
                    (
                        "status",
                        "Inspect saved credentials, BYOS CLIs & active provider health",
                        true,
                    ),
                    (
                        "logout",
                        "Remove a saved provider credential interactively",
                        true,
                    ),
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
                "effort" => [
                    ("off", "Disable explicit reasoning/thinking effort override"),
                    ("low", "Fast lightweight reasoning (2K thinking budget)"),
                    ("medium", "Balanced reasoning depth (8K thinking budget)"),
                    ("high", "Deep analytical reasoning (16K thinking budget)"),
                    ("max", "Maximum reasoning depth (32K thinking budget)"),
                ]
                .into_iter()
                .filter_map(|(lvl, desc)| {
                    let s = fuzzy_score(lvl, query)?;
                    Some(CompletionCandidate {
                        insert_text: lvl.into(),
                        label: lvl.into(),
                        detail: "effort".into(),
                        description: desc.into(),
                        category: "Auth".into(),
                        execute_immediately: true,
                        score: s,
                    })
                })
                .collect(),
                "mcp-setup" => [
                    (
                        "antigravity",
                        "Write .agents/mcp_config.json + Arah SKILL.md for Antigravity subscription",
                    ),
                    (
                        "claude",
                        "Write .mcp.json + Arah guidance for native Claude Code",
                    ),
                    (
                        "codex",
                        "Print & configure Codex CLI mcp_servers.arah_agent",
                    ),
                    (
                        "kimi",
                        "Configure Kimi Code MCP bridge for arah-agent tools",
                    ),
                ]
                .into_iter()
                .filter_map(|(target, desc)| {
                    let s = fuzzy_score(target, query)?;
                    Some(CompletionCandidate {
                        insert_text: target.into(),
                        label: target.into(),
                        detail: "mcp".into(),
                        description: desc.into(),
                        category: "Auth".into(),
                        execute_immediately: true,
                        score: s,
                    })
                })
                .collect(),
                "copy" => [
                    ("last", "Copy the last assistant response to clipboard"),
                    ("code", "Copy the last fenced code block to clipboard"),
                    ("diff", "Copy the latest workspace git diff to clipboard"),
                ]
                .into_iter()
                .filter_map(|(part, desc)| {
                    let s = fuzzy_score(part, query)?;
                    Some(CompletionCandidate {
                        insert_text: part.into(),
                        label: part.into(),
                        detail: "clip".into(),
                        description: desc.into(),
                        category: "Tools".into(),
                        execute_immediately: true,
                        score: s,
                    })
                })
                .collect(),
                "auto-refine" => [
                    ("on", "on", "Enable autonomous post-turn self-refinement", true),
                    ("off", "off", "Disable autonomous post-turn self-refinement", true),
                    (
                        "status",
                        "status",
                        "Show active auto-refine passes, budget & configured verifiers",
                        true,
                    ),
                    (
                        "passes",
                        "passes ",
                        "Set maximum autonomous refinement passes per turn (<n>)",
                        false,
                    ),
                    (
                        "verifier",
                        "verifier ",
                        "Register a deterministic verifier command (<cmd>)",
                        false,
                    ),
                    (
                        "clear-verifiers",
                        "clear-verifiers",
                        "Clear all registered auto-refine verifier commands",
                        true,
                    ),
                ]
                .into_iter()
                .filter_map(|(label, insert, desc, exec)| {
                    let s = fuzzy_score(label, query)?;
                    Some(CompletionCandidate {
                        insert_text: insert.into(),
                        label: label.into(),
                        detail: "refine".into(),
                        description: desc.into(),
                        category: "Session".into(),
                        execute_immediately: exec,
                        score: s,
                    })
                })
                .collect(),
                "refine" => [
                    (
                        "auto on",
                        "auto on",
                        "Enable autonomous post-turn refinement loop",
                        true,
                    ),
                    (
                        "auto off",
                        "auto off",
                        "Disable autonomous post-turn refinement loop",
                        true,
                    ),
                    (
                        "status",
                        "status",
                        "Show ContinualHarness refinement state & latest revision",
                        true,
                    ),
                    (
                        "list",
                        "list",
                        "List committed ContinualHarness skills & guidelines",
                        true,
                    ),
                    (
                        "rollback",
                        "rollback ",
                        "Atomically roll back a ContinualHarness revision (<id>)",
                        false,
                    ),
                ]
                .into_iter()
                .filter_map(|(label, insert, desc, exec)| {
                    let s = fuzzy_score(label, query)?;
                    Some(CompletionCandidate {
                        insert_text: insert.into(),
                        label: label.into(),
                        detail: "refine".into(),
                        description: desc.into(),
                        category: "Session".into(),
                        execute_immediately: exec,
                        score: s,
                    })
                })
                .collect(),
                "goal" => [
                    (
                        "status",
                        "status",
                        "Show durable multi-round goal progress, checklist & round budget",
                        true,
                    ),
                    (
                        "pause",
                        "pause",
                        "Pause autonomous goal continuation while preserving saved state",
                        true,
                    ),
                    (
                        "resume",
                        "resume",
                        "Resume a paused durable autonomous goal from saved checkpoint",
                        true,
                    ),
                    (
                        "clear",
                        "clear",
                        "Clear the active durable goal and remove saved goal state",
                        true,
                    ),
                ]
                .into_iter()
                .filter_map(|(label, insert, desc, exec)| {
                    let s = fuzzy_score(label, query)?;
                    Some(CompletionCandidate {
                        insert_text: insert.into(),
                        label: label.into(),
                        detail: "goal".into(),
                        description: desc.into(),
                        category: "Session".into(),
                        execute_immediately: exec,
                        score: s,
                    })
                })
                .collect(),
                "swarm" => [
                    (
                        "status",
                        "status",
                        "Show active swarm status, workers, board count & merge state",
                        true,
                    ),
                    (
                        "board",
                        "board",
                        "Inspect stigmergic swarm board posts, claims & receipts",
                        true,
                    ),
                    (
                        "post",
                        "post ",
                        "Post a coordination message or directive to the swarm board (<message>)",
                        false,
                    ),
                    (
                        "diff",
                        "diff",
                        "Inspect worker worktree diffs & pending swarm patches",
                        true,
                    ),
                    (
                        "merge",
                        "merge",
                        "Verify and merge completed swarm worker worktrees into workspace",
                        true,
                    ),
                    (
                        "stop",
                        "stop",
                        "Gracefully stop active swarm workers and preserve board state",
                        true,
                    ),
                ]
                .into_iter()
                .filter_map(|(label, insert, desc, exec)| {
                    let s = fuzzy_score(label, query)?;
                    Some(CompletionCandidate {
                        insert_text: insert.into(),
                        label: label.into(),
                        detail: "swarm".into(),
                        description: desc.into(),
                        category: "Swarm".into(),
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
            CompletionTrigger::SkillMention { query, .. } => [
                (
                    "arah-director",
                    "Arah v1.2.0 Director ranking (24 recipes/guardrails) & Author/Verifier isolation",
                ),
                (
                    "arah-training-free",
                    "Strict training-free / zero donor vendoring invariants",
                ),
                (
                    "arah-kernel-verify",
                    "Formal tensor-kernel index, numerics, tile footprint & DRF/DLF verification",
                ),
                (
                    "arah-zero-sgd",
                    "Zero-SGD closed-form solvers (Ledoit-Wolf, James-Stein, MAP, conditional logit)",
                ),
                (
                    "arah-experiment-plan",
                    "PredictionCache + cross-tier VoI orthogonal planner & pre-registration",
                ),
                (
                    "arah-taped-pebble",
                    "Taped category pebbling bounds, cut-and-glue surgery, POCS & Markov mixing",
                ),
                (
                    "demotic-preflight",
                    "Demotic v0.15.0 OpenBox brief, 98 tools, 56 Lean-4 proofs & 14 SHA-256 oracles",
                ),
                (
                    "demotic-virtual-cell",
                    "CellGemma closed-loop virtual-cell-to-structure, BSB paradox & bispecific escape",
                ),
                (
                    "demotic-rerank",
                    "Orthogonal all-atom physics multi-model reranker & G4 feasibility gates",
                ),
                (
                    "demotic-preregister",
                    "Pre-registered condition-parity lock, exposure guard & anytime e-process",
                ),
                (
                    "demotic-mintfig",
                    "Proof-carrying publication figure minting & manuscript claim-drift audit",
                ),
                (
                    "proof-bundle",
                    "Offline-verifiable arah-pce-v1 cryptographic proof bundle",
                ),
                (
                    "continual-refine",
                    "Capture verified failure learnings into ContinualHarness",
                ),
            ]
            .into_iter()
            .filter_map(|(skill, desc)| {
                let s = fuzzy_score(skill, query)
                    .or_else(|| fuzzy_score(desc, query).map(|v| v / 4))?;
                Some(CompletionCandidate {
                    insert_text: format!("${skill} "),
                    label: format!("${skill}"),
                    detail: "skill".into(),
                    description: desc.into(),
                    category: "Skill".into(),
                    execute_immediately: false,
                    score: s,
                })
            })
            .collect(),
            CompletionTrigger::TapeAnchor { query, .. } => [
                ("tape://list", "Reference all live TapeStore proof drops"),
                ("arah://bundles", "Reference sealed arah-pce-v1 proof bundles"),
                ("arah://procedures", "Reference Arah v1.2.0 24 built-in procedures & guardrails"),
                ("arah://prediction_cache", "Reference Arah v1.2.0 PredictionCache savings"),
                ("demotic://capabilities", "Reference Demotic v0.15.0 manifest (98 tools · 56 proofs · 14 oracles)"),
                ("demotic://workspace/poses", "Reference loaded Demotic workspace structures"),
                ("demotic://workspace/ledger", "Reference Demotic SHA-256 provenance ledger"),
                ("session://head", "Reference active Tree JSONL session head"),
                ("guards", "Reference locked monotonic guards for this profile"),
            ]
            .into_iter()
            .filter_map(|(anchor, desc)| {
                let s = fuzzy_score(anchor, query)?;
                Some(CompletionCandidate {
                    insert_text: format!("#{anchor} "),
                    label: format!("#{anchor}"),
                    detail: "anchor".into(),
                    description: desc.into(),
                    category: "Tape".into(),
                    execute_immediately: false,
                    score: s,
                })
            })
            .collect(),
        };

        let is_empty_query = match &trigger {
            CompletionTrigger::SlashCommand { query, .. }
            | CompletionTrigger::SlashArg { query, .. }
            | CompletionTrigger::FileMention { query, .. }
            | CompletionTrigger::SkillMention { query, .. }
            | CompletionTrigger::TapeAnchor { query, .. } => query.trim().is_empty(),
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
        self.render_lines_fused(width, theme, false)
    }

    /// Like `render_lines`, with `fuse_bottom=true` omitting the bottom box rule so the popup
    /// merges seamlessly onto the composer's top hairline (zero double-border seam!).
    pub fn render_lines_fused(
        &self,
        width: usize,
        theme: &ResolvedTheme,
        fuse_bottom: bool,
    ) -> Vec<String> {
        if !self.is_open() || width < 16 {
            return Vec::new();
        }
        let inner_w = width.saturating_sub(2);
        let visible_count = self.items.len().min(self.max_visible);
        let end = (self.scroll_offset + visible_count).min(self.items.len());
        let show_category =
            matches!(self.trigger, Some(CompletionTrigger::SlashCommand { .. })) && inner_w >= 64;
        let header_title = match &self.trigger {
            Some(CompletionTrigger::SlashCommand { .. }) => "Commands",
            Some(CompletionTrigger::SlashArg { command, .. }) => match command.as_str() {
                "tool" => "Tools",
                "vfs" => "VFS Schemes",
                "theme" => "Themes",
                "tier" => "Harness Tier",
                "profile" => "Profiles",
                "login" => "Connect Subscription or API",
                "effort" => "Reasoning Effort",
                "mcp-setup" => "MCP Bridge Setup",
                "copy" => "Copy to Clipboard",
                "refine" => "Continual Refine",
                "auto-refine" => "Auto-Refine",
                "goal" => "Autonomous Goal",
                "swarm" => "Swarm Orchestrator",
                _ => "Options",
            },
            Some(CompletionTrigger::FileMention { .. }) => "Workspace Files (@attach)",
            Some(CompletionTrigger::SkillMention { .. }) => "Arah & Demotic Skills ($)",
            Some(CompletionTrigger::TapeAnchor { .. }) => "Tape & Proof Anchors (#)",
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

            let cat_tag = if show_category && !item.category.is_empty() {
                format!("[{}] ", item.category)
            } else {
                String::new()
            };
            let full_desc = if cat_tag.is_empty() {
                item.description.clone()
            } else {
                format!("{cat_tag}{}", item.description)
            };
            let desc_budget = inner_w.saturating_sub(3 + max_label_col + 2);
            let desc_trimmed = if desc_budget >= 8 {
                truncate_to_width(&full_desc, desc_budget)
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

        if !fuse_bottom {
            lines.push(theme.paint(&theme.border_sgr, &format!("╰{}╯", "─".repeat(inner_w))));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorCapability, visible_width};

    #[test]
    fn swarm_and_goal_slash_command_registry_filtering_and_subcommands() {
        let cmds = builtin_slash_commands();
        let theme = ResolvedTheme::resolve("dark");
        let plain = ResolvedTheme::resolve_for_capability("dark", ColorCapability::None);
        let mut popup = AutocompletePopup::new(8);

        // 1. Both /swarm and /goal appear in the root `/` catalog
        popup.update("/", 1, &cmds, &[], &[], &[]);
        assert!(popup.is_open());
        assert!(popup.items.iter().any(|c| c.label == "/swarm"));
        assert!(popup.items.iter().any(|c| c.label == "/goal"));

        // 2. Filtering `/sw` and `/swarm` ranks `/swarm` first cleanly
        for query in ["/sw", "/swarm"] {
            popup.update(query, query.len(), &cmds, &[], &[], &[]);
            assert!(popup.is_open());
            let top = popup.selected_item().expect("swarm candidate");
            assert_eq!(top.label, "/swarm");
            assert_eq!(top.insert_text, "/swarm ");
            assert!(!top.execute_immediately);
            assert!(top.description.contains("stigmergic swarm"));
            assert!(!top.description.contains('—') && !top.description.contains("--"));
        }

        // 3. `/swarm ` subcommand completions, partial filtering & freeform goal closure
        assert!(matches!(
            detect_completion_trigger("/swarm ", 7),
            Some(CompletionTrigger::SlashArg { ref command, ref query, .. })
                if command == "swarm" && query.is_empty()
        ));
        popup.update("/swarm ", 7, &cmds, &[], &[], &[]);
        assert!(popup.is_open());
        let swarm_subs: Vec<&str> = popup.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            swarm_subs,
            vec!["status", "board", "post", "diff", "merge", "stop"]
        );
        let post_item = popup.items.iter().find(|i| i.label == "post").unwrap();
        assert_eq!(post_item.insert_text, "post ");
        assert!(!post_item.execute_immediately);
        for immediate_sub in ["status", "board", "diff", "merge", "stop"] {
            let item = popup
                .items
                .iter()
                .find(|i| i.label == immediate_sub)
                .unwrap();
            assert!(item.execute_immediately);
        }
        assert!(popup.render_lines(64, &theme)[0].contains("Swarm Orchestrator"));

        popup.update("/swarm st", 9, &cmds, &[], &[], &[]);
        let st_subs: Vec<&str> = popup.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(st_subs, vec!["stop", "status", "post"]);

        popup.update("/swarm sta", 10, &cmds, &[], &[], &[]);
        assert_eq!(popup.selected_item().unwrap().label, "status");

        popup.update("/swarm bo", 9, &cmds, &[], &[], &[]);
        assert_eq!(popup.selected_item().unwrap().label, "board");

        popup.update("/swarm me", 9, &cmds, &[], &[], &[]);
        assert_eq!(popup.selected_item().unwrap().label, "merge");

        assert!(detect_completion_trigger("/swarm post hello board", 23).is_none());
        assert!(detect_completion_trigger("/swarm refactor parser", 22).is_none());

        // 4. `/goal` durable multi-round metadata, subcommands & freeform objective closure
        popup.update("/go", 3, &cmds, &[], &[], &[]);
        let goal_top = popup.selected_item().expect("goal candidate");
        assert_eq!(goal_top.label, "/goal");
        assert_eq!(goal_top.insert_text, "/goal ");
        assert!(goal_top.description.contains("multi-round"));
        assert!(goal_top.detail.contains("pause") && goal_top.detail.contains("resume"));

        assert!(matches!(
            detect_completion_trigger("/goal ", 6),
            Some(CompletionTrigger::SlashArg { ref command, ref query, .. })
                if command == "goal" && query.is_empty()
        ));
        popup.update("/goal ", 6, &cmds, &[], &[], &[]);
        assert!(popup.is_open());
        let goal_subs: Vec<&str> = popup.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(goal_subs, vec!["status", "pause", "resume", "clear"]);
        assert!(popup.items.iter().all(|i| i.execute_immediately));
        assert!(popup.render_lines(64, &theme)[0].contains("Autonomous Goal"));

        popup.update("/goal pa", 8, &cmds, &[], &[], &[]);
        assert_eq!(popup.selected_item().unwrap().label, "pause");
        assert!(detect_completion_trigger("/goal build test suite", 22).is_none());

        // 5. Ghost hints, streaming policy, typo suggestion & narrow-width rendering safety
        assert_eq!(
            ghost_arg_hint("/swarm ", &cmds).as_deref(),
            Some("<goal>|status|board|post|diff|merge|stop")
        );
        assert_eq!(
            ghost_arg_hint("/goal ", &cmds).as_deref(),
            Some("<objective>|status|pause|resume|clear")
        );
        assert_eq!(
            streaming_policy_for("swarm", &cmds),
            SlashStreamingPolicy::QueueForBoundary
        );
        assert_eq!(
            streaming_policy_for("goal", &cmds),
            SlashStreamingPolicy::Immediate
        );
        assert_eq!(
            find_slash_command_suggestion("/swram", &cmds),
            Some("swarm")
        );

        for input in ["/swarm ", "/goal "] {
            popup.update(input, input.len(), &cmds, &[], &[], &[]);
            for th in [&theme, &plain] {
                for w in [18usize, 24, 40, 80] {
                    let lines = popup.render_lines(w, th);
                    assert!(lines.len() >= 3);
                    for l in lines {
                        assert!(
                            visible_width(&l) <= w,
                            "popup overflowed width {w}: {} cols",
                            visible_width(&l)
                        );
                        assert!(!l.contains('—') && !l.contains("--"));
                        assert!(!l.contains('▌') && !l.contains('┃'));
                    }
                }
            }
        }
    }
}
