//! Verifier-gated Continual Harness (`/refine`):
//! - Proposes rule/skill updates ONLY when a verifier check passes
//! - Persists atomic `before`/`after` JSONL revisions in `.arah-agent/continual_history.jsonl`
//! - Supports selective rollback by revision ID
//! - Renders a compact IDF-weighted `[harness-digest]` block for injection outside `StablePrefix`

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use similar::TextDiff;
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

/// Telemetry & inspector payload emitted during dual verifier-gated auto-refine passes
/// and continual harness memory distillation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRefineEvent {
    pub phase: String,
    pub pass: usize,
    pub max_passes: usize,
    pub verifier_passed: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

/// Cooldown, turn-interval, branch-version, and SHA-256 content deduplication tracker
/// preventing redundant automatic continual harness distillations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRefineTriggerState {
    pub last_distill_ms: u64,
    pub settled_turns: usize,
    pub branch_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_distilled_digest: Option<String>,
}

impl AutoRefineTriggerState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Computes a deterministic lowercase SHA-256 hex digest for deduplicating distilled lessons.
    pub fn content_digest(content: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(content.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// Returns `true` when `content_digest` matches the most recently distilled revision.
    pub fn is_duplicate_digest(&self, content_digest: &str) -> bool {
        self.last_distilled_digest.as_deref() == Some(content_digest)
    }

    /// Returns `true` if distillation is allowed at `now_ms` under `cooldown_ms`,
    /// or unconditionally when a non-empty `force_reason` is supplied.
    pub fn should_distill_now(
        &self,
        now_ms: u64,
        cooldown_ms: u64,
        force_reason: Option<&str>,
    ) -> bool {
        if force_reason.is_some_and(|r| !r.trim().is_empty()) {
            return true;
        }
        if self.last_distill_ms == 0 && self.last_distilled_digest.is_none() {
            return true;
        }
        now_ms.saturating_sub(self.last_distill_ms) >= cooldown_ms
    }

    /// Records a completed distillation timestamp and content digest.
    pub fn mark_distilled(&mut self, now_ms: u64, content_digest: impl Into<String>) {
        self.last_distill_ms = now_ms;
        self.last_distilled_digest = Some(content_digest.into());
    }

    /// Increments the logical session branch version (clearing the last digest cache and
    /// cooldown timestamp so post-branch lessons are evaluated freshly).
    pub fn bump_branch_version(&mut self) -> u64 {
        self.branch_version = self.branch_version.saturating_add(1);
        self.last_distill_ms = 0;
        self.last_distilled_digest = None;
        self.branch_version
    }

    /// Increments the settled-turn counter and returns `true` every `interval` settled turns.
    pub fn record_settled_turn(&mut self, interval: usize) -> bool {
        self.settled_turns = self.settled_turns.saturating_add(1);
        let eff = interval.max(1);
        self.settled_turns.is_multiple_of(eff)
    }
}

fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn is_ignored_worktree_path(rel: &str) -> bool {
    let cleaned = rel.trim().trim_matches('"');
    cleaned.split(['/', '\\']).any(|seg| {
        matches!(
            seg,
            ".arah-agent" | "target" | ".pytest_cache" | "__pycache__"
        )
    })
}

fn run_git_bounded_stdout(cwd: &Path, args: &[&str], max_bytes: usize) -> Option<(Vec<u8>, bool)> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    let mut truncated = false;
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let remain = max_bytes.saturating_sub(out.len());
                let take = n.min(remain);
                out.extend_from_slice(&buf[..take]);
                if take < n {
                    truncated = true;
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    drop(stdout);
    if truncated {
        let _ = child.kill();
        let _ = child.wait();
        return Some((out, true));
    }
    let status = child.wait().ok()?;
    if !status.success() {
        return None;
    }
    Some((out, false))
}

/// Captures a read-only, zero-side-effect SHA-256 fingerprint of a git worktree
/// (`status --porcelain=v1` + `diff --no-ext-diff` + staged diff + up to 64 untracked files),
/// ignoring `.arah-agent/`, `target/`, `.pytest_cache/`, and `__pycache__/`, and bounding
/// `git diff` hashing at 4 MiB so giant binary diffs cannot OOM. Returns `None` if `workspace`
/// is not inside a git repository or if `git` is unavailable.
pub fn capture_worktree_fingerprint(workspace: &Path) -> Option<String> {
    const MAX_UNTRACKED_FILES: usize = 64;
    const MAX_UNTRACKED_CONTENT_BYTES: u64 = 64 * 1024;
    const MAX_GIT_DIFF_BYTES: usize = 4 * 1024 * 1024;

    let resolved = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let git_root = find_git_root(&resolved)?;

    let (status_bytes, status_trunc) = run_git_bounded_stdout(
        &resolved,
        &[
            "-c",
            "core.fsmonitor=false",
            "-c",
            "diff.autoRefreshIndex=false",
            "-c",
            "core.quotepath=false",
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--",
            ".",
            ":(exclude).arah-agent",
            ":(exclude)target",
            ":(exclude).pytest_cache",
            ":(exclude)__pycache__",
        ],
        MAX_GIT_DIFF_BYTES,
    )?;

    let (diff_bytes, diff_trunc) = run_git_bounded_stdout(
        &resolved,
        &[
            "-c",
            "core.fsmonitor=false",
            "-c",
            "diff.autoRefreshIndex=false",
            "--no-optional-locks",
            "diff",
            "--no-ext-diff",
            "--",
            ".",
            ":(exclude).arah-agent",
            ":(exclude)target",
            ":(exclude).pytest_cache",
            ":(exclude)__pycache__",
        ],
        MAX_GIT_DIFF_BYTES,
    )?;

    let cached_diff = run_git_bounded_stdout(
        &resolved,
        &[
            "-c",
            "core.fsmonitor=false",
            "-c",
            "diff.autoRefreshIndex=false",
            "--no-optional-locks",
            "diff",
            "--cached",
            "--no-ext-diff",
            "--",
            ".",
            ":(exclude).arah-agent",
            ":(exclude)target",
            ":(exclude).pytest_cache",
            ":(exclude)__pycache__",
        ],
        MAX_GIT_DIFF_BYTES,
    );

    let mut hasher = Sha256::new();
    hasher.update(b"status:\n");

    let status_text = String::from_utf8_lossy(&status_bytes);
    let mut untracked: Vec<String> = Vec::new();
    for line in status_text.lines() {
        if line.len() < 4 || !line.is_char_boundary(2) || !line.is_char_boundary(3) {
            continue;
        }
        let xy = &line[..2];
        let path_part = &line[3..];
        if path_part.split(" -> ").any(is_ignored_worktree_path) {
            continue;
        }
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
        if xy == "??" {
            let clean = path_part.trim().trim_matches('"').to_string();
            if !clean.is_empty() {
                untracked.push(clean);
            }
        }
    }
    if status_trunc {
        hasher.update(b"\0status_truncated\n");
    }

    untracked.sort();
    hasher.update(b"\0untracked:\n");
    for rel in untracked.into_iter().take(MAX_UNTRACKED_FILES) {
        let rel_path = Path::new(&rel);
        if rel_path.is_absolute()
            || rel_path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir))
        {
            continue;
        }
        let abs = git_root.join(rel_path);
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        if let Ok(meta) = fs::symlink_metadata(&abs) {
            hasher.update(meta.len().to_le_bytes());
            if let Ok(mtime) = meta.modified()
                && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
            {
                hasher.update(dur.as_secs().to_le_bytes());
                hasher.update(dur.subsec_nanos().to_le_bytes());
            }
            if meta.is_file()
                && meta.len() <= MAX_UNTRACKED_CONTENT_BYTES
                && let Ok(bytes) = fs::read(&abs)
            {
                hasher.update(b"\0body:");
                hasher.update(&bytes);
            }
        }
        hasher.update(b"\n");
    }

    hasher.update(b"\0diff:\n");
    hasher.update(&diff_bytes);
    if diff_trunc {
        hasher.update(b"\0diff_truncated\n");
    }
    if let Some((cached_bytes, cached_trunc)) = cached_diff {
        hasher.update(b"\0cached_diff:\n");
        hasher.update(&cached_bytes);
        if cached_trunc {
            hasher.update(b"\0cached_diff_truncated\n");
        }
    }

    Some(hex::encode(hasher.finalize()))
}

