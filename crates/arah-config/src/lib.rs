//! Ghostty-grade single-source-of-truth configuration schema, deep-merge loader,
//! declarative compatibility renames, typed static conditionals, and non-fatal diagnostics.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const BUILTIN_PROFILE_CORE: &str = include_str!("../../../profiles/core.toml");
pub const BUILTIN_PROFILE_ARAH: &str = include_str!("../../../profiles/arah.toml");
pub const BUILTIN_PROFILE_DEMOTIC: &str = include_str!("../../../profiles/demotic.toml");
pub const BUILTIN_PROFILE_ARAH_DEMOTIC: &str = include_str!("../../../profiles/arah-demotic.toml");

/// Declarative backward-compatibility key renames (`old_dotted_key -> new_dotted_key`).
pub const COMPAT_RENAMES: &[(&str, &str)] = &[
    ("remote.bind_host", "remote.host"),
    ("remote.bind_port", "remote.port"),
    ("provider.endpoint", "provider.api_base"),
    ("loop.max_steps", "loop.max_turns"),
    ("arah.venv_python", "arah.python_executable"),
    ("demotic.venv_python", "demotic.python_executable"),
    ("security.ops_only_chat", "security.operations_only_chat"),
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConditionState {
    pub os: String,
    pub theme: String,
    pub remote: bool,
    pub profile: String,
}

impl ConditionState {
    pub fn detect(profile: &str, remote: bool) -> Self {
        let os = if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "windows") {
            "windows"
        } else {
            "linux"
        };
        Self {
            os: os.to_string(),
            theme: "dark".to_string(),
            remote,
            profile: profile.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: DiagnosticSeverity,
    pub key: String,
    pub message: String,
    pub source: String,
}

impl Diagnostic {
    pub fn new(
        severity: DiagnosticSeverity,
        key: impl Into<String>,
        message: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            severity,
            key: key.into(),
            message: message.into(),
            source: source.into(),
        }
    }

    pub fn format_line(&self) -> String {
        let sev = match self.severity {
            DiagnosticSeverity::Error => "ERROR",
            DiagnosticSeverity::Warning => "WARNING",
            DiagnosticSeverity::Info => "INFO",
        };
        format!("[{sev}] {}: {}: {}", self.source, self.key, self.message)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileConfig {
    pub name: String,
    pub description: String,
    pub plugins: Vec<String>,
    pub plugin_dirs: Vec<String>,
    pub disabled_plugins: Vec<String>,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            name: "core".to_string(),
            description: "Bare arah-agent harness.".to_string(),
            plugins: vec!["core".to_string()],
            plugin_dirs: Vec::new(),
            disabled_plugins: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub name: String,
    pub model: String,
    pub api_base: String,
    pub api_key_env: String,
    /// Optional reasoning/thinking effort level: `""`, `"off"`, `"low"`, `"medium"`, `"high"`, or `"max"`.
    pub reasoning_effort: String,
    /// Optional CLI binary override for official BYOS subscription drivers (`agy`, `codex`, `kimi`, `claude`).
    pub cli_binary: String,
    pub timeout_s: f64,
    pub max_tokens: u32,
    pub temperature: f64,
    pub enable_prompt_cache: bool,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            name: "mock".to_string(),
            model: "deepseek-chat".to_string(),
            api_base: String::new(),
            api_key_env: "ARAH_AGENT_API_KEY".to_string(),
            reasoning_effort: String::new(),
            cli_binary: String::new(),
            timeout_s: 120.0,
            max_tokens: 8192,
            temperature: 0.0,
            enable_prompt_cache: true,
        }
    }
}

fn default_auto_refine_max_passes() -> usize {
    2
}

fn default_auto_refine_turn_interval() -> usize {
    20
}

fn default_auto_refine_cooldown_ms() -> u64 {
    300_000
}

fn default_auto_refine_gate_timeout_s() -> f64 {
    120.0
}

fn default_auto_compact_in_frontier() -> bool {
    true
}

fn default_auto_compact_cap_tokens() -> usize {
    200_000
}

fn default_goal_max_rounds() -> usize {
    20
}

fn default_goal_stall_limit() -> usize {
    2
}

fn default_subagent_default_max_turns() -> usize {
    24
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoopConfig {
    pub mode: String,
    /// Adaptive harness tier (`auto` | `frontier` | `guided`).
    /// `frontier` uses FreeHand-grade lean prompt + progressive tool disclosure + self-editable context.
    pub harness_tier: String,
    pub max_turns: usize,
    pub max_tool_calls_per_turn: usize,
    pub max_subagent_depth: usize,
    pub anti_defeatism_goal_mode: bool,
    pub context_token_budget: usize,
    pub compaction_trigger_ratio: f64,
    pub enable_ttsr: bool,
    pub enable_continual_refine: bool,
    pub auto_refine_after_compaction: bool,
    /// Opt-in post-turn verifier and self-correction loop (toggled live via `/auto-refine on`).
    #[serde(default)]
    pub auto_refine_turn_verification: bool,
    /// Maximum post-turn verifier repair passes (validated within 1..=6).
    #[serde(default = "default_auto_refine_max_passes")]
    pub auto_refine_max_passes: usize,
    /// Optional deterministic shell verifier commands run in order after a turn completes.
    #[serde(default)]
    pub auto_refine_verifier_commands: Vec<String>,
    /// Periodic continual harness distillation interval in settled turns (validated >= 1).
    #[serde(default = "default_auto_refine_turn_interval")]
    pub auto_refine_turn_interval: usize,
    /// Cooldown in milliseconds between automatic continual harness distillations.
    #[serde(default = "default_auto_refine_cooldown_ms")]
    pub auto_refine_cooldown_ms: u64,
    /// Timeout in seconds per auto-refine verifier command (validated finite within 1.0..=3600.0).
    #[serde(default = "default_auto_refine_gate_timeout_s")]
    pub auto_refine_gate_timeout_s: f64,
    /// Keep `tools[]` prefix tiny & byte-identical in `frontier` tier via `tool_search` + `tool_invoke`.
    pub progressive_tool_disclosure: bool,
    /// Append compact per-turn operational telemetry meter at tail.
    pub emit_resource_meter: bool,
    /// Expose cryptographically guarded `working_context.json` + `.last_good.json` rollback.
    pub enable_self_editable_context: bool,
    /// Persist out-of-band SHA-256 content-addressed `CallTrace` outside workspace.
    pub enable_call_trace: bool,
    /// Hard cumulative USD spend cap per run (`0.0` = unlimited).
    pub max_cost_usd: f64,
    /// Whether automatic persistent threshold compaction runs in `frontier` tier (defaults to `true`
    /// so frontier models never suffer context anxiety or hit late-context degradation).
    #[serde(default = "default_auto_compact_in_frontier")]
    pub auto_compact_in_frontier: bool,
    /// Upper cap on proactive auto-compaction trigger window (default `200_000` tokens so 1M-context
    /// models stay fast and sharp instead of waiting until 800k tokens).
    #[serde(default = "default_auto_compact_cap_tokens")]
    pub auto_compact_cap_tokens: usize,
    /// Maximum autonomous continuation rounds for durable `/goal` runs (validated within 1..=100).
    #[serde(default = "default_goal_max_rounds")]
    pub goal_max_rounds: usize,
    /// Consecutive zero-progress rounds before pausing/stopping an active `/goal` (validated within 1..=10).
    #[serde(default = "default_goal_stall_limit")]
    pub goal_stall_limit: usize,
    /// Default turn cap for spawned child subagents (validated within 1..=200).
    #[serde(default = "default_subagent_default_max_turns")]
    pub subagent_default_max_turns: usize,
}

impl Default for LoopConfig {
    fn default() -> Self {
        Self {
            mode: "hybrid".to_string(),
            harness_tier: "auto".to_string(),
            max_turns: 64,
            max_tool_calls_per_turn: 32,
            max_subagent_depth: 3,
            anti_defeatism_goal_mode: true,
            context_token_budget: 128_000,
            compaction_trigger_ratio: 0.80,
            enable_ttsr: true,
            enable_continual_refine: true,
            auto_refine_after_compaction: true,
            auto_refine_turn_verification: false,
            auto_refine_max_passes: default_auto_refine_max_passes(),
            auto_refine_verifier_commands: Vec::new(),
            auto_refine_turn_interval: default_auto_refine_turn_interval(),
            auto_refine_cooldown_ms: default_auto_refine_cooldown_ms(),
            auto_refine_gate_timeout_s: default_auto_refine_gate_timeout_s(),
            progressive_tool_disclosure: true,
            emit_resource_meter: true,
            enable_self_editable_context: true,
            enable_call_trace: true,
            max_cost_usd: 0.0,
            auto_compact_in_frontier: default_auto_compact_in_frontier(),
            auto_compact_cap_tokens: default_auto_compact_cap_tokens(),
            goal_max_rounds: default_goal_max_rounds(),
            goal_stall_limit: default_goal_stall_limit(),
            subagent_default_max_turns: default_subagent_default_max_turns(),
        }
    }
}

/// Returns true when `leaf` equals `family` or starts with `family` followed by a token delimiter
/// (so `"o3"`, `"o3-pro"`, `"o4-preview"` match, while `"pro3"` or `"neo4"` do NOT).
fn matches_model_family_prefix(leaf: &str, family: &str) -> bool {
    leaf == family
        || leaf
            .strip_prefix(family)
            .is_some_and(|rest| rest.starts_with(['-', '_', '.', ':']))
}

/// Resolves effective harness tier (`"frontier"` or `"guided"`) from `loop.mode`,
/// `loop.harness_tier`, provider name, and model identifier.
pub fn resolve_harness_tier(
    mode: &str,
    tier_cfg: &str,
    provider: &str,
    model: &str,
) -> &'static str {
    match mode.trim().to_ascii_lowercase().as_str() {
        "freehand" | "frontier" => return "frontier",
        "guided" | "structured" => return "guided",
        _ => {}
    }
    match tier_cfg.trim().to_ascii_lowercase().as_str() {
        "frontier" | "freehand" => return "frontier",
        "guided" | "structured" => return "guided",
        _ => {}
    }
    let p = provider.trim().to_ascii_lowercase();
    let base = p.split('/').next().unwrap_or(&p).trim();
    if base.starts_with("sub:")
        || matches!(
            base,
            "antigravity"
                | "agy"
                | "codex"
                | "codex-sub"
                | "kimi-sub"
                | "kimi-code"
                | "claude-sub"
                | "claude-cli"
                | "opencode"
                | "opencode-sub"
                | "opencode-cli"
                | "acp"
        )
    {
        return "frontier";
    }
    if base == "ollama" || base == "mock" {
        return "guided";
    }
    let m = model.trim().to_ascii_lowercase();
    let leaf = m.rsplit(['/', ':']).next().unwrap_or(&m);
    let is_deepseek_frontier = m.contains("deepseek-flash")
        || m.contains("deepseek-v4")
        || m.contains("deepseek-chat")
        || m.contains("deepseek-reasoner");
    if is_deepseek_frontier
        && !m.contains("mini")
        && !m.contains("nano")
        && !m.contains("7b")
        && !m.contains("8b")
        && !m.contains("14b")
        && !m.contains("32b")
        && !m.contains("distill")
    {
        return "frontier";
    }
    if m.contains("haiku")
        || m.contains("mini")
        || m.contains("nano")
        || m.contains("flash")
        || m.contains("small")
        || m.contains("7b")
        || m.contains("8b")
        || m.contains("14b")
        || m.contains("32b")
    {
        return "guided";
    }
    if m.contains("opus")
        || m.contains("sonnet-4")
        || m.contains("sonnet-5")
        || m.contains("4-sonnet")
        || m.contains("5-sonnet")
        || m.contains("gpt-5")
        || m.contains("gpt-6")
        || matches_model_family_prefix(leaf, "o3")
        || matches_model_family_prefix(leaf, "o4")
        || m.contains("gemini-2.5-pro")
        || m.contains("gemini-3")
        || m.contains("gemini-4")
        || m.contains("deepseek-r1")
        || m.contains("deepseek-reasoner")
        || m.contains("deepseek-v3.2")
        || m.contains("deepseek-v4")
        || m.contains("deepseek-flash")
        || m.contains("deepseek-chat")
        || m.contains("kimi-k2")
    {
        return "frontier";
    }
    "guided"
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    pub enforce_actor_separation: bool,
    pub require_director_for_model_selection: bool,
    pub require_report_guard: bool,
    pub ban_donor_vendoring: bool,
    pub operations_only_chat: bool,
    pub enforce_seen_lines_on_edit: bool,
    pub allow_shell_tool: bool,
    pub blocked_shell_patterns: Vec<String>,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            enforce_actor_separation: true,
            require_director_for_model_selection: false,
            require_report_guard: false,
            ban_donor_vendoring: false,
            operations_only_chat: false,
            enforce_seen_lines_on_edit: true,
            allow_shell_tool: true,
            blocked_shell_patterns: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteConfig {
    pub host: String,
    pub port: u16,
    pub unix_socket: String,
    pub allow_public: bool,
    pub require_e2ee: bool,
    pub pairing_token_ttl_s: u64,
    pub peer_ticket_ttl_s: u64,
    pub enable_web_ui: bool,
    pub idle_hibernation_minutes: u64,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 7420,
            unix_socket: String::new(),
            allow_public: false,
            require_e2ee: true,
            pairing_token_ttl_s: 3600,
            peer_ticket_ttl_s: 10,
            enable_web_ui: true,
            idle_hibernation_minutes: 30,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchdogConfig {
    pub enabled: bool,
    pub poll_interval_s: f64,
    pub max_cpu_pct: f64,
    pub max_ram_pct: f64,
    pub min_free_ram_gb: f64,
    pub max_gpu_mem_fraction: f64,
    pub zero_gpu_stall_timeout_s: f64,
    pub auto_intervene: bool,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_interval_s: 5.0,
            max_cpu_pct: 90.0,
            max_ram_pct: 88.0,
            min_free_ram_gb: 2.0,
            max_gpu_mem_fraction: 0.92,
            zero_gpu_stall_timeout_s: 120.0,
            auto_intervene: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ComputeConfig {
    pub default_driver: String,
    pub ssh_host: String,
    pub ssh_user: String,
    pub ssh_port: u16,
    pub runpod_workspace: String,
    pub runpod_max_usd_budget: f64,
    pub moosefs_safe_rsync: bool,
    pub sync_sibling_packages: Vec<String>,
    pub refuse_teardown_if_tmux_active: bool,
    pub recipe_file: String,
}

impl Default for ComputeConfig {
    fn default() -> Self {
        Self {
            default_driver: "local".to_string(),
            ssh_host: String::new(),
            ssh_user: String::new(),
            ssh_port: 22,
            runpod_workspace: "/workspace".to_string(),
            runpod_max_usd_budget: 50.0,
            moosefs_safe_rsync: true,
            sync_sibling_packages: Vec::new(),
            refuse_teardown_if_tmux_active: true,
            recipe_file: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArahConfig {
    pub python_executable: String,
    pub auto_detect_venv: bool,
    pub store_dir: String,
    pub fast_hash_large_donors: bool,
    pub large_donor_threshold_mb: u64,
    pub strict_training_free: bool,
    pub max_epoch_brief_chars: usize,
    pub lean_toolchain: String,
    /// Workspace-relative directory for Arah v1.2.0 `PredictionCache`.
    pub prediction_cache_dir: String,
    /// Recommended Arah v1.2.0 `Donor.open(..., digest_mode=...)` (`eager` | `parallel` | `on_access`).
    pub donor_digest_mode: String,
    /// Require `arah_plan_experiment` / `arah_plan_next_experiment` before correlated compute launches.
    pub require_experiment_plan_for_compute: bool,
}

impl Default for ArahConfig {
    fn default() -> Self {
        Self {
            python_executable: String::new(),
            auto_detect_venv: true,
            store_dir: ".arah".to_string(),
            fast_hash_large_donors: true,
            large_donor_threshold_mb: 512,
            strict_training_free: true,
            max_epoch_brief_chars: 8000,
            lean_toolchain: "v4.36.0".to_string(),
            prediction_cache_dir: ".arah-agent/prediction_cache".to_string(),
            donor_digest_mode: "on_access".to_string(),
            require_experiment_plan_for_compute: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DemoticConfig {
    pub python_executable: String,
    pub auto_detect_venv: bool,
    pub require_preflight_audit: bool,
    pub enforce_unit_discipline: bool,
    pub enforce_multi_draw_confirmation: bool,
    pub require_minted_figures: bool,
    pub predictor_venvs: BTreeMap<String, String>,
    pub lean_toolchain: String,
}

impl Default for DemoticConfig {
    fn default() -> Self {
        Self {
            python_executable: String::new(),
            auto_detect_venv: true,
            require_preflight_audit: true,
            enforce_unit_discipline: true,
            enforce_multi_draw_confirmation: true,
            require_minted_figures: true,
            predictor_venvs: BTreeMap::new(),
            lean_toolchain: "v4.34.1".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SynergyConfig {
    pub auto_bridge_oracle_claims: bool,
    pub enforce_zero_teacher_standalone_audit: bool,
    pub wrap_kinematics_as_inference_only: bool,
}

impl Default for SynergyConfig {
    fn default() -> Self {
        Self {
            auto_bridge_oracle_claims: true,
            enforce_zero_teacher_standalone_audit: true,
            wrap_kinematics_as_inference_only: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiConfig {
    pub theme: String,
    pub fps_cap: u32,
    pub inline_scrollback: bool,
    pub leader_key: String,
    pub show_inspector: bool,
    pub keybinds: BTreeMap<String, String>,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            theme: "dark".to_string(),
            fps_cap: 60,
            inline_scrollback: true,
            leader_key: "ctrl+x".to_string(),
            show_inspector: false,
            keybinds: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub profile: ProfileConfig,
    pub provider: ProviderConfig,
    #[serde(rename = "loop")]
    pub loop_cfg: LoopConfig,
    pub security: SecurityConfig,
    pub remote: RemoteConfig,
    pub watchdog: WatchdogConfig,
    pub compute: ComputeConfig,
    pub arah: ArahConfig,
    pub demotic: DemoticConfig,
    pub synergy: SynergyConfig,
    pub tui: TuiConfig,
    pub plugins: BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Clone)]
pub struct ConfigLoadResult {
    pub config: Config,
    pub diagnostics: Vec<Diagnostic>,
    pub provenance: BTreeMap<String, String>,
}

impl ConfigLoadResult {
    pub fn ok(&self) -> bool {
        !self
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error)
    }
}

#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    pub profile: Option<String>,
    pub workspace: Option<PathBuf>,
    pub config_paths: Vec<PathBuf>,
    pub cli_overrides: Vec<String>,
    pub condition_state: Option<ConditionState>,
    pub include_user_global: bool,
}

pub fn normalize_profile_name(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "bare" | "" => "core".to_string(),
        "science" | "arah+demotic" | "arah_demotic" => "arah-demotic".to_string(),
        other => other.to_string(),
    }
}

fn builtin_profile_toml(name: &str) -> Option<&'static str> {
    match name {
        "core" => Some(BUILTIN_PROFILE_CORE),
        "arah" => Some(BUILTIN_PROFILE_ARAH),
        "demotic" => Some(BUILTIN_PROFILE_DEMOTIC),
        "arah-demotic" => Some(BUILTIN_PROFILE_ARAH_DEMOTIC),
        _ => None,
    }
}

fn matches_condition(expr: &str, state: &ConditionState) -> Result<bool, String> {
    let parts: Vec<&str> = expr
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Err("empty conditional expression".to_string());
    }
    for part in parts {
        let Some((k, v)) = part.split_once('=') else {
            return Err(format!("malformed conditional clause '{part}'"));
        };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "os" => {
                if state.os != v {
                    return Ok(false);
                }
            }
            "theme" => {
                if state.theme != v {
                    return Ok(false);
                }
            }
            "profile" => {
                if state.profile != v {
                    return Ok(false);
                }
            }
            "remote" => {
                let want = match v.to_ascii_lowercase().as_str() {
                    "true" => true,
                    "false" => false,
                    _ => {
                        return Err(format!(
                            "boolean conditional 'remote' expects true/false, got '{v}'"
                        ));
                    }
                };
                if state.remote != want {
                    return Ok(false);
                }
            }
            _ => return Err(format!("unknown conditional key '{k}'")),
        }
    }
    Ok(true)
}

fn deep_merge_json(dst: &mut serde_json::Value, src: serde_json::Value) {
    match (dst, src) {
        (serde_json::Value::Object(dst_map), serde_json::Value::Object(src_map)) => {
            for (k, v) in src_map {
                match dst_map.get_mut(&k) {
                    Some(existing) => deep_merge_json(existing, v),
                    None => {
                        dst_map.insert(k, v);
                    }
                }
            }
        }
        (slot, replacement) => *slot = replacement,
    }
}

fn apply_dotted_key(
    root: &mut serde_json::Map<String, serde_json::Value>,
    raw_key: &str,
    val: serde_json::Value,
    source: &str,
    provenance: &mut BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut dotted = raw_key.to_string();
    for (old_k, new_k) in COMPAT_RENAMES {
        if dotted == *old_k {
            diagnostics.push(Diagnostic::new(
                DiagnosticSeverity::Warning,
                *old_k,
                format!("deprecated config key; automatically migrated to '{new_k}'"),
                source,
            ));
            dotted = (*new_k).to_string();
            break;
        }
    }

    let segs: Vec<&str> = dotted.split('.').collect();
    if segs.len() < 2 {
        diagnostics.push(Diagnostic::new(
            DiagnosticSeverity::Warning,
            dotted,
            "unknown top-level config key (ignored)",
            source,
        ));
        return;
    }

    if segs[0] == "plugins" {
        let plugins_obj = root
            .entry("plugins".to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if let serde_json::Value::Object(pmap) = plugins_obj {
            let entry = pmap
                .entry(segs[1].to_string())
                .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
            if segs.len() == 2 {
                deep_merge_json(entry, val);
                provenance.insert(dotted, source.to_string());
            } else {
                let mut cursor = entry;
                for seg in &segs[2..segs.len() - 1] {
                    if !cursor.is_object() {
                        *cursor = serde_json::Value::Object(serde_json::Map::new());
                    }
                    cursor = cursor
                        .as_object_mut()
                        .expect("object")
                        .entry((*seg).to_string())
                        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
                }
                if let Some(obj) = cursor.as_object_mut() {
                    obj.insert(segs[segs.len() - 1].to_string(), val);
                    provenance.insert(dotted, source.to_string());
                }
            }
        }
        return;
    }

    let sec = segs[0].to_string();
    let key = segs[1].to_string();
    let Some(sec_val) = root.get_mut(&sec) else {
        diagnostics.push(Diagnostic::new(
            DiagnosticSeverity::Warning,
            dotted,
            format!("unknown config section '[{sec}]' (ignored)"),
            source,
        ));
        return;
    };
    let Some(sec_map) = sec_val.as_object_mut() else {
        return;
    };
    let Some(existing) = sec_map.get_mut(&key) else {
        diagnostics.push(Diagnostic::new(
            DiagnosticSeverity::Warning,
            dotted,
            format!("unknown key '{key}' in '[{sec}]' (ignored)"),
            source,
        ));
        return;
    };

    // Strict type check against the default JSON value shape (rejects bool-as-int, etc.)
    let type_ok = matches!(
        (&existing, &val),
        (serde_json::Value::Bool(_), serde_json::Value::Bool(_))
            | (serde_json::Value::Number(_), serde_json::Value::Number(_))
            | (serde_json::Value::String(_), serde_json::Value::String(_))
            | (serde_json::Value::Array(_), serde_json::Value::Array(_))
            | (serde_json::Value::Object(_), serde_json::Value::Object(_))
    );
    if !type_ok {
        diagnostics.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            dotted,
            format!("type mismatch: got {val}"),
            source,
        ));
        return;
    }

    if existing.is_object() {
        deep_merge_json(existing, val);
    } else {
        *existing = val;
    }
    provenance.insert(dotted, source.to_string());
}

#[allow(clippy::too_many_arguments)]
fn apply_toml_table(
    root: &mut serde_json::Map<String, serde_json::Value>,
    table: &toml::map::Map<String, toml::Value>,
    source: &str,
    base_dir: Option<&Path>,
    visited_files: &mut BTreeSet<PathBuf>,
    state: &ConditionState,
    provenance: &mut BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut when_table: Option<&toml::map::Map<String, toml::Value>> = None;
    let mut include_specs: Vec<String> = Vec::new();

    for (top_k, top_v) in table {
        if top_k == "config_files" || top_k == "config-file" {
            match top_v {
                toml::Value::String(s) => include_specs.push(s.clone()),
                toml::Value::Array(arr) => {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            include_specs.push(s.to_string());
                        } else {
                            diagnostics.push(Diagnostic::new(
                                DiagnosticSeverity::Error,
                                top_k,
                                "config_files entries must be string paths",
                                source,
                            ));
                        }
                    }
                }
                _ => diagnostics.push(Diagnostic::new(
                    DiagnosticSeverity::Error,
                    top_k,
                    "config_files must be a path string or array of path strings",
                    source,
                )),
            }
            continue;
        }
        if top_k == "when" {
            when_table = top_v.as_table();
            continue;
        }
        if top_k == "plugins" {
            if let Some(ptbl) = top_v.as_table() {
                for (pid, pval) in ptbl {
                    if let Ok(jv) = serde_json::to_value(pval) {
                        apply_dotted_key(
                            root,
                            &format!("plugins.{pid}"),
                            jv,
                            source,
                            provenance,
                            diagnostics,
                        );
                    }
                }
            }
            continue;
        }
        if let Some(sub) = top_v.as_table() {
            for (sk, sv) in sub {
                if let Ok(jv) = serde_json::to_value(sv) {
                    apply_dotted_key(
                        root,
                        &format!("{top_k}.{sk}"),
                        jv,
                        source,
                        provenance,
                        diagnostics,
                    );
                }
            }
        } else if let Ok(jv) = serde_json::to_value(top_v) {
            apply_dotted_key(root, top_k, jv, source, provenance, diagnostics);
        }
    }

    // Ghostty-style recursive `config_files` includes with `?optional` & canonical cycle detection
    for raw_spec in include_specs {
        let (optional, path_part) = match raw_spec.trim().strip_prefix('?') {
            Some(rest) => (true, rest.trim()),
            None => (false, raw_spec.trim()),
        };
        if path_part.is_empty() {
            continue;
        }
        let candidate = {
            let p = PathBuf::from(path_part);
            if p.is_absolute() {
                p
            } else if let Some(dir) = base_dir {
                dir.join(p)
            } else {
                p
            }
        };
        if !candidate.exists() {
            if !optional {
                diagnostics.push(Diagnostic::new(
                    DiagnosticSeverity::Error,
                    "config_files",
                    format!("included config file not found: {}", candidate.display()),
                    source,
                ));
            }
            continue;
        }
        if !candidate.is_file() {
            diagnostics.push(Diagnostic::new(
                DiagnosticSeverity::Error,
                "config_files",
                format!(
                    "included config path is not a regular file: {}",
                    candidate.display()
                ),
                source,
            ));
            continue;
        }
        let canon = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        if visited_files.contains(&canon) {
            diagnostics.push(Diagnostic::new(
                DiagnosticSeverity::Error,
                "config_files",
                format!("config_files cycle detected at '{}'", canon.display()),
                source,
            ));
            continue;
        }
        visited_files.insert(canon.clone());
        apply_file_layer(
            root,
            &canon,
            &canon.display().to_string(),
            visited_files,
            state,
            provenance,
            diagnostics,
        );
        visited_files.remove(&canon);
    }

    if let Some(when_map) = when_table {
        for (expr, body) in when_map {
            let Some(sub_tbl) = body.as_table() else {
                diagnostics.push(Diagnostic::new(
                    DiagnosticSeverity::Error,
                    format!("when.{expr}"),
                    "conditional block must be a table",
                    source,
                ));
                continue;
            };
            match matches_condition(expr, state) {
                Ok(true) => apply_toml_table(
                    root,
                    sub_tbl,
                    &format!("{source}[when:{expr}]"),
                    base_dir,
                    visited_files,
                    state,
                    provenance,
                    diagnostics,
                ),
                Ok(false) => {}
                Err(e) => diagnostics.push(Diagnostic::new(
                    DiagnosticSeverity::Error,
                    format!("when.{expr}"),
                    e,
                    source,
                )),
            }
        }
    }
}

fn parse_cli_literal(raw: &str) -> serde_json::Value {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("true") {
        return serde_json::Value::Bool(true);
    }
    if s.eq_ignore_ascii_case("false") {
        return serde_json::Value::Bool(false);
    }
    if (s.starts_with('[') || s.starts_with('{') || s.starts_with('"'))
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(s)
    {
        return v;
    }
    if let Ok(i) = s.parse::<i64>() {
        return serde_json::Value::from(i);
    }
    if let Ok(f) = s.parse::<f64>()
        && let Some(num) = serde_json::Number::from_f64(f)
    {
        return serde_json::Value::Number(num);
    }
    serde_json::Value::String(raw.to_string())
}

pub fn validate_config(cfg: &Config, existing: Vec<Diagnostic>) -> Vec<Diagnostic> {
    let mut diags = existing;
    let eff = cfg.provider.reasoning_effort.trim().to_ascii_lowercase();
    if !matches!(eff.as_str(), "" | "off" | "low" | "medium" | "high" | "max") {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "provider.reasoning_effort",
            "must be one of '', 'off', 'low', 'medium', 'high', 'max'",
            "<validate>",
        ));
    }
    if cfg.loop_cfg.max_turns < 1 {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.max_turns",
            "must be >= 1",
            "<validate>",
        ));
    }
    if !(0.1..=0.99).contains(&cfg.loop_cfg.compaction_trigger_ratio) {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.compaction_trigger_ratio",
            "must be within [0.1, 0.99]",
            "<validate>",
        ));
    }
    if cfg.loop_cfg.max_subagent_depth > 16 {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.max_subagent_depth",
            "must be <= 16",
            "<validate>",
        ));
    }
    let tier_norm = cfg.loop_cfg.harness_tier.trim().to_ascii_lowercase();
    if !matches!(
        tier_norm.as_str(),
        "auto" | "frontier" | "freehand" | "guided" | "structured"
    ) {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.harness_tier",
            "must be one of 'auto', 'frontier', 'guided'",
            "<validate>",
        ));
    }
    let mode_norm = cfg.loop_cfg.mode.trim().to_ascii_lowercase();
    if !matches!(
        mode_norm.as_str(),
        "hybrid" | "freehand" | "frontier" | "guided" | "structured"
    ) {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.mode",
            "must be one of 'hybrid', 'freehand', 'guided'",
            "<validate>",
        ));
    }
    if !cfg.loop_cfg.max_cost_usd.is_finite() || cfg.loop_cfg.max_cost_usd < 0.0 {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.max_cost_usd",
            "must be finite and >= 0",
            "<validate>",
        ));
    }
    if !(1..=6).contains(&cfg.loop_cfg.auto_refine_max_passes) {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.auto_refine_max_passes",
            "must be within [1, 6]",
            "<validate>",
        ));
    }
    if cfg.loop_cfg.auto_refine_turn_interval < 1 {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.auto_refine_turn_interval",
            "must be >= 1",
            "<validate>",
        ));
    }
    if !cfg.loop_cfg.auto_refine_gate_timeout_s.is_finite()
        || !(1.0..=3600.0).contains(&cfg.loop_cfg.auto_refine_gate_timeout_s)
    {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.auto_refine_gate_timeout_s",
            "must be finite and within [1.0, 3600.0]",
            "<validate>",
        ));
    }
    if cfg.loop_cfg.auto_compact_cap_tokens < 256 {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.auto_compact_cap_tokens",
            "must be >= 256",
            "<validate>",
        ));
    }
    if !(1..=100).contains(&cfg.loop_cfg.goal_max_rounds) {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.goal_max_rounds",
            "must be within [1, 100]",
            "<validate>",
        ));
    }
    if !(1..=10).contains(&cfg.loop_cfg.goal_stall_limit) {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.goal_stall_limit",
            "must be within [1, 10]",
            "<validate>",
        ));
    }
    if !(1..=200).contains(&cfg.loop_cfg.subagent_default_max_turns) {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "loop.subagent_default_max_turns",
            "must be within [1, 200]",
            "<validate>",
        ));
    }
    let dd_norm = cfg.arah.donor_digest_mode.trim().to_ascii_lowercase();
    if !matches!(dd_norm.as_str(), "eager" | "parallel" | "on_access") {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "arah.donor_digest_mode",
            "must be one of 'eager', 'parallel', 'on_access'",
            "<validate>",
        ));
    }
    if cfg.remote.allow_public && !cfg.remote.require_e2ee {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Warning,
            "remote.allow_public",
            "public binding enabled with require_e2ee=false; enable E2EE for remote safety",
            "<validate>",
        ));
    }
    if !(10.0..=100.0).contains(&cfg.watchdog.max_cpu_pct) {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "watchdog.max_cpu_pct",
            "must be within [10, 100]",
            "<validate>",
        ));
    }
    if !(10.0..=100.0).contains(&cfg.watchdog.max_ram_pct) {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "watchdog.max_ram_pct",
            "must be within [10, 100]",
            "<validate>",
        ));
    }
    if !(0.1..=1.0).contains(&cfg.watchdog.max_gpu_mem_fraction) {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "watchdog.max_gpu_mem_fraction",
            "must be within [0.1, 1.0]",
            "<validate>",
        ));
    }
    if !cfg.watchdog.poll_interval_s.is_finite() || cfg.watchdog.poll_interval_s <= 0.0 {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "watchdog.poll_interval_s",
            "must be finite and > 0",
            "<validate>",
        ));
    }
    if !cfg.compute.runpod_max_usd_budget.is_finite() || cfg.compute.runpod_max_usd_budget < 0.0 {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "compute.runpod_max_usd_budget",
            "must be finite and >= 0",
            "<validate>",
        ));
    }
    if cfg.arah.max_epoch_brief_chars < 256 {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "arah.max_epoch_brief_chars",
            "must be >= 256",
            "<validate>",
        ));
    }
    if cfg.profile.plugins.iter().any(|p| p == "synergy") {
        let missing: Vec<&str> = ["arah", "demotic"]
            .into_iter()
            .filter(|req| !cfg.profile.plugins.iter().any(|p| p == req))
            .collect();
        if !missing.is_empty() {
            diags.push(Diagnostic::new(
                DiagnosticSeverity::Error,
                "profile.plugins",
                format!("'synergy' plugin requires {missing:?} to also be enabled"),
                "<validate>",
            ));
        }
    }
    if cfg.tui.fps_cap == 0 || cfg.tui.fps_cap > 240 {
        diags.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "tui.fps_cap",
            "must be within [1, 240]",
            "<validate>",
        ));
    }
    diags
}

