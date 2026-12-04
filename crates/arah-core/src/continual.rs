//! Verifier-gated Continual Harness (`/refine`):
//! - Proposes rule/skill updates ONLY when a verifier check passes
//! - Persists atomic `before`/`after` JSONL revisions in `.arah-agent/continual_history.jsonl`
//! - Supports selective rollback by revision ID
//! - Renders a compact IDF-weighted `[harness-digest]` block for injection outside `StablePrefix`

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use arah_types::{ArahError, Result};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    #[default]
    Prompt,
    Memory,
    Skill,
    Subagent,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryScope {
    #[default]
    Local,
    Global,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessRevision {
    pub revision_id: String,
    pub key: String,
    #[serde(default)]
    pub kind: EntryKind,
    #[serde(default)]
    pub scope: EntryScope,
    pub before: Option<String>,
    pub after: Option<String>,
    pub verifier_note: String,
    pub rolled_back: bool,
}

#[derive(Debug)]
pub struct ContinualHarness {
    history_path: PathBuf,
    entries: BTreeMap<String, String>,
    revisions: Vec<HarnessRevision>,
}

impl ContinualHarness {
    pub fn open(state_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = state_dir.as_ref();
        fs::create_dir_all(dir)?;
        let history_path = dir.join("continual_history.jsonl");
        let mut entries = BTreeMap::new();
        let mut revisions = Vec::new();

        if history_path.exists() {
            let raw_bytes = fs::read(&history_path)?;
            let mut valid_byte_end = 0usize;
            let mut tail_is_torn = false;
            let mut pos = 0usize;
            while pos < raw_bytes.len() {
                let nl_rel = raw_bytes[pos..].iter().position(|&b| b == b'\n');
                let (slice, next_pos, is_unterminated) = match nl_rel {
                    Some(rel) => (&raw_bytes[pos..pos + rel], pos + rel + 1, false),
                    None => (&raw_bytes[pos..], raw_bytes.len(), true),
                };
                let is_last = next_pos >= raw_bytes.len();
                match std::str::from_utf8(slice) {
                    Ok(s) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            valid_byte_end = next_pos;
                            pos = next_pos;
                            continue;
                        }
                        match serde_json::from_str::<HarnessRevision>(trimmed) {
                            Ok(rev) => {
                                if let Some(val) = &rev.after {
                                    entries.insert(rev.key.clone(), val.clone());
                                } else {
                                    entries.remove(&rev.key);
                                }
                                revisions.push(rev);
                                valid_byte_end = next_pos;
                            }
                            Err(e) if is_unterminated || (is_last && e.is_eof()) => {
                                tail_is_torn = true;
                                break;
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }
                    Err(_) if is_unterminated || is_last => {
                        tail_is_torn = true;
                        break;
                    }
                    Err(e) => {
                        return Err(ArahError::Runtime(format!(
                            "corrupt continual history UTF-8: {e}"
                        )));
                    }
                }
                pos = next_pos;
            }
            if tail_is_torn {
                let f = OpenOptions::new().write(true).open(&history_path)?;
                f.set_len(valid_byte_end as u64)?;
                f.sync_all()?;
            }
        }

        Ok(Self {
            history_path,
            entries,
            revisions,
        })
    }

    /// Commits a refined harness rule ONLY when `verifier_passed == true`.
    pub fn refine(
        &mut self,
        key: impl Into<String>,
        new_value: impl Into<String>,
        verifier_passed: bool,
        verifier_note: impl Into<String>,
    ) -> Result<HarnessRevision> {
        self.refine_typed(
            key,
            new_value,
            EntryKind::Prompt,
            EntryScope::Local,
            verifier_passed,
            verifier_note,
        )
    }

    pub fn refine_typed(
        &mut self,
        key: impl Into<String>,
        new_value: impl Into<String>,
        kind: EntryKind,
        scope: EntryScope,
        verifier_passed: bool,
        verifier_note: impl Into<String>,
    ) -> Result<HarnessRevision> {
        if !verifier_passed {
            return Err(ArahError::Security(format!(
                "continual /refine rejected: verifier did not pass ({})",
                verifier_note.into()
            )));
        }
        let key = key.into();
        let after = new_value.into();
        let before = self.entries.get(&key).cloned();
        let rev = HarnessRevision {
            revision_id: format!("rev_{}", Uuid::new_v4().simple()),
            key: key.clone(),
            kind,
            scope,
            before,
            after: Some(after.clone()),
            verifier_note: verifier_note.into(),
            rolled_back: false,
        };
        self.append_revision(&rev)?;
        self.entries.insert(key, after);
        self.revisions.push(rev.clone());
        Ok(rev)
    }

    /// Command-backed verifier gate: executes `verifier_cmd` inside `workspace` via `sh -c`
    /// and ONLY commits the refinement if the command exits with status 0!
    pub fn refine_with_command(
        &mut self,
        key: impl Into<String>,
        new_value: impl Into<String>,
        kind: EntryKind,
        scope: EntryScope,
        verifier_cmd: &str,
        workspace: &Path,
    ) -> Result<(HarnessRevision, String)> {
        let out = Command::new("sh")
            .arg("-c")
            .arg(verifier_cmd)
            .current_dir(workspace)
            .output()
            .map_err(|e| ArahError::Runtime(format!("verifier command failed to launch: {e}")))?;
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let note = format!(
            "cmd `{verifier_cmd}` exit={}",
            out.status.code().unwrap_or(-1)
        );
        let rev = self.refine_typed(key, new_value, kind, scope, out.status.success(), note)?;
        Ok((rev, combined))
    }

    /// Atomically rolls back a previously committed revision by ID.
    pub fn rollback(&mut self, revision_id: &str) -> Result<HarnessRevision> {
        let orig = self
            .revisions
            .iter()
            .find(|r| r.revision_id == revision_id)
            .cloned()
            .ok_or_else(|| {
                ArahError::Runtime(format!("unknown continual revision '{revision_id}'"))
            })?;
        let current = self.entries.get(&orig.key).cloned();
        let rollback_rev = HarnessRevision {
            revision_id: format!("rb_{}", Uuid::new_v4().simple()),
            key: orig.key.clone(),
            kind: orig.kind,
            scope: orig.scope,
            before: current,
            after: orig.before.clone(),
            verifier_note: format!("rollback of {}", orig.revision_id),
            rolled_back: true,
        };
        self.append_revision(&rollback_rev)?;
        match &orig.before {
            Some(prev) => {
                self.entries.insert(orig.key.clone(), prev.clone());
            }
            None => {
                self.entries.remove(&orig.key);
            }
        }
        self.revisions.push(rollback_rev.clone());
        Ok(rollback_rev)
    }

    fn append_revision(&self, rev: &HarnessRevision) -> Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.history_path)?;
        let mut line = serde_json::to_string(rev)?;
        line.push('\n');
        f.write_all(line.as_bytes())?;
        f.sync_data()?;
        Ok(())
    }

    pub fn entries(&self) -> &BTreeMap<String, String> {
        &self.entries
    }

    pub fn revisions(&self) -> &[HarnessRevision] {
        &self.revisions
    }

    /// Renders a compact IDF-ranked `[harness-digest]` block tailored to `query`
    /// without touching `StablePrefix`.
    pub fn render_digest(&self, query: &str, max_items: usize) -> Option<String> {
        if self.entries.is_empty() || max_items == 0 {
            return None;
        }
        let query_terms = tokenize(query);
        let docs: Vec<(&String, &String, HashSet<String>)> = self
            .entries
            .iter()
            .map(|(k, v)| (k, v, tokenize(&format!("{k} {v}"))))
            .collect();
        let n_docs = docs.len() as f64;
        let mut df: HashMap<String, usize> = HashMap::new();
        for (_, _, terms) in &docs {
            for t in terms {
                *df.entry(t.clone()).or_insert(0) += 1;
            }
        }

        let mut scored: Vec<(f64, &String, &String)> = docs
            .iter()
            .map(|(k, v, terms)| {
                let score: f64 = query_terms
                    .iter()
                    .filter(|qt| terms.contains(*qt))
                    .map(|qt| {
                        let d = df.get(qt).copied().unwrap_or(1) as f64;
                        ((n_docs + 1.0) / (d + 0.5)).ln() + 1.0
                    })
                    .sum();
                (score, *k, *v)
            })
            .collect();

        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(b.1))
        });

        let selected: Vec<String> = scored
            .into_iter()
            .take(max_items)
            .map(|(_, k, v)| format!("- {k}: {v}"))
            .collect();

        Some(format!("[harness-digest]\n{}", selected.join("\n")))
    }
}

fn tokenize(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .map(str::to_ascii_lowercase)
        .filter(|s| s.len() >= 2)
        .collect()
}