fn is_ignored_walk_entry(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | ".arah-agent"
            | "target"
            | ".venv"
            | "node_modules"
            | ".pytest_cache"
            | "__pycache__"
    )
}

fn walk_workspace_fingerprint_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<(String, u64, u64, u32)>,
) {
    const MAX_WALK_FILES: usize = 512;
    const MAX_WALK_DEPTH: usize = 6;

    if out.len() >= MAX_WALK_FILES || depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<fs::DirEntry> = rd.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        if out.len() >= MAX_WALK_FILES {
            break;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if is_ignored_walk_entry(&name_str) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if depth < MAX_WALK_DEPTH {
                walk_workspace_fingerprint_files(root, &path, depth + 1, out);
            }
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let (secs, nanos) = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| (d.as_secs(), d.subsec_nanos()))
                .unwrap_or((0, 0));
            out.push((rel, meta.len(), secs, nanos));
        }
    }
}

/// Captures a deterministic SHA-256 workspace fingerprint for anti-spin detection.
/// Prefers `capture_worktree_fingerprint` inside git repositories and falls back to a
/// bounded metadata walk (up to 512 files, depth <= 6) in non-git workspaces.
pub fn capture_workspace_fingerprint(workspace: &Path) -> Option<String> {
    if let Some(git_fp) = capture_worktree_fingerprint(workspace) {
        return Some(git_fp);
    }
    if !workspace.is_dir() {
        return None;
    }
    let resolved = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let mut files: Vec<(String, u64, u64, u32)> = Vec::new();
    walk_workspace_fingerprint_files(&resolved, &resolved, 0, &mut files);
    let mut hasher = Sha256::new();
    hasher.update(b"workspace_walk_v1:\n");
    for (rel, len, secs, nanos) in &files {
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(len.to_le_bytes());
        hasher.update(secs.to_le_bytes());
        hasher.update(nanos.to_le_bytes());
        hasher.update(b"\n");
    }
    Some(hex::encode(hasher.finalize()))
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

    /// Returns all persisted revisions in chronological order for `/refine list` and inspectors.
    pub fn list_revisions(&self) -> Vec<&HarnessRevision> {
        self.revisions.iter().collect()
    }

    /// Returns the most recently persisted revision, if any.
    pub fn latest_revision(&self) -> Option<&HarnessRevision> {
        self.revisions.last()
    }

    /// Renders a unified textual diff for a revision (used by `/refine list` and `Ctrl+O`).
    pub fn render_revision_diff(rev: &HarnessRevision) -> String {
        let mut before = rev.before.clone().unwrap_or_default();
        let mut after = rev.after.clone().unwrap_or_default();
        if !before.is_empty() && !before.ends_with('\n') {
            before.push('\n');
        }
        if !after.is_empty() && !after.ends_with('\n') {
            after.push('\n');
        }
        let body = TextDiff::from_lines(&before, &after)
            .unified_diff()
            .header(&format!("a/{}", rev.key), &format!("b/{}", rev.key))
            .to_string();
        let kind_label = match rev.kind {
            EntryKind::Prompt => "prompt",
            EntryKind::Memory => "memory",
            EntryKind::Skill => "skill",
            EntryKind::Subagent => "subagent",
        };
        let scope_label = match rev.scope {
            EntryScope::Local => "local",
            EntryScope::Global => "global",
        };
        let action = if rev.rolled_back {
            "rollback"
        } else {
            "refine"
        };
        let header = format!(
            "[{action}] {} ({kind_label}/{scope_label}) key={} note={}",
            rev.revision_id, rev.key, rev.verifier_note
        );
        if body.trim().is_empty() {
            format!("{header}\n(no textual diff)")
        } else {
            format!("{header}\n{body}")
        }
    }

    /// Deduplicates `value` against the active entry for `key`, returning `Ok(None)` when an
    /// identical value is already stored so automatic distillation never spams no-op revisions.
    pub fn distill_verified_lesson(
        &mut self,
        key: &str,
        value: &str,
        kind: EntryKind,
        scope: EntryScope,
        verifier_note: &str,
    ) -> Result<Option<HarnessRevision>> {
        let trimmed_key = key.trim();
        let trimmed_val = value.trim();
        if trimmed_key.is_empty() || trimmed_val.is_empty() {
            return Ok(None);
        }
        if self.entries.get(trimmed_key).map(String::as_str) == Some(trimmed_val) {
            return Ok(None);
        }
        let rev = self.refine_typed(trimmed_key, trimmed_val, kind, scope, true, verifier_note)?;
        Ok(Some(rev))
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