/// Returns the user global config path (`$XDG_CONFIG_HOME/arah-agent/config.toml` or
/// `$HOME/.config/arah-agent/config.toml`), matching `scripts/install.sh`.
pub fn user_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("arah-agent").join("config.toml"));
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| {
            PathBuf::from(h)
                .join(".config")
                .join("arah-agent")
                .join("config.toml")
        })
}

fn peek_profile_name_in_file(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let tbl = raw.parse::<toml::Table>().ok()?;
    tbl.get("profile")
        .and_then(toml::Value::as_table)
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .map(ToString::to_string)
}

fn resolve_effective_profile(opts: &LoadOptions) -> String {
    // Highest precedence: explicit `--profile` or specialized binary (`arah-agent-bare`, etc.)
    if let Some(explicit) = &opts.profile {
        return normalize_profile_name(explicit);
    }
    let mut chosen: Option<String> = None;
    if opts.include_user_global
        && let Some(p) = user_config_path()
        && p.is_file()
        && let Some(name) = peek_profile_name_in_file(&p)
    {
        chosen = Some(name);
    }
    if let Some(ws) = &opts.workspace {
        let p = ws.join(".arah-agent").join("config.toml");
        if p.is_file()
            && let Some(name) = peek_profile_name_in_file(&p)
        {
            chosen = Some(name);
        }
    }
    for p in &opts.config_paths {
        if p.is_file()
            && let Some(name) = peek_profile_name_in_file(p)
        {
            chosen = Some(name);
        }
    }
    for item in &opts.cli_overrides {
        if let Some((k, v)) = item.split_once('=')
            && k.trim() == "profile.name"
        {
            chosen = Some(v.trim().trim_matches('"').to_string());
        }
    }
    normalize_profile_name(chosen.as_deref().unwrap_or("core"))
}

