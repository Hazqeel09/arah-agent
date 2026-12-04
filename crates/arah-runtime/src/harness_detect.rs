//! Declarative multi-harness lifecycle detection engine and 4-layer hybrid arbiter.
//!
//! Architecture:
//! - 5-state lifecycle model: `Idle`, `Working`, `Blocked`, `Done`, `Unknown`.
//! - DoS-bounded declarative TOML screen + OSC rule manifests (`MAX_RULES`, `MAX_GATE_DEPTH`,
//!   `MAX_MATCHERS`, `MAX_MATCHER_CHARS`, bounded linear-time `regex` DFA compilation).
//! - Compiled-in manifests for 9 harnesses (`arah-agent`, `claude`, `codex`, `antigravity`,
//!   `kimi`, `pi`, `opencode`, `gemini`, `cursor`) plus hot-reloadable user override directory
//!   (`~/.config/arah-agent/agent-detection/*.toml`).
//! - 4-layer hybrid arbiter (`HarnessLifecycleArbiter`):
//!   1. Runtime argv unwrapping (`node`/`bun`/`python`/`sh`/`bash`/`zsh` -> canonical harness id).
//!   2. Full-lifecycle hook authority (`report_hook_state` with monotonic `seq` gating; skips screen scan).
//!   3. `visible_blocker` override for non-full-lifecycle hook harnesses.
//!   4. `PendingIdleConfirmation` anti-flicker hysteresis (`Working -> plain Idle` held across
//!      3 consecutive checks / 700ms window; explicit `visible_idle` or `visible_blocker` bypasses).

use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use arah_types::{ArahError, Result};

/// Maximum number of detection rules allowed in a single harness manifest.
pub const MAX_RULES: usize = 128;
/// Maximum boolean gate nesting depth (`all` / `any` / `not`).
pub const MAX_GATE_DEPTH: usize = 8;
/// Maximum total matcher leaves across an entire harness manifest.
pub const MAX_MATCHERS: usize = 512;
/// Maximum character count allowed in any single matcher string/pattern.
pub const MAX_MATCHER_CHARS: usize = 512;

/// Number of consecutive plain-idle checks required to confirm `Working -> Done`.
pub const HYSTERESIS_CONFIRM_CHECKS: u32 = 3;
/// Hysteresis confirmation window in milliseconds.
pub const HYSTERESIS_WINDOW_MS: u64 = 700;

const REGEX_SIZE_LIMIT_BYTES: usize = 1 << 20;
const MAX_SCAN_WINDOW_BYTES: usize = 64 * 1024;
const MAX_EXCERPT_CHARS: usize = 240;
const MAX_MANIFEST_FILE_BYTES: u64 = 256 * 1024;
const HYSTERESIS_MIN_STEP_MS: u64 = 120;

static BUILTINS: OnceLock<HarnessManifestRegistry> = OnceLock::new();

fn cached_builtins() -> &'static HarnessManifestRegistry {
    BUILTINS.get_or_init(|| {
        let mut reg = HarnessManifestRegistry {
            manifests: BTreeMap::new(),
            aliases: BTreeMap::new(),
            override_dir: None,
            load_errors: Vec::new(),
        };
        for (name, raw) in BUILTIN_HARNESS_MANIFESTS {
            match CompiledHarnessManifest::from_toml(raw) {
                Ok(compiled) => reg.insert_compiled(compiled),
                Err(err) => {
                    panic!("built-in harness manifest '{name}' must compile cleanly: {err}");
                }
            }
        }
        reg
    })
}

/// 5-state lifecycle enum for supervised coding/research harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentLifecycleState {
    Idle,
    Working,
    Blocked,
    Done,
    #[default]
    Unknown,
}

impl AgentLifecycleState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a lifecycle state string (case-insensitive).
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "idle" | "ready" => Some(Self::Idle),
            "working" | "running" | "busy" => Some(Self::Working),
            "blocked" | "attention" | "waiting_input" | "approval" => Some(Self::Blocked),
            "done" | "completed" | "finished" => Some(Self::Done),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }

    /// Returns `true` when the agent is in a settled state (`Idle`, `Done`, or `Blocked`).
    pub const fn is_settled(self) -> bool {
        matches!(self, Self::Idle | Self::Done | Self::Blocked)
    }
}

impl fmt::Display for AgentLifecycleState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Signal provenance that produced the current lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectionSource {
    Hook,
    #[default]
    ScreenManifest,
    ProcessProbe,
    Hysteresis,
}

impl DetectionSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hook => "hook",
            Self::ScreenManifest => "screen_manifest",
            Self::ProcessProbe => "process_probe",
            Self::Hysteresis => "hysteresis",
        }
    }
}

impl fmt::Display for DetectionSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Screen or terminal metadata region targeted by a detection rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenRegion {
    OscTitle,
    OscProgress,
    #[default]
    WholeRecent,
    BottomLines(usize),
    BottomNonEmptyLines(usize),
    TopNonEmptyLines(usize),
    AfterLastHorizontalRule,
    AfterLastPromptMarker,
    PromptBoxBody,
}

/// Leaf pattern matcher supported by declarative detection rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleMatcher {
    Contains(String),
    Regex(String),
    LineRegex(String),
}

/// Recursive boolean gate tree (`all` / `any` / `not`) over leaf matchers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleGate {
    Contains(String),
    Regex(String),
    LineRegex(String),
    All(Vec<RuleGate>),
    Any(Vec<RuleGate>),
    Not(Box<RuleGate>),
}

impl From<RuleMatcher> for RuleGate {
    fn from(value: RuleMatcher) -> Self {
        match value {
            RuleMatcher::Contains(s) => Self::Contains(s),
            RuleMatcher::Regex(s) => Self::Regex(s),
            RuleMatcher::LineRegex(s) => Self::LineRegex(s),
        }
    }
}

impl RuleGate {
    pub fn as_matcher(&self) -> Option<RuleMatcher> {
        match self {
            Self::Contains(s) => Some(RuleMatcher::Contains(s.clone())),
            Self::Regex(s) => Some(RuleMatcher::Regex(s.clone())),
            Self::LineRegex(s) => Some(RuleMatcher::LineRegex(s.clone())),
            Self::All(_) | Self::Any(_) | Self::Not(_) => None,
        }
    }
}

/// Single declarative rule within a [`HarnessManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectionRule {
    pub id: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub region: ScreenRegion,
    pub state: AgentLifecycleState,
    /// Higher priority wins; ties break by declaration order.
    #[serde(default)]
    pub priority: i32,
    /// Freezes state updates when matched (e.g. transcript viewer or model picker overlays).
    #[serde(default)]
    pub skip_state_update: bool,
    /// Explicit visible blocker (overrides partial hooks and bypasses hysteresis).
    #[serde(default)]
    pub visible_blocker: bool,
    /// Explicit visible idle prompt (bypasses `PendingIdleConfirmation` hysteresis).
    #[serde(default)]
    pub visible_idle: bool,
    #[serde(default)]
    pub all: Vec<RuleGate>,
    #[serde(default)]
    pub any: Vec<RuleGate>,
    #[serde(default)]
    pub not: Vec<RuleGate>,
}

/// TOML-deserializable declarative harness detection manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessManifest {
    pub id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub argv_patterns: Vec<String>,
    #[serde(default)]
    pub prompt_markers: Vec<String>,
    /// True when hooks cover full lifecycle (including permission/approval blockers).
    #[serde(default)]
    pub full_lifecycle_hooks: bool,
    #[serde(default)]
    pub rules: Vec<DetectionRule>,
}

#[derive(Debug, Clone)]
enum CompiledGate {
    Contains(String),
    Regex(Regex),
    LineRegex(Regex),
    All(Vec<CompiledGate>),
    Any(Vec<CompiledGate>),
    Not(Box<CompiledGate>),
}

impl CompiledGate {
    fn eval(&self, text: &str) -> bool {
        match self {
            Self::Contains(needle) => text.contains(needle.as_str()),
            Self::Regex(re) => re.is_match(text),
            Self::LineRegex(re) => text.lines().any(|line| re.is_match(line)),
            Self::All(items) => items.iter().all(|g| g.eval(text)),
            Self::Any(items) => items.iter().any(|g| g.eval(text)),
            Self::Not(inner) => !inner.eval(text),
        }
    }
}

#[derive(Debug, Clone)]
struct CompiledRule {
    id: String,
    description: String,
    region: ScreenRegion,
    state: AgentLifecycleState,
    priority: i32,
    declaration_order: usize,
    skip_state_update: bool,
    visible_blocker: bool,
    visible_idle: bool,
    all: Vec<CompiledGate>,
    any: Vec<CompiledGate>,
    not: Vec<CompiledGate>,
}

impl CompiledRule {
    fn matches(&self, region_text: &str) -> bool {
        let all_ok = self.all.iter().all(|g| g.eval(region_text));
        let any_ok = self.any.is_empty() || self.any.iter().any(|g| g.eval(region_text));
        let not_ok = self.not.iter().all(|g| !g.eval(region_text));
        all_ok && any_ok && not_ok
    }
}

/// Validated, regex-compiled, priority-sorted harness manifest.
#[derive(Debug, Clone)]
pub struct CompiledHarnessManifest {
    pub id: String,
    pub display_name: String,
    pub aliases: Vec<String>,
    pub argv_patterns: Vec<String>,
    pub prompt_markers: Vec<String>,
    pub full_lifecycle_hooks: bool,
    pub rule_count: usize,
    pub matcher_count: usize,
    rules: Vec<CompiledRule>,
}

impl CompiledHarnessManifest {
    /// Parses a TOML string into a DoS-validated, regex-compiled manifest.
    pub fn from_toml(raw: &str) -> Result<Self> {
        let manifest: HarnessManifest = toml::from_str(raw)
            .map_err(|e| ArahError::Config(format!("invalid harness manifest TOML: {e}")))?;
        Self::compile(manifest)
    }

    /// Validates all DoS bounds and compiles every regex in `manifest`.
    pub fn compile(manifest: HarnessManifest) -> Result<Self> {
        let id = manifest.id.trim().to_ascii_lowercase();
        if id.is_empty() {
            return Err(ArahError::Config(
                "harness manifest 'id' must not be empty".into(),
            ));
        }
        if manifest.rules.len() > MAX_RULES {
            return Err(ArahError::Config(format!(
                "harness manifest '{id}' exceeds MAX_RULES ({MAX_RULES}): got {}",
                manifest.rules.len()
            )));
        }

        let mut total_matchers = 0usize;
        let mut compiled_rules = Vec::with_capacity(manifest.rules.len());

        for (idx, rule) in manifest.rules.into_iter().enumerate() {
            if rule.id.trim().is_empty() {
                return Err(ArahError::Config(format!(
                    "harness manifest '{id}' has a rule with an empty id at index {idx}"
                )));
            }
            if rule.all.is_empty() && rule.any.is_empty() && rule.not.is_empty() {
                return Err(ArahError::Config(format!(
                    "rule '{}' in manifest '{id}' must declare at least one matcher in all/any/not",
                    rule.id
                )));
            }

            let all = compile_gate_list(&id, &rule.id, &rule.all, 1, &mut total_matchers)?;
            let any = compile_gate_list(&id, &rule.id, &rule.any, 1, &mut total_matchers)?;
            let not = compile_gate_list(&id, &rule.id, &rule.not, 1, &mut total_matchers)?;

            compiled_rules.push(CompiledRule {
                id: rule.id,
                description: rule.description,
                region: rule.region,
                state: rule.state,
                priority: rule.priority,
                declaration_order: idx,
                skip_state_update: rule.skip_state_update,
                visible_blocker: rule.visible_blocker,
                visible_idle: rule.visible_idle,
                all,
                any,
                not,
            });
        }

        // Highest priority first; ties preserve manifest declaration order.
        compiled_rules.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.declaration_order.cmp(&b.declaration_order))
        });

        let display_name = if manifest.display_name.trim().is_empty() {
            id.clone()
        } else {
            manifest.display_name
        };

        Ok(Self {
            id,
            display_name,
            aliases: manifest
                .aliases
                .into_iter()
                .map(|a| a.trim().to_ascii_lowercase())
                .filter(|a| !a.is_empty())
                .collect(),
            argv_patterns: manifest
                .argv_patterns
                .into_iter()
                .map(|p| p.trim().to_ascii_lowercase())
                .filter(|p| !p.is_empty())
                .collect(),
            prompt_markers: manifest.prompt_markers,
            full_lifecycle_hooks: manifest.full_lifecycle_hooks,
            rule_count: compiled_rules.len(),
            matcher_count: total_matchers,
            rules: compiled_rules,
        })
    }
}

