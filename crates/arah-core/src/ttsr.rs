//! ReDoS-proof mid-stream Time-Traveling System Rules (`TTSREngine`).
//! Uses Rust's finite-automaton `regex::Regex` guaranteeing strict $O(n)$ scan time
//! with zero catastrophic backtracking.

use std::collections::{BTreeMap, HashMap};

use regex::Regex;
use serde::{Deserialize, Serialize};

use arah_types::{ArahError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtsrSeverity {
    Warn,
    Interrupt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtsrRuleSpec {
    pub id: String,
    pub pattern: String,
    pub reminder: String,
    pub severity: TtsrSeverity,
    pub max_triggers_per_session: usize,
    pub owner_plugin: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtsrMatch {
    pub rule_id: String,
    pub severity: TtsrSeverity,
    pub reminder: String,
    pub matched_excerpt: String,
    pub trigger_count: usize,
}

struct CompiledRule {
    spec: TtsrRuleSpec,
    regex: Regex,
}

#[derive(Default)]
pub struct TtsrEngine {
    rules: BTreeMap<String, CompiledRule>,
    trigger_counts: HashMap<String, usize>,
}

impl TtsrEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_rule(&mut self, spec: TtsrRuleSpec) -> Result<()> {
        let regex = Regex::new(&spec.pattern).map_err(|e| {
            ArahError::Runtime(format!("invalid TTSR regex for rule '{}': {e}", spec.id))
        })?;
        self.rules
            .insert(spec.id.clone(), CompiledRule { spec, regex });
        Ok(())
    }

    pub fn unregister_rule(&mut self, rule_id: &str) {
        self.rules.remove(rule_id);
    }

    pub fn unregister_owner(&mut self, owner_plugin: &str) {
        self.rules
            .retain(|_, r| r.spec.owner_plugin != owner_plugin);
    }

    pub fn list_rules(&self) -> Vec<TtsrRuleSpec> {
        self.rules.values().map(|r| r.spec.clone()).collect()
    }

    /// Scans text in guaranteed linear time, honoring per-session trigger caps.
    pub fn scan(&mut self, text: &str) -> Vec<TtsrMatch> {
        let mut hits = Vec::new();
        for (id, rule) in &self.rules {
            let count = self.trigger_counts.get(id).copied().unwrap_or(0);
            if rule.spec.max_triggers_per_session > 0 && count >= rule.spec.max_triggers_per_session
            {
                continue;
            }
            if let Some(m) = rule.regex.find(text) {
                let next_count = count + 1;
                self.trigger_counts.insert(id.clone(), next_count);
                hits.push(TtsrMatch {
                    rule_id: id.clone(),
                    severity: rule.spec.severity,
                    reminder: rule.spec.reminder.clone(),
                    matched_excerpt: m.as_str().chars().take(120).collect(),
                    trigger_count: next_count,
                });
            }
        }
        hits
    }

    pub fn reset_session_counts(&mut self) {
        self.trigger_counts.clear();
    }
}