pub fn load_config(opts: &LoadOptions) -> ConfigLoadResult {
    let eff_profile = resolve_effective_profile(opts);
    let state = opts
        .condition_state
        .clone()
        .unwrap_or_else(|| ConditionState::detect(&eff_profile, false));

    let mut root_val = serde_json::to_value(Config::default()).expect("default config serializes");
    let root_map = root_val.as_object_mut().expect("root is object");
    let mut diagnostics = Vec::new();
    let mut provenance = BTreeMap::new();
    let mut visited_files = BTreeSet::new();

    // Layer 2: Profile manifest (workspace custom profile or built-in embedded profile)
    let custom_profile_path = opts.workspace.as_ref().map(|ws| {
        ws.join(".arah-agent")
            .join("profiles")
            .join(format!("{eff_profile}.toml"))
    });
    if let Some(p) = custom_profile_path.filter(|p| p.is_file()) {
        apply_file_layer(
            root_map,
            &p,
            &format!("profile:{eff_profile}"),
            &mut visited_files,
            &state,
            &mut provenance,
            &mut diagnostics,
        );
    } else if let Some(raw) = builtin_profile_toml(&eff_profile) {
        apply_str_layer(
            root_map,
            raw,
            &format!("profile:{eff_profile}"),
            opts.workspace.as_deref(),
            &mut visited_files,
            &state,
            &mut provenance,
            &mut diagnostics,
        );
    } else {
        diagnostics.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "profile.name",
            format!("unknown profile '{eff_profile}' (expected core, arah, demotic, arah-demotic)"),
            "<profile>",
        ));
    }

    // Layer 3: User global config (`$XDG_CONFIG_HOME/arah-agent/config.toml` or `~/.config/...`)
    if opts.include_user_global
        && let Some(p) = user_config_path()
        && p.is_file()
    {
        apply_file_layer(
            root_map,
            &p,
            &p.display().to_string(),
            &mut visited_files,
            &state,
            &mut provenance,
            &mut diagnostics,
        );
    }

    // Layer 4: Workspace config
    if let Some(ws) = &opts.workspace {
        let p = ws.join(".arah-agent").join("config.toml");
        if p.is_file() {
            apply_file_layer(
                root_map,
                &p,
                &p.display().to_string(),
                &mut visited_files,
                &state,
                &mut provenance,
                &mut diagnostics,
            );
        }
    }

    // Layer 5: Explicit config files
    for p in &opts.config_paths {
        if p.is_file() {
            apply_file_layer(
                root_map,
                p,
                &p.display().to_string(),
                &mut visited_files,
                &state,
                &mut provenance,
                &mut diagnostics,
            );
        } else {
            diagnostics.push(Diagnostic::new(
                DiagnosticSeverity::Error,
                "config",
                format!("config file not found: {}", p.display()),
                p.display().to_string(),
            ));
        }
    }

    // Layer 6: Re-assert explicit CLI/binary profile name if opts.profile was explicitly passed
    // so user global `profile.name` never overrides `arah-agent-bare` or `--profile core`.
    if opts.profile.is_some() {
        apply_dotted_key(
            root_map,
            "profile.name",
            serde_json::Value::String(eff_profile.clone()),
            "<profile>",
            &mut provenance,
            &mut diagnostics,
        );
    }

    // Layer 7: CLI overrides (--set section.key=value)
    for item in &opts.cli_overrides {
        let Some((k, raw_v)) = item.split_once('=') else {
            diagnostics.push(Diagnostic::new(
                DiagnosticSeverity::Error,
                item,
                "invalid --set override (expected section.key=value)",
                "<cli>",
            ));
            continue;
        };
        apply_dotted_key(
            root_map,
            k.trim(),
            parse_cli_literal(raw_v),
            "<cli>",
            &mut provenance,
            &mut diagnostics,
        );
    }

    let config: Config = match serde_json::from_value(root_val) {
        Ok(c) => c,
        Err(e) => {
            diagnostics.push(Diagnostic::new(
                DiagnosticSeverity::Error,
                "config",
                format!("failed to materialize typed config: {e}"),
                "<merge>",
            ));
            Config::default()
        }
    };
    let diagnostics = validate_config(&config, diagnostics);
    ConfigLoadResult {
        config,
        diagnostics,
        provenance,
    }
}