fn compile_gate_list(
    manifest_id: &str,
    rule_id: &str,
    gates: &[RuleGate],
    depth: usize,
    total_matchers: &mut usize,
) -> Result<Vec<CompiledGate>> {
    let mut out = Vec::with_capacity(gates.len());
    for gate in gates {
        out.push(compile_gate(
            manifest_id,
            rule_id,
            gate,
            depth,
            total_matchers,
        )?);
    }
    Ok(out)
}

fn compile_gate(
    manifest_id: &str,
    rule_id: &str,
    gate: &RuleGate,
    depth: usize,
    total_matchers: &mut usize,
) -> Result<CompiledGate> {
    if depth > MAX_GATE_DEPTH {
        return Err(ArahError::Config(format!(
            "rule '{rule_id}' in manifest '{manifest_id}' exceeds MAX_GATE_DEPTH ({MAX_GATE_DEPTH})"
        )));
    }
    match gate {
        RuleGate::Contains(s) => {
            validate_matcher_leaf(manifest_id, rule_id, s, total_matchers)?;
            Ok(CompiledGate::Contains(s.clone()))
        }
        RuleGate::Regex(pat) => {
            validate_matcher_leaf(manifest_id, rule_id, pat, total_matchers)?;
            let re = compile_bounded_regex(manifest_id, rule_id, pat)?;
            Ok(CompiledGate::Regex(re))
        }
        RuleGate::LineRegex(pat) => {
            validate_matcher_leaf(manifest_id, rule_id, pat, total_matchers)?;
            let re = compile_bounded_regex(manifest_id, rule_id, pat)?;
            Ok(CompiledGate::LineRegex(re))
        }
        RuleGate::All(children) => {
            if children.is_empty() {
                return Err(ArahError::Config(format!(
                    "rule '{rule_id}' in manifest '{manifest_id}' has an empty 'all' gate"
                )));
            }
            let next =
                compile_gate_list(manifest_id, rule_id, children, depth + 1, total_matchers)?;
            Ok(CompiledGate::All(next))
        }
        RuleGate::Any(children) => {
            if children.is_empty() {
                return Err(ArahError::Config(format!(
                    "rule '{rule_id}' in manifest '{manifest_id}' has an empty 'any' gate"
                )));
            }
            let next =
                compile_gate_list(manifest_id, rule_id, children, depth + 1, total_matchers)?;
            Ok(CompiledGate::Any(next))
        }
        RuleGate::Not(inner) => {
            let compiled = compile_gate(manifest_id, rule_id, inner, depth + 1, total_matchers)?;
            Ok(CompiledGate::Not(Box::new(compiled)))
        }
    }
}

fn validate_matcher_leaf(
    manifest_id: &str,
    rule_id: &str,
    raw: &str,
    total_matchers: &mut usize,
) -> Result<()> {
    *total_matchers += 1;
    if *total_matchers > MAX_MATCHERS {
        return Err(ArahError::Config(format!(
            "manifest '{manifest_id}' exceeds MAX_MATCHERS ({MAX_MATCHERS})"
        )));
    }
    if raw.is_empty() {
        return Err(ArahError::Config(format!(
            "rule '{rule_id}' in manifest '{manifest_id}' contains an empty matcher"
        )));
    }
    if raw.chars().count() > MAX_MATCHER_CHARS {
        return Err(ArahError::Config(format!(
            "rule '{rule_id}' in manifest '{manifest_id}' exceeds MAX_MATCHER_CHARS ({MAX_MATCHER_CHARS})"
        )));
    }
    Ok(())
}

fn compile_bounded_regex(manifest_id: &str, rule_id: &str, pat: &str) -> Result<Regex> {
    RegexBuilder::new(pat)
        .size_limit(REGEX_SIZE_LIMIT_BYTES)
        .dfa_size_limit(REGEX_SIZE_LIMIT_BYTES)
        .build()
        .map_err(|e| {
            ArahError::Config(format!(
                "invalid regex in rule '{rule_id}' of manifest '{manifest_id}': {e}"
            ))
        })
}

/// Summary returned after loading or hot-reloading harness manifests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestReloadReport {
    pub override_dir: Option<String>,
    pub total_manifests: usize,
    pub loaded_overrides: Vec<String>,
    pub errors: Vec<String>,
}

/// Registry of compiled built-in and user-overridden harness detection manifests.
#[derive(Debug, Clone)]
pub struct HarnessManifestRegistry {
    manifests: BTreeMap<String, CompiledHarnessManifest>,
    aliases: BTreeMap<String, String>,
    override_dir: Option<PathBuf>,
    load_errors: Vec<String>,
}

impl Default for HarnessManifestRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

impl HarnessManifestRegistry {
    /// Returns the default user override directory (`~/.config/arah-agent/agent-detection`).
    pub fn default_override_dir() -> Option<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.trim().is_empty()
        {
            return Some(
                PathBuf::from(xdg)
                    .join("arah-agent")
                    .join("agent-detection"),
            );
        }
        std::env::var("HOME")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .map(|home| {
                PathBuf::from(home)
                    .join(".config")
                    .join("arah-agent")
                    .join("agent-detection")
            })
    }

    /// Creates a registry containing ONLY the 9 compiled-in harness manifests.
    pub fn with_builtins() -> Self {
        let mut reg = cached_builtins().clone();
        reg.override_dir = Self::default_override_dir();
        reg
    }

    /// Creates a registry with built-in manifests plus any valid `*.toml` overrides in
    /// `~/.config/arah-agent/agent-detection/`.
    pub fn with_defaults() -> Self {
        let mut reg = Self::with_builtins();
        if let Some(dir) = reg.override_dir.clone()
            && dir.is_dir()
        {
            let report = reg.load_from_dir_inner(&dir);
            reg.load_errors = report.errors;
        }
        reg
    }

    /// Creates a registry with built-ins plus overrides loaded from a specific directory.
    pub fn with_override_dir(dir: PathBuf) -> Self {
        let mut reg = Self::with_builtins();
        reg.override_dir = Some(dir.clone());
        if dir.is_dir() {
            let report = reg.load_from_dir_inner(&dir);
            reg.load_errors = report.errors;
        }
        reg
    }

    pub fn override_dir(&self) -> Option<&Path> {
        self.override_dir.as_deref()
    }

    pub fn set_override_dir(&mut self, dir: Option<PathBuf>) {
        self.override_dir = dir;
    }

    pub fn load_errors(&self) -> &[String] {
        &self.load_errors
    }

    fn insert_compiled(&mut self, compiled: CompiledHarnessManifest) {
        let id = compiled.id.clone();
        self.aliases.retain(|_, target| target != &id);
        self.aliases.insert(id.clone(), id.clone());
        for alias in &compiled.aliases {
            self.aliases.insert(alias.clone(), id.clone());
        }
        self.manifests.insert(id, compiled);
    }

    /// Parses, validates, and registers a single TOML manifest (overriding same-id built-ins).
    pub fn register_toml(&mut self, raw_toml: &str) -> Result<String> {
        let compiled = CompiledHarnessManifest::from_toml(raw_toml)?;
        let id = compiled.id.clone();
        self.insert_compiled(compiled);
        Ok(id)
    }

    /// Compiles and registers an in-memory [`HarnessManifest`].
    pub fn register_manifest(&mut self, manifest: HarnessManifest) -> Result<String> {
        let compiled = CompiledHarnessManifest::compile(manifest)?;
        let id = compiled.id.clone();
        self.insert_compiled(compiled);
        Ok(id)
    }

    /// Loads all `*.toml` manifests from `dir` in sorted filename order.
    pub fn load_from_dir(&mut self, dir: &Path) -> Result<ManifestReloadReport> {
        if !dir.exists() {
            return Ok(ManifestReloadReport {
                override_dir: Some(dir.display().to_string()),
                total_manifests: self.manifests.len(),
                loaded_overrides: Vec::new(),
                errors: Vec::new(),
            });
        }
        if !dir.is_dir() {
            return Err(ArahError::Config(format!(
                "agent-detection override path '{}' is not a directory",
                dir.display()
            )));
        }
        let report = self.load_from_dir_inner(dir);
        self.load_errors = report.errors.clone();
        Ok(report)
    }

    fn load_from_dir_inner(&mut self, dir: &Path) -> ManifestReloadReport {
        let mut paths = Vec::new();
        let mut errors = Vec::new();
        let mut loaded_overrides = Vec::new();

        match std::fs::read_dir(dir) {
            Ok(rd) => {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("toml") && p.is_file() {
                        paths.push(p);
                    }
                }
            }
            Err(err) => {
                errors.push(format!("failed to read '{}': {err}", dir.display()));
            }
        }
        paths.sort();

        for path in paths {
            match read_bounded_manifest_file(&path) {
                Ok(raw) => match self.register_toml(&raw) {
                    Ok(id) => loaded_overrides.push(id),
                    Err(err) => errors.push(format!("{}: {err}", path.display())),
                },
                Err(err) => errors.push(format!("{}: {err}", path.display())),
            }
        }

        ManifestReloadReport {
            override_dir: Some(dir.display().to_string()),
            total_manifests: self.manifests.len(),
            loaded_overrides,
            errors,
        }
    }

    /// Hot-reloads compiled-in manifests and re-applies `override_dir` `*.toml` files.
    pub fn reload(&mut self) -> ManifestReloadReport {
        let dir = self.override_dir.clone();
        let mut fresh = Self::with_builtins();
        fresh.override_dir = dir.clone();
        let report = if let Some(ref d) = dir
            && d.is_dir()
        {
            fresh.load_from_dir_inner(d)
        } else {
            ManifestReloadReport {
                override_dir: dir.map(|d| d.display().to_string()),
                total_manifests: fresh.manifests.len(),
                loaded_overrides: Vec::new(),
                errors: Vec::new(),
            }
        };
        fresh.load_errors = report.errors.clone();
        *self = fresh;
        report
    }

    pub fn resolve_id(&self, id_or_alias: &str) -> Option<&str> {
        let key = id_or_alias.trim().to_ascii_lowercase();
        self.aliases.get(&key).map(String::as_str)
    }

    pub fn get(&self, id_or_alias: &str) -> Option<&CompiledHarnessManifest> {
        let canonical = self.resolve_id(id_or_alias)?;
        self.manifests.get(canonical)
    }

    pub fn list_ids(&self) -> Vec<String> {
        self.manifests.keys().cloned().collect()
    }
}

/// Layer 1: Runtime argv unwrapping (`node`/`bun`/`python`/`sh`/`bash`/`zsh` -> canonical harness id)
/// using the compiled-in default harness manifest registry.
pub fn identify_harness_from_argv(argv: &[String]) -> Option<String> {
    identify_harness_from_argv_with_registry(argv, cached_builtins())
}

fn read_bounded_manifest_file(path: &Path) -> std::result::Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_MANIFEST_FILE_BYTES {
        return Err(format!(
            "manifest exceeds {MAX_MANIFEST_FILE_BYTES}-byte limit ({} bytes)",
            meta.len()
        ));
    }
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let cap = usize::try_from(meta.len())
        .unwrap_or(0)
        .min(MAX_MANIFEST_FILE_BYTES as usize);
    let mut buf = Vec::with_capacity(cap);
    file.take(MAX_MANIFEST_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() as u64 > MAX_MANIFEST_FILE_BYTES {
        return Err(format!(
            "manifest exceeds {MAX_MANIFEST_FILE_BYTES}-byte limit"
        ));
    }
    String::from_utf8(buf).map_err(|e| format!("invalid UTF-8: {e}"))
}

/// Layer 1: Runtime argv unwrapping against a caller-supplied [`HarnessManifestRegistry`].
pub fn identify_harness_from_argv_with_registry(
    argv: &[String],
    registry: &HarnessManifestRegistry,
) -> Option<String> {
    if argv.is_empty() {
        return None;
    }
    unwrap_argv_recursive(argv, registry, 0)
}

fn unwrap_argv_recursive(
    argv: &[String],
    registry: &HarnessManifestRegistry,
    depth: usize,
) -> Option<String> {
    if argv.is_empty() || depth > 8 {
        return None;
    }

    // Skip leading VAR=VALUE env assignments
    let mut idx = 0usize;
    while idx < argv.len() && is_env_assignment(&argv[idx]) {
        idx += 1;
    }
    if idx >= argv.len() {
        return None;
    }

    let first = &argv[idx];
    let bin = normalize_binary_token(first);

    // Direct match on binary or path segments first
    if let Some(id) = match_token_or_path(first, registry) {
        return Some(id);
    }

    // Wrapper utilities: env, sudo, nohup, exec, stdbuf, timeout
    if matches!(
        bin.as_str(),
        "env" | "sudo" | "nohup" | "exec" | "stdbuf" | "timeout"
    ) {
        let mut next = idx + 1;
        while next < argv.len() {
            let tok = &argv[next];
            if tok == "--" {
                next += 1;
                break;
            }
            if is_env_assignment(tok) || tok.starts_with('-') {
                // Skip value argument for common two-token flags like `-u VAR`, `-S`, `-o L`
                if (matches!(tok.as_str(), "-u" | "-C" | "-i" | "-o" | "-e" | "-s") && bin != "env")
                    || (bin == "env" && tok == "-u")
                {
                    next = (next + 2).min(argv.len());
                } else {
                    next += 1;
                }
                continue;
            }
            if bin == "timeout" && is_duration_token(tok) {
                next += 1;
                continue;
            }
            break;
        }
        return unwrap_argv_recursive(argv.get(next..).unwrap_or(&[]), registry, depth + 1);
    }

    // Shells: sh / bash / zsh / dash / fish (`-c`, `-lc`, `-ic`, etc.)
    if matches!(bin.as_str(), "sh" | "bash" | "zsh" | "dash" | "fish") {
        let mut i = idx + 1;
        while i < argv.len() {
            let tok = &argv[i];
            if is_shell_command_flag(tok) {
                if let Some(cmd_str) = argv.get(i + 1) {
                    let tokens = split_shell_command(cmd_str);
                    if let Some(found) = unwrap_argv_recursive(&tokens, registry, depth + 1) {
                        return Some(found);
                    }
                }
                break;
            }
            if !tok.starts_with('-') {
                return unwrap_argv_recursive(&argv[i..], registry, depth + 1);
            }
            i += 1;
        }
        return None;
    }

    // Package runners: npx, pnpx, bunx, uv, uvx
    if matches!(bin.as_str(), "npx" | "pnpx" | "bunx" | "uv" | "uvx") {
        let mut i = idx + 1;
        while i < argv.len() {
            let tok = &argv[i];
            if tok == "run" || tok == "exec" || tok == "--" || tok.starts_with('-') {
                i += 1;
                continue;
            }
            if let Some(id) = match_token_or_path(tok, registry) {
                return Some(id);
            }
            return unwrap_argv_recursive(&argv[i..], registry, depth + 1);
        }
        return None;
    }

    // Script runtimes: node / nodejs / bun / deno / python / python3 / python3.x
    if is_script_runtime(&bin) {
        let mut i = idx + 1;
        while i < argv.len() {
            let tok = &argv[i];
            if tok == "run" && (bin == "bun" || bin == "deno") {
                i += 1;
                continue;
            }
            if tok == "-m" && bin.starts_with("python") {
                if let Some(module_name) = argv.get(i + 1)
                    && let Some(id) = match_token_or_path(module_name, registry)
                {
                    return Some(id);
                }
                i = (i + 2).min(argv.len());
                continue;
            }
            if tok.starts_with('-') {
                // Flags that take a following argument (e.g. -r preload, --loader foo)
                if matches!(tok.as_str(), "-r" | "--require" | "--import" | "-c" | "-e") {
                    i = (i + 2).min(argv.len());
                } else {
                    i += 1;
                }
                continue;
            }
            if let Some(id) = match_token_or_path(tok, registry) {
                return Some(id);
            }
            i += 1;
        }
    }

    // Fallback scan restricted strictly to wrapper/runtime binaries (never arbitrary tools like cat/grep)
    if is_script_runtime(&bin) || is_runtime_wrapper(&bin) {
        for tok in argv.get(idx + 1..).unwrap_or(&[]) {
            if !tok.starts_with('-')
                && let Some(id) = match_token_or_path(tok, registry)
            {
                return Some(id);
            }
        }
    }
    None
}

fn is_runtime_wrapper(bin: &str) -> bool {
    matches!(
        bin,
        "tsx" | "ts-node" | "npm" | "pnpm" | "yarn" | "pipx" | "poetry" | "direnv"
    )
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((k, _)) = tok.split_once('=') else {
        return false;
    };
    !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_duration_token(tok: &str) -> bool {
    let trimmed = tok.trim_end_matches(['s', 'm', 'h', 'd']);
    !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

fn is_shell_command_flag(tok: &str) -> bool {
    if tok == "-c" {
        return true;
    }
    if let Some(flags) = tok.strip_prefix('-')
        && !flags.starts_with('-')
        && !flags.is_empty()
        && flags.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return flags.contains('c');
    }
    false
}

fn is_script_runtime(bin: &str) -> bool {
    matches!(
        bin,
        "node" | "nodejs" | "bun" | "deno" | "python" | "python3"
    ) || bin
        .strip_prefix("python3.")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn split_shell_command(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = cmd.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '\\' if !in_single => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            c if (c.is_whitespace() || matches!(c, ';' | '&' | '|'))
                && !in_single
                && !in_double =>
            {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn normalize_binary_token(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(raw)
        .trim()
        .to_ascii_lowercase();
    strip_script_ext(&base).to_string()
}

fn strip_script_ext(name: &str) -> &str {
    for ext in [
        ".mjs", ".cjs", ".js", ".ts", ".tsx", ".py", ".sh", ".exe", ".bin",
    ] {
        if let Some(stripped) = name.strip_suffix(ext)
            && !stripped.is_empty()
        {
            return stripped;
        }
    }
    name
}

fn match_token_or_path(raw: &str, registry: &HarnessManifestRegistry) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }

    // 1. Exact basename match (with or without script extension)
    let base = normalize_binary_token(&lower);
    if let Some(id) = registry.resolve_id(&base) {
        return Some(id.to_string());
    }
    // Also check underscore -> hyphen variant (e.g. `kimi_cli` -> `kimi-cli`)
    let hyphenated = base.replace('_', "-");
    if let Some(id) = registry.resolve_id(&hyphenated) {
        return Some(id.to_string());
    }

    // 2. Check path segments in reverse (e.g. `@anthropic-ai/claude-code/cli.js` -> `claude-code`)
    for seg in lower.split(['/', '\\']).rev() {
        let cleaned = strip_script_ext(seg).trim_start_matches('@');
        if cleaned.is_empty() {
            continue;
        }
        if let Some(id) = registry.resolve_id(cleaned) {
            return Some(id.to_string());
        }
        let seg_hyph = cleaned.replace('_', "-");
        if let Some(id) = registry.resolve_id(&seg_hyph) {
            return Some(id.to_string());
        }
    }

    // 3. Check explicit manifest `argv_patterns` substrings
    for manifest in registry.manifests.values() {
        for pat in &manifest.argv_patterns {
            if !pat.is_empty() && lower.contains(pat.as_str()) {
                return Some(manifest.id.clone());
            }
        }
    }

    None
}

/// Input snapshot evaluated by [`HarnessLifecycleArbiter::evaluate`] and [`HarnessLifecycleArbiter::explain`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DetectionInput {
    #[serde(default)]
    pub screen_text: String,
    #[serde(default)]
    pub osc_title: Option<String>,
    #[serde(default)]
    pub osc_progress: Option<String>,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub process_exited: bool,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub now_ms: Option<u64>,
}

/// Layer 4 anti-flicker hysteresis state while confirming `Working -> plain Idle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingIdleConfirmation {
    pub consecutive_checks: u32,
    pub first_seen_ms: u64,
    pub last_seen_ms: u64,
}

/// Per-rule evaluation trace entry returned in [`HarnessExplainReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleEvaluationTrace {
    pub rule_id: String,
    pub description: String,
    pub priority: i32,
    pub region: ScreenRegion,
    pub target_state: AgentLifecycleState,
    pub matched: bool,
    pub skip_state_update: bool,
    pub visible_blocker: bool,
    pub visible_idle: bool,
    pub region_excerpt: String,
}

/// Complete JSON-serializable rule evaluation trace (`explain --json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessExplainReport {
    pub harness_id: String,
    pub identified_from_argv: Option<String>,
    pub current_state: AgentLifecycleState,
    pub current_source: DetectionSource,
    pub predicted_state: AgentLifecycleState,
    pub predicted_source: DetectionSource,
    pub state_change_seq: u64,
    pub completion_seq: Option<u64>,
    pub unseen_done: bool,
    pub hook_active: bool,
    pub hook_authoritative: bool,
    pub last_hook_seq: u64,
    pub session_ref: Option<String>,
    pub screen_scan_skipped: bool,
    pub frozen_by_rule: Option<String>,
    pub visible_blocker_override: bool,
    pub pending_idle: Option<PendingIdleConfirmation>,
    pub osc_title: Option<String>,
    pub osc_progress: Option<String>,
    pub winning_rule_id: Option<String>,
    pub rule_traces: Vec<RuleEvaluationTrace>,
}

/// Outcome of a single [`HarnessLifecycleArbiter::evaluate`] step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbiterDecision {
    pub previous_state: AgentLifecycleState,
    pub state: AgentLifecycleState,
    pub source: DetectionSource,
    pub changed: bool,
    pub state_change_seq: u64,
    pub completion_seq: Option<u64>,
    pub winning_rule_id: Option<String>,
    pub frozen_by_rule: Option<String>,
    pub screen_scan_skipped: bool,
    pub visible_blocker_override: bool,
}

/// 4-layer hybrid lifecycle arbiter for a single supervised harness instance.
#[derive(Debug, Clone)]
pub struct HarnessLifecycleArbiter {
    harness_id: String,
    manifest: Option<CompiledHarnessManifest>,
    state: AgentLifecycleState,
    source: DetectionSource,
    state_change_seq: u64,
    completion_seq: Option<u64>,
    full_lifecycle_hooks: bool,
    hook_active: bool,
    last_hook_seq: u64,
    hook_state: Option<AgentLifecycleState>,
    session_ref: Option<String>,
    blocker_overridden: bool,
    pending_idle: Option<PendingIdleConfirmation>,
}

impl HarnessLifecycleArbiter {
    /// Creates a new arbiter bound to `harness_id` (resolved against `registry`).
    pub fn new(harness_id: &str, registry: &HarnessManifestRegistry) -> Self {
        let resolved = registry
            .resolve_id(harness_id)
            .map(ToString::to_string)
            .unwrap_or_else(|| harness_id.trim().to_ascii_lowercase());
        let manifest = registry.get(&resolved).cloned();
        let full_lifecycle_hooks = manifest.as_ref().is_some_and(|m| m.full_lifecycle_hooks);
        Self {
            harness_id: resolved,
            manifest,
            state: AgentLifecycleState::Idle,
            source: DetectionSource::ScreenManifest,
            state_change_seq: 0,
            completion_seq: None,
            full_lifecycle_hooks,
            hook_active: false,
            last_hook_seq: 0,
            hook_state: None,
            session_ref: None,
            blocker_overridden: false,
            pending_idle: None,
        }
    }

    /// Creates an arbiter with an explicit initial state (e.g. `Unknown` or `Idle`).
    pub fn with_initial_state(mut self, state: AgentLifecycleState) -> Self {
        self.state = state;
        self
    }