fn apply_file_layer(
    root: &mut serde_json::Map<String, serde_json::Value>,
    path: &Path,
    source: &str,
    visited_files: &mut BTreeSet<PathBuf>,
    state: &ConditionState,
    provenance: &mut BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let inserted = visited_files.insert(canon.clone());
    match std::fs::read_to_string(path) {
        Ok(text) => apply_str_layer(
            root,
            &text,
            source,
            path.parent(),
            visited_files,
            state,
            provenance,
            diagnostics,
        ),
        Err(e) => diagnostics.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "config",
            format!("failed to read config: {e}"),
            source,
        )),
    }
    if inserted {
        visited_files.remove(&canon);
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_str_layer(
    root: &mut serde_json::Map<String, serde_json::Value>,
    raw: &str,
    source: &str,
    base_dir: Option<&Path>,
    visited_files: &mut BTreeSet<PathBuf>,
    state: &ConditionState,
    provenance: &mut BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    match raw.parse::<toml::Table>() {
        Ok(tbl) => apply_toml_table(
            root,
            &tbl,
            source,
            base_dir,
            visited_files,
            state,
            provenance,
            diagnostics,
        ),
        Err(e) => diagnostics.push(Diagnostic::new(
            DiagnosticSeverity::Error,
            "config",
            format!("failed to parse TOML: {e}"),
            source,
        )),
    }
}

pub fn show_config(cfg: &Config, as_json: bool) -> String {
    if as_json {
        return serde_json::to_string_pretty(cfg).unwrap_or_else(|_| "{}".to_string());
    }
    toml::to_string_pretty(cfg).unwrap_or_else(|_| String::new())
}

pub fn explain_config(
    cfg: &Config,
    provenance: &BTreeMap<String, String>,
    key_filter: Option<&str>,
) -> String {
    let val = serde_json::to_value(cfg).unwrap_or(serde_json::Value::Null);
    let mut lines = Vec::new();
    if let Some(root) = val.as_object() {
        for (sec, sec_val) in root {
            if let Some(map) = sec_val.as_object() {
                for (k, v) in map {
                    let dotted = format!("{sec}.{k}");
                    if let Some(flt) = key_filter
                        && !dotted.contains(flt)
                    {
                        continue;
                    }
                    let src = provenance
                        .get(&dotted)
                        .map(String::as_str)
                        .unwrap_or("<default>");
                    lines.push(format!("{dotted} = {v}   # source: {src}"));
                }
            }
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn all_four_profiles_and_aliases_load_cleanly() {
        for (name, want) in [
            ("core", vec!["core"]),
            ("bare", vec!["core"]),
            ("arah", vec!["core", "arah"]),
            ("demotic", vec!["core", "demotic"]),
            ("arah-demotic", vec!["core", "arah", "demotic", "synergy"]),
            ("science", vec!["core", "arah", "demotic", "synergy"]),
        ] {
            let res = load_config(&LoadOptions {
                profile: Some(name.to_string()),
                ..Default::default()
            });
            assert!(res.ok(), "profile {name} failed: {:?}", res.diagnostics);
            assert_eq!(res.config.profile.plugins, want);
        }
    }

    #[test]
    fn deep_merge_compat_renames_conditionals_and_non_fatal_diags() {
        let dir = tempdir().unwrap();
        let f1 = dir.path().join("l1.toml");
        std::fs::write(
            &f1,
            "[demotic]\npredictor_venvs = { boltz = \"/v/boltz\" }\nrequire_preflight_audit = false\n\
             [remote]\nbind_port = 8899\n\
             [loop]\nmax_turns = true\n\
             [when.\"os=linux,remote=true\".tui]\nfps_cap = 30\n",
        )
        .unwrap();
        let f2 = dir.path().join("l2.toml");
        std::fs::write(&f2, "[demotic]\npredictor_venvs = { chai = \"/v/chai\" }\n").unwrap();

        let res = load_config(&LoadOptions {
            profile: Some("demotic".to_string()),
            config_paths: vec![f1, f2],
            cli_overrides: vec!["loop.max_turns=12".to_string()],
            condition_state: Some(ConditionState {
                os: "linux".to_string(),
                theme: "dark".to_string(),
                remote: true,
                profile: "demotic".to_string(),
            }),
            include_user_global: false,
            ..Default::default()
        });
        // Deep merge preserved both boltz and chai AND sibling enforce_unit_discipline
        assert_eq!(res.config.demotic.predictor_venvs.len(), 2);
        assert!(res.config.demotic.enforce_unit_discipline);
        assert!(!res.config.demotic.require_preflight_audit);
        // Compat rename applied with warning
        assert_eq!(res.config.remote.port, 8899);
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.severity == DiagnosticSeverity::Warning && d.key == "remote.bind_port")
        );
        // Bool-as-int emitted non-fatal error, CLI override still applied
        assert!(!res.ok());
        assert_eq!(res.config.loop_cfg.max_turns, 12);
        // Static conditional applied
        assert_eq!(res.config.tui.fps_cap, 30);
    }

    #[test]
    fn synergy_without_arah_or_demotic_fails_validation() {
        let res = load_config(&LoadOptions {
            profile: Some("core".to_string()),
            cli_overrides: vec!["profile.plugins=[\"core\",\"synergy\"]".to_string()],
            ..Default::default()
        });
        assert!(!res.ok());
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.message.contains("synergy"))
        );
    }

    #[test]
    fn profile_name_in_config_file_loads_full_builtin_profile_and_explicit_profile_wins() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("proj");
        std::fs::create_dir_all(ws.join(".arah-agent")).unwrap();
        std::fs::write(
            ws.join(".arah-agent").join("config.toml"),
            "[profile]\nname = \"arah-demotic\"\n",
        )
        .unwrap();

        let auto_res = load_config(&LoadOptions {
            profile: None,
            workspace: Some(ws.clone()),
            include_user_global: false,
            ..Default::default()
        });
        assert!(auto_res.ok(), "diags: {:?}", auto_res.diagnostics);
        assert_eq!(auto_res.config.profile.name, "arah-demotic");
        assert_eq!(
            auto_res.config.profile.plugins,
            vec!["core", "arah", "demotic", "synergy"]
        );
        assert!(
            auto_res
                .config
                .security
                .require_director_for_model_selection
        );
        assert!(auto_res.config.demotic.require_preflight_audit);

        let bare_res = load_config(&LoadOptions {
            profile: Some("core".into()),
            workspace: Some(ws),
            include_user_global: false,
            ..Default::default()
        });
        assert!(bare_res.ok(), "diags: {:?}", bare_res.diagnostics);
        assert_eq!(bare_res.config.profile.name, "core");
        assert_eq!(bare_res.config.profile.plugins, vec!["core"]);
    }

    #[test]
    fn ghostty_config_files_supports_relative_optional_and_rejects_cycles() {
        let dir = tempdir().unwrap();
        let base = dir.path().join("base.toml");
        let child = dir.path().join("child.toml");
        std::fs::write(&child, "[tui]\ntheme = \"solarized-dark\"\nfps_cap = 120\n").unwrap();
        std::fs::write(
            &base,
            "config_files = [\"child.toml\", \"?missing_optional.toml\"]\n",
        )
        .unwrap();

        let ok_res = load_config(&LoadOptions {
            profile: Some("core".into()),
            config_paths: vec![base],
            include_user_global: false,
            ..Default::default()
        });
        assert!(ok_res.ok(), "diags: {:?}", ok_res.diagnostics);
        assert_eq!(ok_res.config.tui.theme, "solarized-dark");
        assert_eq!(ok_res.config.tui.fps_cap, 120);

        // Cycle detection: a.toml -> b.toml -> a.toml
        let a = dir.path().join("a.toml");
        let b = dir.path().join("b.toml");
        std::fs::write(&a, "config_files = [\"b.toml\"]\n").unwrap();
        std::fs::write(&b, "config_files = [\"a.toml\"]\n").unwrap();
        let cyc = load_config(&LoadOptions {
            profile: Some("core".into()),
            config_paths: vec![a],
            include_user_global: false,
            ..Default::default()
        });
        assert!(!cyc.ok());
        assert!(
            cyc.diagnostics
                .iter()
                .any(|d| d.message.contains("cycle detected"))
        );
    }

    #[test]
    fn loop_auto_refine_defaults_and_validation_bounds() {
        let cfg = Config::default();
        assert!(cfg.loop_cfg.enable_continual_refine);
        assert!(cfg.loop_cfg.auto_refine_after_compaction);
        assert!(!cfg.loop_cfg.auto_refine_turn_verification);
        assert_eq!(cfg.loop_cfg.auto_refine_max_passes, 2);
        assert!(cfg.loop_cfg.auto_refine_verifier_commands.is_empty());
        assert_eq!(cfg.loop_cfg.auto_refine_turn_interval, 20);
        assert_eq!(cfg.loop_cfg.auto_refine_cooldown_ms, 300_000);
        assert!((cfg.loop_cfg.auto_refine_gate_timeout_s - 120.0).abs() < f64::EPSILON);

        let bad = load_config(&LoadOptions {
            profile: Some("core".into()),
            cli_overrides: vec![
                "loop.auto_refine_max_passes=9".into(),
                "loop.auto_refine_turn_interval=0".into(),
                "loop.auto_refine_gate_timeout_s=0.5".into(),
            ],
            include_user_global: false,
            ..Default::default()
        });
        assert!(!bad.ok());
        assert!(
            bad.diagnostics
                .iter()
                .any(|d| d.key == "loop.auto_refine_max_passes")
        );
        assert!(
            bad.diagnostics
                .iter()
                .any(|d| d.key == "loop.auto_refine_turn_interval")
        );
        assert!(
            bad.diagnostics
                .iter()
                .any(|d| d.key == "loop.auto_refine_gate_timeout_s")
        );
    }

    #[test]
    fn iter1_loop_defaults_validation_and_deepseek_flash_frontier_tier() {
        let cfg = Config::default();
        assert!(cfg.loop_cfg.auto_compact_in_frontier);
        assert_eq!(cfg.loop_cfg.auto_compact_cap_tokens, 200_000);
        assert_eq!(cfg.loop_cfg.goal_max_rounds, 20);
        assert_eq!(cfg.loop_cfg.goal_stall_limit, 2);
        assert_eq!(cfg.loop_cfg.subagent_default_max_turns, 24);

        let bad = load_config(&LoadOptions {
            profile: Some("core".into()),
            cli_overrides: vec![
                "loop.goal_max_rounds=101".into(),
                "loop.goal_stall_limit=0".into(),
                "loop.subagent_default_max_turns=250".into(),
                "loop.auto_compact_cap_tokens=64".into(),
            ],
            include_user_global: false,
            ..Default::default()
        });
        assert!(!bad.ok());
        assert!(
            bad.diagnostics
                .iter()
                .any(|d| d.key == "loop.goal_max_rounds")
        );
        assert!(
            bad.diagnostics
                .iter()
                .any(|d| d.key == "loop.goal_stall_limit")
        );
        assert!(
            bad.diagnostics
                .iter()
                .any(|d| d.key == "loop.subagent_default_max_turns")
        );
        assert!(
            bad.diagnostics
                .iter()
                .any(|d| d.key == "loop.auto_compact_cap_tokens")
        );

        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "deepseek", "deepseek-flash"),
            "frontier"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "deepseek", "deepseek-v4"),
            "frontier"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "deepseek", "deepseek-chat"),
            "frontier"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "deepseek", "deepseek-reasoner"),
            "frontier"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "gemini", "gemini-flash-lite"),
            "guided"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "gemini", "gemini-1.5-flash-8b"),
            "guided"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "openai", "gpt-5-mini"),
            "guided"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "openai", "gpt-5-nano"),
            "guided"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "opencode", "default"),
            "frontier"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "opencode-sub", "default"),
            "frontier"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "opencode-cli", "default"),
            "frontier"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "sub:opencode", "default"),
            "frontier"
        );
        assert_eq!(
            resolve_harness_tier(
                "hybrid",
                "auto",
                "opencode/anthropic/claude-sonnet-4-5",
                "default"
            ),
            "frontier"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "opencode/default", "default"),
            "frontier"
        );
        assert_eq!(
            resolve_harness_tier("hybrid", "auto", "codex/o3", "default"),
            "frontier"
        );
    }
}