    /// Updates the compiled manifest after a hot-reload of [`HarnessManifestRegistry`].
    /// Clears any stale compiled manifest if its custom override was deleted.
    pub fn refresh_manifest(&mut self, registry: &HarnessManifestRegistry) {
        if let Some(m) = registry.get(&self.harness_id) {
            self.full_lifecycle_hooks = m.full_lifecycle_hooks;
            self.manifest = Some(m.clone());
        } else {
            self.full_lifecycle_hooks = false;
            self.manifest = None;
        }
    }

    /// Explicitly overrides whether hooks for this instance are full-lifecycle authoritative.
    pub fn set_full_lifecycle_hooks(&mut self, full: bool) {
        self.full_lifecycle_hooks = full;
    }

    pub fn harness_id(&self) -> &str {
        &self.harness_id
    }

    pub const fn state(&self) -> AgentLifecycleState {
        self.state
    }

    pub const fn source(&self) -> DetectionSource {
        self.source
    }

    pub const fn state_change_seq(&self) -> u64 {
        self.state_change_seq
    }

    pub const fn completion_seq(&self) -> Option<u64> {
        self.completion_seq
    }

    pub const fn unseen_done(&self) -> bool {
        matches!(self.state, AgentLifecycleState::Done)
    }

    pub const fn hook_active(&self) -> bool {
        self.hook_active
    }

    /// True when Layer 2 full-lifecycle hook authority is active and screen scanning is skipped.
    pub const fn hook_authoritative(&self) -> bool {
        self.hook_active && self.full_lifecycle_hooks
    }

    pub const fn last_hook_seq(&self) -> u64 {
        self.last_hook_seq
    }

    pub fn session_ref(&self) -> Option<&str> {
        self.session_ref.as_deref()
    }

    pub fn pending_idle(&self) -> Option<&PendingIdleConfirmation> {
        self.pending_idle.as_ref()
    }

    /// Layer 2: Reports hook lifecycle state with strict monotonic `seq` gating.
    ///
    /// Returns `true` when accepted (`seq > last_hook_seq`), or `false` when stale/duplicate.
    pub fn report_hook_state(
        &mut self,
        seq: u64,
        state: AgentLifecycleState,
        session_ref: Option<String>,
    ) -> bool {
        if seq <= self.last_hook_seq {
            return false;
        }
        self.last_hook_seq = seq;
        self.hook_active = true;
        self.hook_state = Some(state);
        self.blocker_overridden = false;
        self.pending_idle = None;
        if let Some(sref) = session_ref {
            self.session_ref = Some(sref);
        }
        self.transition_to(state, DetectionSource::Hook);
        true
    }

    /// Transitions client-visible unseen `Done` -> seen `Idle`. Returns `true` if state changed.
    pub fn mark_seen(&mut self) -> bool {
        if self.state == AgentLifecycleState::Done {
            self.pending_idle = None;
            let src = if self.hook_active {
                DetectionSource::Hook
            } else {
                self.source
            };
            self.transition_to(AgentLifecycleState::Idle, src);
            if self.hook_state == Some(AgentLifecycleState::Done) {
                self.hook_state = Some(AgentLifecycleState::Idle);
            }
            return true;
        }
        false
    }

    /// Forces a clean state transition (e.g. process stopped). Returns `true` if state changed.
    pub fn force_state(&mut self, state: AgentLifecycleState, source: DetectionSource) -> bool {
        self.pending_idle = None;
        self.blocker_overridden = false;
        self.transition_to(state, source)
    }

    fn transition_to(&mut self, next: AgentLifecycleState, source: DetectionSource) -> bool {
        self.source = source;
        if next != self.state {
            self.state = next;
            self.state_change_seq = self.state_change_seq.saturating_add(1);
            if next == AgentLifecycleState::Done {
                self.completion_seq = Some(self.state_change_seq);
            }
            return true;
        }
        false
    }

    /// Evaluates Layers 1–4 against `input` using this arbiter's compiled manifest
    /// (falling back to compiled-in manifests for Layer 1 argv identification when needed).
    pub fn evaluate(&mut self, input: &DetectionInput) -> ArbiterDecision {
        if self.manifest.is_none() && !input.argv.is_empty() {
            self.evaluate_with_registry(input, cached_builtins())
        } else {
            self.evaluate_inner(input, None)
        }
    }

    /// Evaluates Layers 1–4 against `input`, using `registry` for Layer 1 argv resolution.
    pub fn evaluate_with_registry(
        &mut self,
        input: &DetectionInput,
        registry: &HarnessManifestRegistry,
    ) -> ArbiterDecision {
        self.evaluate_inner(input, Some(registry))
    }

    fn evaluate_inner(
        &mut self,
        input: &DetectionInput,
        registry: Option<&HarnessManifestRegistry>,
    ) -> ArbiterDecision {
        let prev = self.state;
        let now = input.now_ms.unwrap_or_else(now_ms);

        // Layer 1: If manifest wasn't resolved yet, unwrap runtime argv.
        if self.manifest.is_none()
            && !input.argv.is_empty()
            && let Some(reg) = registry
            && let Some(detected) = identify_harness_from_argv_with_registry(&input.argv, reg)
            && let Some(m) = reg.get(&detected)
        {
            self.harness_id = detected;
            self.full_lifecycle_hooks = m.full_lifecycle_hooks;
            self.manifest = Some(m.clone());
        }

        // Layer 2: Full-lifecycle hook authority skips screen scanning completely!
        if self.hook_authoritative() {
            // Only settle a dead process stuck in Working so waiters never hang indefinitely.
            if input.process_exited && self.state == AgentLifecycleState::Working {
                self.pending_idle = None;
                let next = if input.exit_code.unwrap_or(0) == 0 {
                    AgentLifecycleState::Done
                } else {
                    AgentLifecycleState::Idle
                };
                let changed = self.transition_to(next, DetectionSource::ProcessProbe);
                return ArbiterDecision {
                    previous_state: prev,
                    state: self.state,
                    source: self.source,
                    changed,
                    state_change_seq: self.state_change_seq,
                    completion_seq: self.completion_seq,
                    winning_rule_id: None,
                    frozen_by_rule: None,
                    screen_scan_skipped: true,
                    visible_blocker_override: false,
                };
            }
            return ArbiterDecision {
                previous_state: prev,
                state: self.state,
                source: DetectionSource::Hook,
                changed: false,
                state_change_seq: self.state_change_seq,
                completion_seq: self.completion_seq,
                winning_rule_id: None,
                frozen_by_rule: None,
                screen_scan_skipped: true,
                visible_blocker_override: false,
            };
        }

        let stripped = strip_ansi_escapes(&input.screen_text);
        let cleaned = normalize_screen_lines(&stripped);
        let scan_text = tail_str_bounded(&cleaned, MAX_SCAN_WINDOW_BYTES);
        let winner = self.manifest.as_ref().and_then(|m| {
            let first_match = m.rules.iter().find(|r| {
                let region_text = extract_region(r.region, scan_text, input, &m.prompt_markers);
                r.matches(&region_text)
            })?;

            // If only a stale OSC working rule matched (title/progress), allow an explicit
            // `visible_idle` screen prompt to supersede it when no screen working/blocker rule matches.
            let chosen = if !first_match.skip_state_update
                && !first_match.visible_blocker
                && first_match.state == AgentLifecycleState::Working
                && matches!(
                    first_match.region,
                    ScreenRegion::OscTitle | ScreenRegion::OscProgress
                ) {
                let non_osc_match = m.rules.iter().find(|r| {
                    !matches!(r.region, ScreenRegion::OscTitle | ScreenRegion::OscProgress) && {
                        let region_text =
                            extract_region(r.region, scan_text, input, &m.prompt_markers);
                        r.matches(&region_text)
                    }
                });
                match non_osc_match {
                    Some(r) if r.visible_idle && r.state == AgentLifecycleState::Idle => r,
                    _ => first_match,
                }
            } else {
                first_match
            };

            Some((
                chosen.id.clone(),
                chosen.state,
                chosen.skip_state_update,
                chosen.visible_blocker,
                chosen.visible_idle,
            ))
        });

        // Overlay freeze rule (`skip_state_update = true`) freezes state & hysteresis.
        if let Some((ref rule_id, _, true, _, _)) = winner {
            return ArbiterDecision {
                previous_state: prev,
                state: self.state,
                source: self.source,
                changed: false,
                state_change_seq: self.state_change_seq,
                completion_seq: self.completion_seq,
                winning_rule_id: Some(rule_id.clone()),
                frozen_by_rule: Some(rule_id.clone()),
                screen_scan_skipped: false,
                visible_blocker_override: false,
            };
        }

        let winning_id = winner.as_ref().map(|(id, ..)| id.clone());

        // Layer 3: Non-full-lifecycle hook active -> override immediately on `visible_blocker`.
        if self.hook_active && !self.full_lifecycle_hooks {
            if let Some((ref rule_id, rule_state, _, visible_blocker, _)) = winner
                && (visible_blocker || rule_state == AgentLifecycleState::Blocked)
            {
                self.pending_idle = None;
                self.blocker_overridden = true;
                let changed = self.transition_to(
                    AgentLifecycleState::Blocked,
                    DetectionSource::ScreenManifest,
                );
                return ArbiterDecision {
                    previous_state: prev,
                    state: self.state,
                    source: self.source,
                    changed,
                    state_change_seq: self.state_change_seq,
                    completion_seq: self.completion_seq,
                    winning_rule_id: Some(rule_id.clone()),
                    frozen_by_rule: None,
                    screen_scan_skipped: false,
                    visible_blocker_override: true,
                };
            }
            // If a prior visible_blocker cleared from screen, resume partial hook state.
            if self.blocker_overridden
                && let Some(hs) = self.hook_state
            {
                self.blocker_overridden = false;
                let changed = self.transition_to(hs, DetectionSource::Hook);
                return ArbiterDecision {
                    previous_state: prev,
                    state: self.state,
                    source: self.source,
                    changed,
                    state_change_seq: self.state_change_seq,
                    completion_seq: self.completion_seq,
                    winning_rule_id: winning_id,
                    frozen_by_rule: None,
                    screen_scan_skipped: false,
                    visible_blocker_override: false,
                };
            }
            if input.process_exited && self.state == AgentLifecycleState::Working {
                let next = if input.exit_code.unwrap_or(0) == 0 {
                    AgentLifecycleState::Done
                } else {
                    AgentLifecycleState::Idle
                };
                let changed = self.transition_to(next, DetectionSource::ProcessProbe);
                return ArbiterDecision {
                    previous_state: prev,
                    state: self.state,
                    source: self.source,
                    changed,
                    state_change_seq: self.state_change_seq,
                    completion_seq: self.completion_seq,
                    winning_rule_id: winning_id,
                    frozen_by_rule: None,
                    screen_scan_skipped: false,
                    visible_blocker_override: false,
                };
            }
            return ArbiterDecision {
                previous_state: prev,
                state: self.state,
                source: self.source,
                changed: false,
                state_change_seq: self.state_change_seq,
                completion_seq: self.completion_seq,
                winning_rule_id: winning_id,
                frozen_by_rule: None,
                screen_scan_skipped: false,
                visible_blocker_override: false,
            };
        }

        // Pure screen + OSC manifest evaluation with Layer 4 anti-flicker hysteresis.
        let mut changed = false;

        match winner {
            Some((_, rule_state, _, visible_blocker, _))
                if visible_blocker || rule_state == AgentLifecycleState::Blocked =>
            {
                self.pending_idle = None;
                changed = self.transition_to(
                    AgentLifecycleState::Blocked,
                    DetectionSource::ScreenManifest,
                );
            }
            Some((_, AgentLifecycleState::Working, _, _, _)) => {
                self.pending_idle = None;
                changed = self.transition_to(
                    AgentLifecycleState::Working,
                    DetectionSource::ScreenManifest,
                );
            }
            Some((_, AgentLifecycleState::Done, _, _, _)) => {
                self.pending_idle = None;
                changed =
                    self.transition_to(AgentLifecycleState::Done, DetectionSource::ScreenManifest);
            }
            Some((_, AgentLifecycleState::Idle, _, _, true)) => {
                // Explicit `visible_idle` bypasses hysteresis immediately!
                self.pending_idle = None;
                match self.state {
                    AgentLifecycleState::Working => {
                        changed = self.transition_to(
                            AgentLifecycleState::Done,
                            DetectionSource::ScreenManifest,
                        );
                    }
                    AgentLifecycleState::Done => {
                        // Keep unseen Done sticky until `mark_seen()`.
                        self.source = DetectionSource::ScreenManifest;
                    }
                    _ => {
                        changed = self.transition_to(
                            AgentLifecycleState::Idle,
                            DetectionSource::ScreenManifest,
                        );
                    }
                }
            }
            other_plain_or_none => {
                // Plain Idle (visible_idle == false) or no rule match.
                if input.process_exited {
                    self.pending_idle = None;
                    if self.state == AgentLifecycleState::Working {
                        let next = if input.exit_code.unwrap_or(0) == 0 {
                            AgentLifecycleState::Done
                        } else {
                            AgentLifecycleState::Idle
                        };
                        changed = self.transition_to(next, DetectionSource::ProcessProbe);
                    } else if self.state == AgentLifecycleState::Unknown {
                        changed = self.transition_to(
                            AgentLifecycleState::Idle,
                            DetectionSource::ProcessProbe,
                        );
                    }
                } else if self.state == AgentLifecycleState::Working {
                    // Layer 4: PendingIdleConfirmation anti-flicker hysteresis (rate-limited so
                    // rapid output chunks within <120ms never falsely trigger Working -> Done)!
                    let confirmed = match &mut self.pending_idle {
                        Some(pending) => {
                            if now.saturating_sub(pending.last_seen_ms) >= HYSTERESIS_MIN_STEP_MS {
                                pending.consecutive_checks =
                                    pending.consecutive_checks.saturating_add(1);
                                pending.last_seen_ms = now;
                            }
                            let elapsed = now.saturating_sub(pending.first_seen_ms);
                            pending.consecutive_checks >= HYSTERESIS_CONFIRM_CHECKS
                                || (pending.consecutive_checks >= 2
                                    && elapsed >= HYSTERESIS_WINDOW_MS)
                        }
                        None => {
                            self.pending_idle = Some(PendingIdleConfirmation {
                                consecutive_checks: 1,
                                first_seen_ms: now,
                                last_seen_ms: now,
                            });
                            false
                        }
                    };
                    if confirmed {
                        self.pending_idle = None;
                        changed = self
                            .transition_to(AgentLifecycleState::Done, DetectionSource::Hysteresis);
                    } else {
                        self.source = DetectionSource::Hysteresis;
                    }
                } else if let Some((_, AgentLifecycleState::Idle, _, _, _)) = other_plain_or_none
                    && self.state != AgentLifecycleState::Done
                {
                    changed = self
                        .transition_to(AgentLifecycleState::Idle, DetectionSource::ScreenManifest);
                }
            }
        }

        ArbiterDecision {
            previous_state: prev,
            state: self.state,
            source: self.source,
            changed,
            state_change_seq: self.state_change_seq,
            completion_seq: self.completion_seq,
            winning_rule_id: winning_id,
            frozen_by_rule: None,
            screen_scan_skipped: false,
            visible_blocker_override: false,
        }
    }

    /// Produces a side-effect-free JSON-serializable explanation of how `input` evaluates
    /// across all 4 layers and every manifest rule (`explain --json`).
    pub fn explain(&self, input: &DetectionInput) -> HarnessExplainReport {
        if input.argv.is_empty() && self.manifest.is_some() {
            self.explain_inner(input, None)
        } else {
            self.explain_inner(input, Some(cached_builtins()))
        }
    }

    /// Side-effect-free explanation using a caller-supplied [`HarnessManifestRegistry`].
    pub fn explain_with_registry(
        &self,
        input: &DetectionInput,
        registry: &HarnessManifestRegistry,
    ) -> HarnessExplainReport {
        self.explain_inner(input, Some(registry))
    }

    fn explain_inner(
        &self,
        input: &DetectionInput,
        registry: Option<&HarnessManifestRegistry>,
    ) -> HarnessExplainReport {
        let identified_from_argv = if input.argv.is_empty() {
            None
        } else if let Some(reg) = registry {
            identify_harness_from_argv_with_registry(&input.argv, reg)
        } else {
            identify_harness_from_argv(&input.argv)
        };

        let mut sim = self.clone();
        let decision = sim.evaluate_inner(input, registry);

        let stripped = strip_ansi_escapes(&input.screen_text);
        let cleaned = normalize_screen_lines(&stripped);
        let scan_text = tail_str_bounded(&cleaned, MAX_SCAN_WINDOW_BYTES);
        let manifest_ref = sim.manifest.as_ref().or(self.manifest.as_ref());

        let mut rule_traces = Vec::new();
        if let Some(m) = manifest_ref {
            for r in &m.rules {
                let region_text = extract_region(r.region, scan_text, input, &m.prompt_markers);
                let matched = r.matches(&region_text);
                rule_traces.push(RuleEvaluationTrace {
                    rule_id: r.id.clone(),
                    description: r.description.clone(),
                    priority: r.priority,
                    region: r.region,
                    target_state: r.state,
                    matched,
                    skip_state_update: r.skip_state_update,
                    visible_blocker: r.visible_blocker,
                    visible_idle: r.visible_idle,
                    region_excerpt: truncate_chars(&region_text, MAX_EXCERPT_CHARS),
                });
            }
        }

        HarnessExplainReport {
            harness_id: sim.harness_id,
            identified_from_argv,
            current_state: self.state,
            current_source: self.source,
            predicted_state: decision.state,
            predicted_source: decision.source,
            state_change_seq: self.state_change_seq,
            completion_seq: self.completion_seq,
            unseen_done: self.unseen_done(),
            hook_active: self.hook_active,
            hook_authoritative: self.hook_authoritative(),
            last_hook_seq: self.last_hook_seq,
            session_ref: self.session_ref.clone(),
            screen_scan_skipped: decision.screen_scan_skipped,
            frozen_by_rule: decision.frozen_by_rule,
            visible_blocker_override: decision.visible_blocker_override,
            pending_idle: sim.pending_idle,
            osc_title: input.osc_title.clone(),
            osc_progress: input.osc_progress.clone(),
            winning_rule_id: decision.winning_rule_id,
            rule_traces,
        }
    }
}

/// Extracts OSC 0/2 terminal title and OSC 9;4 progress payloads from a raw terminal chunk.
/// Requires an explicit BEL (`0x07`) or ST (`ESC \`) terminator so incomplete split chunks
/// are never misinterpreted as truncated payloads.
pub fn extract_osc_from_chunk(raw: &str) -> (Option<String>, Option<String>) {
    let mut title = None;
    let mut progress = None;
    let bytes = raw.as_bytes();
    let mut i = 0usize;

    while i + 1 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b']' {
            let start = i + 2;
            let mut end = start;
            let mut terminated = false;
            let mut next_i = bytes.len();
            while end < bytes.len() {
                if bytes[end] == 0x07 {
                    terminated = true;
                    next_i = end + 1;
                    break;
                }
                if bytes[end] == 0x1b && end + 1 < bytes.len() && bytes[end + 1] == b'\\' {
                    terminated = true;
                    next_i = end + 2;
                    break;
                }
                end += 1;
            }
            if terminated {
                if let Ok(payload) = std::str::from_utf8(&bytes[start..end]) {
                    if let Some(rest) = payload
                        .strip_prefix("0;")
                        .or_else(|| payload.strip_prefix("2;"))
                    {
                        title = Some(rest.to_string());
                    } else if let Some(rest) = payload.strip_prefix("9;4;") {
                        progress = Some(rest.to_string());
                    }
                }
                i = next_i;
                continue;
            }
            break;
        }
        i += 1;
    }

    (title, progress)
}

/// Strips ANSI CSI, OSC, DCS/APC/PM/SOS, ISO-2022 charset switches, and simple escape sequences
/// from terminal output while strictly preserving valid UTF-8 boundaries and `\r`/`\n` semantics.
pub fn strip_ansi_escapes(raw: &str) -> String {
    if !raw.as_bytes().contains(&0x1b) {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    let mut text_start = 0usize;

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if text_start < i
                && let Ok(seg) = std::str::from_utf8(&bytes[text_start..i])
            {
                out.push_str(seg);
            }
            if i + 1 >= bytes.len() {
                i += 1;
                text_start = i;
                break;
            }
            match bytes[i + 1] {
                b'[' => {
                    // CSI sequence: ESC [ (0x20..=0x3f)* (0x40..=0x7e)
                    i += 2;
                    while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC sequence terminated by BEL (0x07) or ST (ESC \)
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                b'P' | b'_' | b'^' | b'X' => {
                    // ST-terminated DCS (ESC P), APC (ESC _), PM (ESC ^), SOS (ESC X)
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                b'(' | b')' | b'*' | b'+' | b'-' | b'.' | b'/' => {
                    // 3-byte ISO-2022 charset switches (e.g. ESC ( B)
                    if i + 2 < bytes.len() && bytes[i + 2] < 0x80 {
                        i += 3;
                    } else {
                        i += 2;
                    }
                }
                b if b < 0x80 => {
                    i += 2;
                }
                _ => {
                    // Non-ASCII lead byte after ESC: advance only 1 byte so UTF-8 boundary is preserved.
                    i += 1;
                }
            }
            text_start = i;
            continue;
        }
        i += 1;
    }

    if text_start < bytes.len()
        && let Ok(seg) = std::str::from_utf8(&bytes[text_start..])
    {
        out.push_str(seg);
    }
    out
}

fn normalize_screen_lines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut cur_line = String::new();
    let mut pending_cr = false;
    for ch in text.chars() {
        if ch == '\r' {
            pending_cr = true;
        } else if ch == '\n' {
            pending_cr = false;
            out.push_str(&cur_line);
            out.push('\n');
            cur_line.clear();
        } else {
            if pending_cr {
                cur_line.clear();
                pending_cr = false;
            }
            cur_line.push(ch);
        }
    }
    out.push_str(&cur_line);
    out
}

/// Extracts the requested [`ScreenRegion`] from already-cleaned screen text and OSC metadata.
pub fn extract_region(
    region: ScreenRegion,
    cleaned_screen: &str,
    input: &DetectionInput,
    custom_prompt_markers: &[String],
) -> String {
    match region {
        ScreenRegion::OscTitle => input.osc_title.clone().unwrap_or_default(),
        ScreenRegion::OscProgress => input.osc_progress.clone().unwrap_or_default(),
        ScreenRegion::WholeRecent => cleaned_screen.to_string(),
        ScreenRegion::BottomLines(n) => {
            if n == 0 {
                return String::new();
            }
            let lines: Vec<&str> = cleaned_screen.lines().collect();
            let start = lines.len().saturating_sub(n);
            lines[start..].join("\n")
        }
        ScreenRegion::BottomNonEmptyLines(n) => {
            if n == 0 {
                return String::new();
            }
            let lines: Vec<&str> = cleaned_screen
                .lines()
                .filter(|l| !l.trim().is_empty())
                .collect();
            let start = lines.len().saturating_sub(n);
            lines[start..].join("\n")
        }
        ScreenRegion::TopNonEmptyLines(n) => {
            if n == 0 {
                return String::new();
            }
            cleaned_screen
                .lines()
                .filter(|l| !l.trim().is_empty())
                .take(n)
                .collect::<Vec<_>>()
                .join("\n")
        }
        ScreenRegion::AfterLastHorizontalRule => {
            let lines: Vec<&str> = cleaned_screen.lines().collect();
            let Some(pos) = lines.iter().rposition(|l| is_horizontal_rule(l)) else {
                return String::new();
            };
            lines[pos + 1..].join("\n")
        }
        ScreenRegion::AfterLastPromptMarker => {
            let lines: Vec<&str> = cleaned_screen.lines().collect();
            let Some(pos) = lines
                .iter()
                .rposition(|l| starts_with_prompt_marker(l, custom_prompt_markers))
            else {
                return String::new();
            };
            lines[pos..].join("\n")
        }
        ScreenRegion::PromptBoxBody => extract_prompt_box_body(cleaned_screen),
    }
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.chars().count() < 3 {
        return false;
    }
    trimmed
        .chars()
        .all(|c| matches!(c, '─' | '━' | '═' | '╌' | '╍' | '┄' | '┅' | '-' | '_' | '='))
}

fn is_box_top(line: &str) -> bool {
    let t = line.trim();
    t.chars().count() >= 3
        && t.starts_with(['╭', '┌', '╔', '┏'])
        && t.ends_with(['╮', '┐', '╗', '┓'])
}

fn is_box_bottom(line: &str) -> bool {
    let t = line.trim();
    t.chars().count() >= 3
        && t.starts_with(['╰', '└', '╚', '┗'])
        && t.ends_with(['╯', '┘', '╝', '┛'])
}

fn strip_box_sides(line: &str) -> &str {
    let t = line.trim();
    let stripped = t.strip_prefix(['│', '┃', '║', '|']).unwrap_or(t);
    stripped
        .strip_suffix(['│', '┃', '║', '|'])
        .unwrap_or(stripped)
        .trim()
}

fn extract_prompt_box_body(screen: &str) -> String {
    let lines: Vec<&str> = screen.lines().collect();
    if let Some(bottom_idx) = lines.iter().rposition(|l| is_box_bottom(l))
        && let Some(top_idx) = lines[..bottom_idx].iter().rposition(|l| is_box_top(l))
    {
        return lines[top_idx + 1..bottom_idx]
            .iter()
            .map(|l| strip_box_sides(l))
            .collect::<Vec<_>>()
            .join("\n");
    }

    // Fallback: two horizontal rules enclosing the bottom prompt box.
    let hr_indices: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| is_horizontal_rule(l).then_some(i))
        .collect();
    if hr_indices.len() >= 2 {
        let start = hr_indices[hr_indices.len() - 2];
        let end = hr_indices[hr_indices.len() - 1];
        if end > start + 1 {
            return lines[start + 1..end]
                .iter()
                .map(|l| strip_box_sides(l))
                .collect::<Vec<_>>()
                .join("\n");
        }
    }
    String::new()
}

fn starts_with_prompt_marker(line: &str, custom_markers: &[String]) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    for marker in custom_markers {
        if !marker.is_empty() && trimmed.starts_with(marker.as_str()) {
            return true;
        }
    }
    const DEFAULT_MARKERS: &[&str] = &[">", "❯", "›", "»", "➜", "λ", "$"];
    DEFAULT_MARKERS.iter().any(|m| {
        trimmed == *m
            || trimmed
                .strip_prefix(m)
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    })
}

fn tail_str_bounded(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

// ---------------------------------------------------------------------------
// Compiled-in TOML manifests for all 9 supported harnesses
// ---------------------------------------------------------------------------

const MANIFEST_ARAH_AGENT: &str = r#"
id = "arah-agent"
display_name = "Arah Agent"
aliases = ["arah", "arah-agent-bare", "arah-agent-arah", "arah-agent-demotic", "arah-agent-science"]
argv_patterns = ["arah-agent"]
prompt_markers = ["arah>", "❯", ">"]
full_lifecycle_hooks = true

[[rules]]
id = "arah_overlay_freeze"
description = "Freeze state while inspector, model picker, or transcript overlay is open"
region = { top_non_empty_lines = 6 }
state = "unknown"
priority = 200
skip_state_update = true
any = [
  { contains = "Select Model" },
  { contains = "Transcript Viewer" },
  { contains = "Keybind Help" },
]

[[rules]]
id = "arah_decision_gate_blocker"
description = "Pending decision gate or tool approval prompt"
region = { bottom_non_empty_lines = 12 }
state = "blocked"
priority = 110
visible_blocker = true
any = [
  { contains = "Decision Gate:" },
  { contains = "Approve tool call?" },
  { regex = "(?i)\\[(y/n|approve/reject)\\]" },
]

[[rules]]
id = "arah_osc_progress_blocked"
description = "OSC 9;4 error/paused progress indicator"
region = "osc_progress"
state = "blocked"
priority = 95
visible_blocker = true
any = [{ regex = "^[24](?:;|$)" }]

[[rules]]
id = "arah_osc_progress_working"
description = "OSC 9;4 active or indeterminate progress indicator"
region = "osc_progress"
state = "working"
priority = 90
any = [{ regex = "^[13](?:;|$)" }]

[[rules]]
id = "arah_working_spinner"
description = "Active agent turn or tool execution spinner"
region = { bottom_non_empty_lines = 2 }
state = "working"
priority = 60
any = [
  { regex = "[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]" },
  { contains = "Thinking..." },
  { contains = "Running tool" },
  { contains = "Esc to cancel" },
]

[[rules]]
id = "arah_visible_idle_prompt"
description = "Explicit arah-agent prompt ready for input"
region = { bottom_non_empty_lines = 6 }
state = "idle"
priority = 40
visible_idle = true
any = [
  { line_regex = "^\\s*(arah>|❯|>)\\s*$" },
  { contains = "Ready for prompt" },
]
"#;

const MANIFEST_CLAUDE: &str = r#"
id = "claude"
display_name = "Claude Code"
aliases = ["claude-code"]
argv_patterns = ["@anthropic-ai/claude-code", "claude-code"]
prompt_markers = ["❯", ">"]
full_lifecycle_hooks = true

[[rules]]
id = "claude_overlay_freeze"
description = "Freeze state during transcript viewer, model picker, or help modal"
region = { top_non_empty_lines = 8 }
state = "unknown"
priority = 200
skip_state_update = true
any = [
  { contains = "Showing detailed transcript" },
  { contains = "Transcript Viewer" },
  { contains = "Select model" },
  { contains = "Resume session" },
]

[[rules]]
id = "claude_permission_blocker"
description = "Claude Code permission or tool approval prompt"
region = { bottom_non_empty_lines = 14 }
state = "blocked"
priority = 110
visible_blocker = true
any = [
  { contains = "Do you want to proceed?" },
  { contains = "Allow once" },
  { contains = "Allow for this session" },
  { regex = "(?i)allow\\s+this\\s+(command|tool|edit)" },
]

[[rules]]
id = "claude_osc_title_working"
description = "OSC title spinner indicating active work"
region = "osc_title"
state = "working"
priority = 85
any = [{ regex = "[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏✳⠐]" }]

[[rules]]
id = "claude_working_status"
description = "Active Claude Code thinking or tool execution"
region = { bottom_non_empty_lines = 2 }
state = "working"
priority = 60
any = [
  { contains = "esc to interrupt" },
  { contains = "Esc to interrupt" },
  { regex = "[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]" },
  { regex = "(?i)(thinking|clauding|running)\\.{2,3}" },
]

[[rules]]
id = "claude_prompt_box_idle"
description = "Empty prompt box visible"
region = "prompt_box_body"
state = "idle"
priority = 45
visible_idle = true
any = [{ line_regex = "^\\s*[❯>]\\s*$" }]

[[rules]]
id = "claude_bottom_idle"
description = "Idle prompt marker at bottom of screen"
region = { bottom_non_empty_lines = 6 }
state = "idle"
priority = 40
visible_idle = true
any = [{ line_regex = "^\\s*[❯>]\\s*$" }]
"#;

const MANIFEST_CODEX: &str = r#"
id = "codex"
display_name = "Codex CLI"
aliases = ["openai-codex"]
argv_patterns = ["@openai/codex", "codex"]
prompt_markers = ["›", ">"]
full_lifecycle_hooks = false

[[rules]]
id = "codex_overlay_freeze"
description = "Freeze state during model or approval policy picker"
region = { top_non_empty_lines = 8 }
state = "unknown"
priority = 200
skip_state_update = true
any = [
  { contains = "Select Model and Reasoning" },
  { contains = "Transcript Viewer" },
]

[[rules]]
id = "codex_approval_blocker"
description = "Codex command or patch approval prompt"
region = { bottom_non_empty_lines = 14 }
state = "blocked"
priority = 110
visible_blocker = true
any = [
  { contains = "Would you like to run the following command?" },
  { contains = "Approve and run" },
  { contains = "Yes, proceed" },
  { regex = "(?i)allow\\s+codex\\s+to" },
]

[[rules]]
id = "codex_osc_progress_blocked"
description = "OSC 9;4 error/paused progress indicator"
region = "osc_progress"
state = "blocked"
priority = 95
visible_blocker = true
any = [{ regex = "^[24](?:;|$)" }]

[[rules]]
id = "codex_osc_progress_working"
description = "OSC 9;4 progress active"
region = "osc_progress"
state = "working"
priority = 90
any = [{ regex = "^[13](?:;|$)" }]

[[rules]]
id = "codex_working_status"
description = "Codex active reasoning or command execution"
region = { bottom_non_empty_lines = 2 }
state = "working"
priority = 60
any = [
  { contains = "Working (" },
  { contains = "esc to interrupt" },
  { regex = "[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]" },
]

[[rules]]
id = "codex_idle_prompt"
description = "Codex prompt ready after divider"
region = { bottom_non_empty_lines = 6 }
state = "idle"
priority = 40
visible_idle = true
any = [
  { line_regex = "^\\s*[›>]\\s*$" },
  { contains = "Ask Codex to do anything" },
]
"#;

const MANIFEST_ANTIGRAVITY: &str = r#"
id = "antigravity"
display_name = "Antigravity CLI"
aliases = ["agy", "antigravity-cli"]
argv_patterns = ["antigravity"]
prompt_markers = ["agy>", "❯", ">"]
full_lifecycle_hooks = false

[[rules]]
id = "agy_overlay_freeze"
description = "Freeze state during model or command palette overlay"
region = { top_non_empty_lines = 6 }
state = "unknown"
priority = 200
skip_state_update = true
any = [
  { contains = "Command Palette" },
  { contains = "Switch Model" },
]

[[rules]]
id = "agy_approval_blocker"
description = "Antigravity confirmation or tool approval prompt"
region = { bottom_non_empty_lines = 12 }
state = "blocked"
priority = 110
visible_blocker = true
any = [
  { contains = "Confirm action" },
  { contains = "Allow tool execution" },
  { regex = "(?i)\\[y/n\\]" },
]

[[rules]]
id = "agy_osc_progress_blocked"
description = "OSC 9;4 error/paused progress indicator"
region = "osc_progress"
state = "blocked"
priority = 95
visible_blocker = true
any = [{ regex = "^[24](?:;|$)" }]

[[rules]]
id = "agy_osc_progress_working"
description = "OSC 9;4 active progress"
region = "osc_progress"
state = "working"
priority = 90
any = [{ regex = "^[13](?:;|$)" }]

[[rules]]
id = "agy_working_spinner"
description = "Antigravity active generation or tool execution"
region = { bottom_non_empty_lines = 2 }
state = "working"
priority = 60
any = [
  { regex = "[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]" },
  { contains = "Thinking..." },
  { contains = "Generating..." },
  { contains = "Esc to cancel" },
]

[[rules]]
id = "agy_idle_prompt"
description = "Antigravity ready prompt"
region = { bottom_non_empty_lines = 6 }
state = "idle"
priority = 40
visible_idle = true
any = [
  { line_regex = "^\\s*(agy>|❯|>)\\s*$" },
]
"#;

const MANIFEST_KIMI: &str = r#"
id = "kimi"
display_name = "Kimi CLI"
aliases = ["kimi-cli", "kimi-code"]
argv_patterns = ["kimi_cli", "kimi-cli", "kimi"]
prompt_markers = ["kimi>", "❯", ">"]
full_lifecycle_hooks = false

[[rules]]
id = "kimi_overlay_freeze"
description = "Freeze state during model selector or history overlay"
region = { top_non_empty_lines = 6 }
state = "unknown"
priority = 200
skip_state_update = true
any = [
  { contains = "Select Model" },
  { contains = "Session History" },
]

[[rules]]
id = "kimi_approval_blocker"
description = "Kimi tool approval prompt"
region = { bottom_non_empty_lines = 12 }
state = "blocked"
priority = 110
visible_blocker = true
any = [
  { contains = "Approve this action?" },
  { contains = "Allow once" },
  { regex = "(?i)approve.*\\[(y/n|a/d)\\]" },
]

[[rules]]
id = "kimi_working_spinner"
description = "Kimi active thinking or tool call"
region = { bottom_non_empty_lines = 2 }
state = "working"
priority = 60
any = [
  { regex = "[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]" },
  { contains = "Thinking..." },
  { contains = "Calling tool" },
]

[[rules]]
id = "kimi_idle_prompt"
description = "Kimi interactive prompt ready"
region = { bottom_non_empty_lines = 6 }
state = "idle"
priority = 40
visible_idle = true
any = [
  { line_regex = "^\\s*(kimi>|❯|>)\\s*$" },
]
"#;

const MANIFEST_PI: &str = r#"
id = "pi"
display_name = "Pi Coding Agent"
aliases = ["omp", "oh-my-pi", "pi-coding-agent"]
argv_patterns = ["oh-my-pi", "pi-coding-agent"]
prompt_markers = ["❯", ">"]
full_lifecycle_hooks = true

[[rules]]
id = "pi_overlay_freeze"
description = "Freeze state during tree navigator or model selector"
region = { top_non_empty_lines = 6 }
state = "unknown"
priority = 200
skip_state_update = true
any = [
  { contains = "Session Tree" },
  { contains = "Select Model" },
]

[[rules]]
id = "pi_approval_blocker"
description = "Pi extension or command confirmation prompt"
region = { bottom_non_empty_lines = 12 }
state = "blocked"
priority = 110
visible_blocker = true
any = [
  { contains = "Allow command?" },
  { contains = "Confirm execution" },
  { regex = "(?i)\\[y/n\\]" },
]

[[rules]]
id = "pi_working_spinner"
description = "Pi active streaming or tool execution"
region = { bottom_non_empty_lines = 2 }
state = "working"
priority = 60
any = [
  { regex = "[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]" },
  { contains = "Streaming..." },
  { contains = "Working..." },
  { contains = "Esc to abort" },
]

[[rules]]
id = "pi_idle_prompt"
description = "Pi ready prompt"
region = { bottom_non_empty_lines = 6 }
state = "idle"
priority = 40
visible_idle = true
any = [
  { line_regex = "^\\s*[❯>]\\s*$" },
]
"#;

const MANIFEST_OPENCODE: &str = r#"
id = "opencode"
display_name = "OpenCode"
aliases = ["open-code"]
argv_patterns = ["opencode", "open-code"]
prompt_markers = ["❯", ">"]
full_lifecycle_hooks = true

[[rules]]
id = "opencode_overlay_freeze"
description = "Freeze state during model picker or command dialog"
region = { top_non_empty_lines = 8 }
state = "unknown"
priority = 200
skip_state_update = true
any = [
  { contains = "Select model" },
  { contains = "Switch session" },
]

[[rules]]
id = "opencode_permission_blocker"
description = "OpenCode permission confirmation dialog"
region = { bottom_non_empty_lines = 12 }
state = "blocked"
priority = 110
visible_blocker = true
any = [
  { contains = "Permission required" },
  { contains = "Allow once" },
  { contains = "Allow always" },
]

[[rules]]
id = "opencode_working_status"
description = "OpenCode active agent generation"
region = { bottom_non_empty_lines = 2 }
state = "working"
priority = 60
any = [
  { regex = "[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]" },
  { contains = "esc interrupt" },
  { contains = "Generating..." },
]

[[rules]]
id = "opencode_idle_prompt"
description = "OpenCode prompt box ready"
region = { bottom_non_empty_lines = 6 }
state = "idle"
priority = 40
visible_idle = true
any = [
  { contains = "Ask anything..." },
  { line_regex = "^\\s*[❯>]\\s*$" },
]
"#;

const MANIFEST_GEMINI: &str = r#"
id = "gemini"
display_name = "Gemini CLI"
aliases = ["gemini-cli"]
argv_patterns = ["@google/gemini-cli", "gemini-cli", "gemini"]
prompt_markers = [">", "❯"]
full_lifecycle_hooks = false

[[rules]]
id = "gemini_overlay_freeze"
description = "Freeze state during theme or settings dialog"
region = { top_non_empty_lines = 8 }
state = "unknown"
priority = 200
skip_state_update = true
any = [
  { contains = "Select Theme" },
  { contains = "Gemini Settings" },
  { contains = "Settings (Esc to close)" },
]

[[rules]]
id = "gemini_approval_blocker"
description = "Gemini CLI tool execution confirmation"
region = { bottom_non_empty_lines = 14 }
state = "blocked"
priority = 110
visible_blocker = true
any = [
  { contains = "Allow execution" },
  { contains = "Yes, allow once" },
  { contains = "Yes, allow always" },
  { contains = "Do you want to proceed?" },
]

[[rules]]
id = "gemini_working_status"
description = "Gemini CLI active response or tool execution"
region = { bottom_non_empty_lines = 2 }
state = "working"
priority = 60
any = [
  { regex = "[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]" },
  { contains = "esc to cancel" },
  { contains = "Responding..." },
]

[[rules]]
id = "gemini_idle_prompt"
description = "Gemini CLI prompt ready"
region = { bottom_non_empty_lines = 6 }
state = "idle"
priority = 40
visible_idle = true
any = [
  { contains = "Type your message" },
  { line_regex = "^\\s*[>❯]\\s*$" },
]
"#;

const MANIFEST_CURSOR: &str = r#"
id = "cursor"
display_name = "Cursor Agent"
aliases = ["cursor-agent"]
argv_patterns = ["cursor-agent", "cursor"]
prompt_markers = [">", "❯"]
full_lifecycle_hooks = true

[[rules]]
id = "cursor_overlay_freeze"
description = "Freeze state during model picker or modal overlay"
region = { top_non_empty_lines = 6 }
state = "unknown"
priority = 200
skip_state_update = true
any = [
  { contains = "Select Model" },
  { contains = "Transcript Viewer" },
]

[[rules]]
id = "cursor_approval_blocker"
description = "Cursor Agent command approval prompt"
region = { bottom_non_empty_lines = 12 }
state = "blocked"
priority = 110
visible_blocker = true
any = [
  { contains = "Run command?" },
  { contains = "Approve command?" },
  { contains = "Approve and run" },
  { contains = "Allow once" },
]

[[rules]]
id = "cursor_working_status"
description = "Cursor Agent active execution"
region = { bottom_non_empty_lines = 2 }
state = "working"
priority = 60
any = [
  { regex = "[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]" },
  { contains = "Working..." },
  { contains = "Ctrl+C to cancel" },
]

[[rules]]
id = "cursor_idle_prompt"
description = "Cursor Agent prompt ready"
region = { bottom_non_empty_lines = 6 }
state = "idle"
priority = 40
visible_idle = true
any = [
  { line_regex = "^\\s*[>❯]\\s*$" },
  { contains = "Add a follow-up" },
]
"#;

const BUILTIN_HARNESS_MANIFESTS: &[(&str, &str)] = &[
    ("arah-agent", MANIFEST_ARAH_AGENT),
    ("claude", MANIFEST_CLAUDE),
    ("codex", MANIFEST_CODEX),
    ("antigravity", MANIFEST_ANTIGRAVITY),
    ("kimi", MANIFEST_KIMI),
    ("pi", MANIFEST_PI),
    ("opencode", MANIFEST_OPENCODE),
    ("gemini", MANIFEST_GEMINI),
    ("cursor", MANIFEST_CURSOR),
];

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn all_nine_builtin_manifests_compile_and_resolve_aliases() {
        let reg = HarnessManifestRegistry::with_builtins();
        let ids = reg.list_ids();
        for expected in [
            "antigravity",
            "arah-agent",
            "claude",
            "codex",
            "cursor",
            "gemini",
            "kimi",
            "opencode",
            "pi",
        ] {
            assert!(
                ids.iter().any(|id| id == expected),
                "missing builtin manifest '{expected}'"
            );
        }
        assert_eq!(ids.len(), 9);
        assert_eq!(reg.resolve_id("agy"), Some("antigravity"));
        assert_eq!(reg.resolve_id("omp"), Some("pi"));
        assert_eq!(reg.resolve_id("claude-code"), Some("claude"));
        assert_eq!(reg.resolve_id("cursor-agent"), Some("cursor"));
    }

    #[test]
    fn dos_bounds_reject_excess_rules_depth_matchers_and_chars() {
        // Excess rules
        let mut too_many = Vec::new();
        for i in 0..=MAX_RULES {
            too_many.push(DetectionRule {
                id: format!("r_{i}"),
                description: String::new(),
                region: ScreenRegion::WholeRecent,
                state: AgentLifecycleState::Working,
                priority: 1,
                skip_state_update: false,
                visible_blocker: false,
                visible_idle: false,
                all: vec![RuleGate::Contains("x".into())],
                any: Vec::new(),
                not: Vec::new(),
            });
        }
        let err = CompiledHarnessManifest::compile(HarnessManifest {
            id: "dos".into(),
            display_name: "DoS".into(),
            aliases: Vec::new(),
            argv_patterns: Vec::new(),
            prompt_markers: Vec::new(),
            full_lifecycle_hooks: false,
            rules: too_many,
        })
        .unwrap_err();
        assert!(err.to_string().contains("MAX_RULES"));

        // Excess gate depth
        let mut deep = RuleGate::Contains("leaf".into());
        for _ in 0..MAX_GATE_DEPTH {
            deep = RuleGate::Not(Box::new(deep));
        }
        let err = CompiledHarnessManifest::compile(HarnessManifest {
            id: "deep".into(),
            display_name: "Deep".into(),
            aliases: Vec::new(),
            argv_patterns: Vec::new(),
            prompt_markers: Vec::new(),
            full_lifecycle_hooks: false,
            rules: vec![DetectionRule {
                id: "deep_rule".into(),
                description: String::new(),
                region: ScreenRegion::WholeRecent,
                state: AgentLifecycleState::Working,
                priority: 1,
                skip_state_update: false,
                visible_blocker: false,
                visible_idle: false,
                all: vec![deep],
                any: Vec::new(),
                not: Vec::new(),
            }],
        })
        .unwrap_err();
        assert!(err.to_string().contains("MAX_GATE_DEPTH"));

        // Excess matcher chars
        let long = "a".repeat(MAX_MATCHER_CHARS + 1);
        let err = CompiledHarnessManifest::compile(HarnessManifest {
            id: "long".into(),
            display_name: "Long".into(),
            aliases: Vec::new(),
            argv_patterns: Vec::new(),
            prompt_markers: Vec::new(),
            full_lifecycle_hooks: false,
            rules: vec![DetectionRule {
                id: "long_rule".into(),
                description: String::new(),
                region: ScreenRegion::WholeRecent,
                state: AgentLifecycleState::Working,
                priority: 1,
                skip_state_update: false,
                visible_blocker: false,
                visible_idle: false,
                all: vec![RuleGate::Contains(long)],
                any: Vec::new(),
                not: Vec::new(),
            }],
        })
        .unwrap_err();
        assert!(err.to_string().contains("MAX_MATCHER_CHARS"));
    }

    #[test]
    fn layer1_unwraps_node_bun_python_and_shell_wrappers() {
        assert_eq!(
            identify_harness_from_argv(&[
                "node".into(),
                "/usr/local/lib/node_modules/@anthropic-ai/claude-code/cli.js".into(),
                "--model".into(),
                "opus".into(),
            ]),
            Some("claude".into())
        );
        assert_eq!(
            identify_harness_from_argv(&[
                "python3".into(),
                "-m".into(),
                "kimi_cli".into(),
                "--print".into(),
            ]),
            Some("kimi".into())
        );
        assert_eq!(
            identify_harness_from_argv(&[
                "bash".into(),
                "-lc".into(),
                "FOO=1 exec bun run /opt/opencode/index.ts".into(),
            ]),
            Some("opencode".into())
        );
        assert_eq!(
            identify_harness_from_argv(&[
                "/usr/bin/env".into(),
                "node".into(),
                "/opt/codex/bin/codex.js".into(),
            ]),
            Some("codex".into())
        );
        assert_eq!(
            identify_harness_from_argv(&["sh".into(), "-c".into(), "agy chat".into()]),
            Some("antigravity".into())
        );
    }

    #[test]
    fn layer2_full_hook_authority_skips_screen_and_enforces_monotonic_seq() {
        let reg = HarnessManifestRegistry::with_builtins();
        let mut arb = HarnessLifecycleArbiter::new("claude", &reg);

        assert!(arb.report_hook_state(1, AgentLifecycleState::Working, Some("sess_1".into())));
        assert!(arb.hook_authoritative());
        // Stale/duplicate seq rejected
        assert!(!arb.report_hook_state(1, AgentLifecycleState::Idle, None));
        assert_eq!(arb.state(), AgentLifecycleState::Working);

        // Screen blocker text is skipped while full-lifecycle hook is authoritative
        let input = DetectionInput {
            screen_text: "Do you want to proceed?\nAllow once".into(),
            ..Default::default()
        };
        let dec = arb.evaluate(&input);
        assert!(dec.screen_scan_skipped);
        assert_eq!(dec.state, AgentLifecycleState::Working);

        let exp = arb.explain(&input);
        assert!(exp.screen_scan_skipped);
        assert_eq!(exp.predicted_state, AgentLifecycleState::Working);

        // Hook transitions Working -> Done, then mark_seen -> Idle
        assert!(arb.report_hook_state(2, AgentLifecycleState::Done, None));
        assert_eq!(arb.state(), AgentLifecycleState::Done);
        assert!(arb.unseen_done());
        assert!(arb.completion_seq().is_some());
        assert!(arb.mark_seen());
        assert_eq!(arb.state(), AgentLifecycleState::Idle);
        assert!(!arb.unseen_done());
    }

    #[test]
    fn layer3_visible_blocker_overrides_non_full_lifecycle_hook() {
        let reg = HarnessManifestRegistry::with_builtins();
        // codex manifest has full_lifecycle_hooks = false
        let mut arb = HarnessLifecycleArbiter::new("codex", &reg);
        assert!(arb.report_hook_state(1, AgentLifecycleState::Working, None));
        assert!(!arb.hook_authoritative());

        let blocker = DetectionInput {
            screen_text: "Would you like to run the following command?\nApprove and run".into(),
            ..Default::default()
        };
        let dec = arb.evaluate(&blocker);
        assert!(dec.visible_blocker_override);
        assert_eq!(dec.state, AgentLifecycleState::Blocked);
        assert_eq!(dec.source, DetectionSource::ScreenManifest);

        // Once blocker clears, resumes partial hook state
        let cleared = DetectionInput {
            screen_text: "Working (12s) esc to interrupt".into(),
            ..Default::default()
        };
        let dec2 = arb.evaluate(&cleared);
        assert_eq!(dec2.state, AgentLifecycleState::Working);
        assert_eq!(dec2.source, DetectionSource::Hook);
    }

    #[test]
    fn layer4_hysteresis_holds_plain_idle_for_3_checks_and_bypasses_on_visible_idle_or_overlay() {
        let reg = HarnessManifestRegistry::with_builtins();
        let mut arb = HarnessLifecycleArbiter::new("codex", &reg);

        // Enter Working
        let working = DetectionInput {
            screen_text: "Working (2s) esc to interrupt".into(),
            now_ms: Some(1_000),
            ..Default::default()
        };
        let d0 = arb.evaluate(&working);
        assert_eq!(d0.state, AgentLifecycleState::Working);

        // Overlay freeze keeps state locked even if idle prompt appears below
        let overlay = DetectionInput {
            screen_text: "Select Model and Reasoning\n---\n› ".into(),
            now_ms: Some(1_050),
            ..Default::default()
        };
        let df = arb.evaluate(&overlay);
        assert!(df.frozen_by_rule.is_some());
        assert_eq!(df.state, AgentLifecycleState::Working);

        // Plain idle (no rule match) held on checks 1 & 2, confirmed on check 3
        let blank1 = DetectionInput {
            screen_text: "output chunk".into(),
            now_ms: Some(1_100),
            ..Default::default()
        };
        let d1 = arb.evaluate(&blank1);
        assert_eq!(d1.state, AgentLifecycleState::Working);
        assert_eq!(d1.source, DetectionSource::Hysteresis);

        let blank2 = DetectionInput {
            screen_text: "output chunk".into(),
            now_ms: Some(1_300),
            ..Default::default()
        };
        let d2 = arb.evaluate(&blank2);
        assert_eq!(d2.state, AgentLifecycleState::Working);

        let blank3 = DetectionInput {
            screen_text: "output chunk".into(),
            now_ms: Some(1_500),
            ..Default::default()
        };
        let d3 = arb.evaluate(&blank3);
        assert_eq!(d3.state, AgentLifecycleState::Done);
        assert_eq!(d3.source, DetectionSource::Hysteresis);
        assert!(arb.unseen_done());

        // Start working again; explicit visible_idle bypasses hysteresis immediately
        arb.evaluate(&working);
        assert_eq!(arb.state(), AgentLifecycleState::Working);
        let vis_idle = DetectionInput {
            screen_text: "Done editing.\n› ".into(),
            now_ms: Some(2_000),
            ..Default::default()
        };
        let d4 = arb.evaluate(&vis_idle);
        assert_eq!(d4.state, AgentLifecycleState::Done);
        assert_eq!(d4.source, DetectionSource::ScreenManifest);
    }

    #[test]
    fn screen_regions_osc_extraction_and_user_override_hot_reload_work() {
        let raw = "\x1b]0;⠋ Building\x07\x1b]9;4;1;42\x1b\\\x1b[32mhello\x1b[0m\n──────────\n╭───────╮\n│ >     │\n╰───────╯\n";
        let (title, prog) = extract_osc_from_chunk(raw);
        assert_eq!(title.as_deref(), Some("⠋ Building"));
        assert_eq!(prog.as_deref(), Some("1;42"));

        let cleaned = strip_ansi_escapes(raw);
        let input = DetectionInput {
            screen_text: cleaned.clone(),
            osc_title: title,
            osc_progress: prog,
            ..Default::default()
        };
        assert_eq!(
            extract_region(ScreenRegion::PromptBoxBody, &cleaned, &input, &[]),
            ">"
        );
        assert!(
            extract_region(ScreenRegion::AfterLastHorizontalRule, &cleaned, &input, &[])
                .contains('>')
        );

        let tmp = TempDir::new().unwrap();
        let override_toml = r#"
id = "custom-harness"
display_name = "Custom Harness"
aliases = ["mycustom"]
full_lifecycle_hooks = false

[[rules]]
id = "custom_block"
region = "whole_recent"
state = "blocked"
priority = 100
visible_blocker = true
all = [{ contains = "NEED_HUMAN" }]
"#;
        std::fs::write(tmp.path().join("custom.toml"), override_toml).unwrap();
        let mut reg = HarnessManifestRegistry::with_override_dir(tmp.path().to_path_buf());
        assert!(reg.get("mycustom").is_some());

        let rep = reg.reload();
        assert!(rep.loaded_overrides.contains(&"custom-harness".to_string()));
        assert!(rep.errors.is_empty());

        // Deleting override clears compiled manifest on refresh_manifest
        let mut custom_arb = HarnessLifecycleArbiter::new("custom-harness", &reg);
        let blk = custom_arb.evaluate(&DetectionInput {
            screen_text: "NEED_HUMAN".into(),
            ..Default::default()
        });
        assert_eq!(blk.state, AgentLifecycleState::Blocked);

        std::fs::remove_file(tmp.path().join("custom.toml")).unwrap();
        let rep2 = reg.reload();
        assert!(rep2.loaded_overrides.is_empty());
        custom_arb.refresh_manifest(&reg);
        let after_del = custom_arb.evaluate(&DetectionInput {
            screen_text: "NEED_HUMAN".into(),
            ..Default::default()
        });
        assert!(after_del.winning_rule_id.is_none());

        // Oversized (>256 KiB) manifest file is rejected without loading
        std::fs::write(
            tmp.path().join("huge.toml"),
            "a".repeat((MAX_MANIFEST_FILE_BYTES as usize) + 64),
        )
        .unwrap();
        let rep3 = reg.reload();
        assert!(rep3.errors.iter().any(|e| e.contains("limit")));
    }

    #[test]
    fn iter2_argv_safety_ansi_utf8_hysteresis_rate_limit_and_osc_precision() {
        // P0-1: ["env", "-u"] must NEVER panic
        assert_eq!(
            identify_harness_from_argv(&["env".into(), "-u".into()]),
            None
        );
        assert_eq!(
            identify_harness_from_argv(&["sudo".into(), "-u".into()]),
            None
        );

        // P1-4: non-wrapper binaries and substrings ("omp"/"agy") do not false-positive
        assert_eq!(
            identify_harness_from_argv(&["cat".into(), "/tmp/claude-code.log".into()]),
            None
        );
        assert_eq!(
            identify_harness_from_argv(&["gcc".into(), "compile.c".into()]),
            None
        );
        assert_eq!(
            identify_harness_from_argv(&["echo".into(), "strategy".into()]),
            None
        );
        assert_eq!(
            identify_harness_from_argv(&["omp".into(), "-p".into(), "hi".into()]),
            Some("pi".into())
        );
        assert_eq!(
            identify_harness_from_argv(&["agy".into(), "run".into()]),
            Some("antigravity".into())
        );

        // P1-3: unterminated OSC is ignored; terminated 9;4;0 and 9;4;4;50 extract cleanly
        assert_eq!(
            extract_osc_from_chunk("\x1b]0;truncated title"),
            (None, None)
        );
        assert_eq!(
            extract_osc_from_chunk("\x1b]9;4;0\x07"),
            (None, Some("0".into()))
        );
        assert_eq!(
            extract_osc_from_chunk("\x1b]9;4;4;50\x1b\\"),
            (None, Some("4;50".into()))
        );

        // P1-3: ISO-2022, DCS/APC/PM/SOS, and ESC before UTF-8 never drop characters
        let complex = "\x1b(Bhello \x1bPignored dcs\x1b\\\x1b_ignored apc\x1b\\\x1b^pm\x1b\\\x1bXsos\x1b\\\x1b⠋ world\r\n";
        assert_eq!(strip_ansi_escapes(complex), "hello ⠋ world\r\n");

        // P1-2: 3 rapid chunks within <120ms do NOT falsely trigger Working -> Done
        let reg = HarnessManifestRegistry::with_builtins();
        let mut arb = HarnessLifecycleArbiter::new("codex", &reg);
        let _ = arb.evaluate(&DetectionInput {
            screen_text: "Working (1s) esc to interrupt".into(),
            now_ms: Some(1_000),
            ..Default::default()
        });
        assert_eq!(arb.state(), AgentLifecycleState::Working);
        for t in [1_001, 1_002, 1_003] {
            let d = arb.evaluate(&DetectionInput {
                screen_text: "plain chunk".into(),
                now_ms: Some(t),
                ..Default::default()
            });
            assert_eq!(d.state, AgentLifecycleState::Working);
        }

        // P1-4: OSC 9;4;4 paused triggers Blocked; explicit visible_idle supersedes stale OSC working
        let paused = arb.evaluate(&DetectionInput {
            screen_text: "paused".into(),
            osc_progress: Some("4;50".into()),
            now_ms: Some(2_000),
            ..Default::default()
        });
        assert_eq!(paused.state, AgentLifecycleState::Blocked);

        let mut claude_arb = HarnessLifecycleArbiter::new("claude", &reg);
        let _ = claude_arb.evaluate(&DetectionInput {
            screen_text: "streaming...".into(),
            osc_title: Some("⠋ Working".into()),
            now_ms: Some(3_000),
            ..Default::default()
        });
        assert_eq!(claude_arb.state(), AgentLifecycleState::Working);
        let settled = claude_arb.evaluate(&DetectionInput {
            screen_text: "Done.\n❯ \nstatus bar line 1\nstatus bar line 2\nstatus bar line 3"
                .into(),
            osc_title: Some("⠋ Working".into()),
            now_ms: Some(3_100),
            ..Default::default()
        });
        assert_eq!(settled.state, AgentLifecycleState::Done);
    }
}
