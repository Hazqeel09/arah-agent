//! Stale-anchor-proof Hashline editor inspired by `oh-my-pi/crates/edit`:
//! - Rejects special files (FIFO, char/block devices, sockets) before reading
//! - Enforces workspace root containment (blocking `..` and symlink escapes)
//! - Preserves UTF-8 BOM and CRLF/LF line endings
//! - 4-hex BLAKE2s `[N#TAG]` anchors + `enforce_seen_lines` + overlap rejection
//! - Atomic same-directory temp-write + rename + unified diff via `similar`

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, FileType};
use std::path::{Component, Path, PathBuf};

use blake2::{Blake2s256, Digest};
use serde::{Deserialize, Serialize};
use similar::TextDiff;
use uuid::Uuid;

use arah_types::{ArahError, Result};

/// Maximum file size read directly into HashlineEditor / VFS memory (32 MiB).
pub const MAX_TEXT_FILE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HashlineEditOp {
    /// 1-based start line number.
    pub start_line: usize,
    /// Expected 4-hex tag for `start_line` (may be empty only when verified by `file_tag`).
    #[serde(default)]
    pub start_tag: String,
    /// Optional 1-based inclusive end line number (defaults to `start_line`).
    #[serde(default)]
    pub end_line: Option<usize>,
    /// Optional expected 4-hex tag for `end_line`.
    #[serde(default)]
    pub end_tag: Option<String>,
    /// Replacement text lines (empty vec deletes the targeted line span).
    pub new_lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HashlineEditOutcome {
    pub path: String,
    pub lines_before: usize,
    pub lines_after: usize,
    pub diff: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relocated_anchors: Vec<String>,
    #[serde(default)]
    pub normalized_prefixes: usize,
    #[serde(default)]
    pub file_tag: String,
    #[serde(default)]
    pub is_new_file: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_anchors: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEnding {
    Lf,
    CrLf,
}

/// Computes the canonical 4-hex BLAKE2s tag for a single source line.
pub fn compute_line_tag(line: &str) -> String {
    let trimmed_cr = line.strip_suffix('\r').unwrap_or(line);
    let mut hasher = Blake2s256::new();
    hasher.update(trimmed_cr.as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..2])
}

/// Computes the canonical 4-hex BLAKE2s whole-file tag over LF-normalized file content.
pub fn compute_file_tag(content: &str) -> String {
    let (_, _, lf) = normalize_text(content);
    let mut hasher = Blake2s256::new();
    hasher.update(lf.as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..2])
}

fn normalize_tag(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(after_open) = s.strip_prefix('[') {
        if let Some(close) = after_open.find(']') {
            s = after_open[..close].trim();
        } else {
            s = after_open.trim();
        }
    }
    if let Some((_, after_hash)) = s.rsplit_once('#') {
        s = after_hash.trim();
    }
    s.to_ascii_lowercase()
}

/// Formats lines with 1-based `[N#TAG]` anchors.
pub fn format_tagged_lines(lines: &[&str], start_line: usize) -> String {
    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate() {
        let lineno = start_line + idx;
        let tag = compute_line_tag(line);
        out.push_str(&format!("[{lineno}#{tag}] {line}\n"));
    }
    out
}

/// Workspace-scoped Hashline editor tracking every line and whole-file tag seen by the agent.
#[derive(Debug)]
pub struct HashlineEditor {
    workspace_root: PathBuf,
    seen_lines: HashMap<PathBuf, HashMap<usize, String>>,
    seen_file_tags: HashMap<PathBuf, String>,
}

impl HashlineEditor {
    pub fn new(workspace_root: impl AsRef<Path>) -> Result<Self> {
        let canon = fs::canonicalize(workspace_root.as_ref())
            .unwrap_or_else(|_| workspace_root.as_ref().to_path_buf());
        Ok(Self {
            workspace_root: canon,
            seen_lines: HashMap::new(),
            seen_file_tags: HashMap::new(),
        })
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Returns the effective workspace root for the current async task, honoring any task-local
    /// swarm worktree override (canonicalized when present on disk).
    pub fn effective_workspace_root(&self) -> PathBuf {
        let raw = crate::swarm::current_workspace_override()
            .unwrap_or_else(|| self.workspace_root.clone());
        fs::canonicalize(&raw).unwrap_or(raw)
    }

    /// Returns the last observed whole-file tag for `raw_path`, if it has been read or written.
    pub fn seen_file_tag(&self, raw_path: &str) -> Option<String> {
        let canon = self.resolve_safe_path(raw_path, true).ok()?;
        self.seen_file_tags.get(&canon).cloned()
    }

    /// Records a line+tag already observed via `grep_search` so subsequent `hashline_edit` calls
    /// succeed in 1 turn without forcing a redundant `hashline_read` round-trip.
    pub fn record_seen_line(&mut self, raw_path: &str, line: usize, tag: &str) -> Result<()> {
        let resolved = self.resolve_safe_path(raw_path, true)?;
        self.seen_lines
            .entry(resolved)
            .or_default()
            .insert(line, normalize_tag(tag));
        Ok(())
    }

    /// Resolves `raw_path` under the effective workspace root, rejecting `..` or symlink escapes outside root.
    pub fn resolve_safe_path(&self, raw_path: &str, must_exist: bool) -> Result<PathBuf> {
        let root = self.effective_workspace_root();
        let p = Path::new(raw_path);
        let candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        };

        let resolved = if must_exist || candidate.exists() {
            fs::canonicalize(&candidate)
                .map_err(|e| ArahError::Edit(format!("cannot resolve path '{raw_path}': {e}")))?
        } else {
            let parent = candidate.parent().ok_or_else(|| {
                ArahError::Edit(format!("path '{raw_path}' has no parent directory"))
            })?;
            let fname = candidate
                .file_name()
                .ok_or_else(|| ArahError::Edit(format!("path '{raw_path}' has no file name")))?;
            let canon_parent = fs::canonicalize(parent).map_err(|e| {
                ArahError::Edit(format!("parent of '{raw_path}' does not exist: {e}"))
            })?;
            canon_parent.join(fname)
        };

        if !resolved.starts_with(&root) {
            return Err(ArahError::Security(format!(
                "path escape denied: '{raw_path}' resolves outside workspace root '{}'",
                root.display()
            )));
        }
        Ok(resolved)
    }

    /// Reads a file (or line slice) with `[N#TAG]` markers and records seen line tags.
    pub fn read_tagged(
        &mut self,
        raw_path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<String> {
        let canon = self.resolve_safe_path(raw_path, true)?;
        reject_special_file(&canon)?;
        enforce_max_file_size(&canon)?;
        let raw = fs::read_to_string(&canon)?;
        let (_, _, lf_text) = normalize_text(&raw);
        let lines = split_logical_lines(&lf_text);
        let total = lines.len();
        let s = start_line.unwrap_or(1).max(1);
        let e = end_line.unwrap_or(total).min(total);
        if total == 0 || s > e {
            return Ok(String::new());
        }
        // Only mint a whole-file `file_tag` when the ENTIRE non-empty file was read.
        if s == 1 && e == total {
            let file_tag = compute_file_tag(&lf_text);
            self.seen_file_tags.insert(canon.clone(), file_tag);
        }

        let seen = self.seen_lines.entry(canon).or_default();
        let mut out = String::new();
        for lineno in s..=e {
            let line = &lines[lineno - 1];
            let tag = compute_line_tag(line);
            seen.insert(lineno, tag.clone());
            out.push_str(&format!("[{lineno}#{tag}] {line}\n"));
        }
        Ok(out)
    }

    /// Applies one or more stale-anchor-verified edits atomically and returns a unified diff.
    pub fn apply_edits(
        &mut self,
        raw_path: &str,
        edits: &[HashlineEditOp],
        enforce_seen_lines: bool,
    ) -> Result<HashlineEditOutcome> {
        self.apply_edits_with_file_tag(raw_path, edits, None, enforce_seen_lines)
    }

    /// Applies one or more edits atomically with optional whole-file `file_tag` verification,
    /// normalized tag matching (`[N#TAG]`, `N#TAG`, `#TAG`, uppercase hex), batch mismatch
    /// context reporting, and post-edit `updated_anchors` for follow-up edits without re-reading.
    pub fn apply_edits_with_file_tag(
        &mut self,
        rel_path: &str,
        edits: &[HashlineEditOp],
        file_tag: Option<&str>,
        enforce_seen: bool,
    ) -> Result<HashlineEditOutcome> {
        if edits.is_empty() {
            return Err(ArahError::Edit("edits list cannot be empty".into()));
        }
        let canon = self.resolve_safe_path(rel_path, true)?;
        reject_special_file(&canon)?;
        enforce_max_file_size(&canon)?;
        let raw = fs::read_to_string(&canon)?;
        let (bom, ending, lf_text) = normalize_text(&raw);
        let had_trailing_nl = lf_text.ends_with('\n');
        let lines = split_logical_lines(&lf_text);
        let cur_file_tag = compute_file_tag(&lf_text);

        let req_file_tag = match file_tag {
            Some(raw_ft) if !raw_ft.trim().is_empty() => {
                let norm = normalize_tag(raw_ft);
                if norm.is_empty() {
                    return Err(ArahError::Edit(format!(
                        "malformed file_tag '{raw_ft}' for '{rel_path}': expected a 4-hex tag (e.g. 'a1b2' or '#a1b2')"
                    )));
                }
                Some(norm)
            }
            _ => None,
        };
        let seen_ft = self.seen_file_tags.get(&canon);
        let whole_file_seen = seen_ft == Some(&cur_file_tag);
        let file_tag_verified = req_file_tag
            .as_ref()
            .is_some_and(|ft| ft == &cur_file_tag && whole_file_seen);

        let mut spans: Vec<(usize, usize, &HashlineEditOp)> = Vec::with_capacity(edits.len());
        let mut relocated_anchors: Vec<String> = Vec::new();
        let seen_map = self.seen_lines.get(&canon);
        let all_tags: Vec<String> = lines.iter().map(|l| compute_line_tag(l)).collect();
        let mut anchor_failures: Vec<String> = Vec::new();
        let mut failing_lines: BTreeSet<usize> = BTreeSet::new();

        // Fail closed immediately if caller supplied a stale file_tag that disagrees with disk.
        if let Some(ref ft) = req_file_tag
            && ft != &cur_file_tag
        {
            for op in edits {
                failing_lines.insert(op.start_line);
                if let Some(el) = op.end_line {
                    failing_lines.insert(el);
                }
            }
            anchor_failures.push(format!(
                "stale file_tag for '{rel_path}': expected #{ft}, actual #{cur_file_tag}"
            ));
            return Err(ArahError::Edit(format_batch_anchor_failures(
                rel_path,
                &cur_file_tag,
                &anchor_failures,
                &failing_lines,
                &lines,
                &all_tags,
            )));
        }

        // 1. Validate ranges, normalized tags (with unambiguous shifted-anchor auto-recovery),
        //    file_tag proof, and enforce_seen across the entire batch before rejecting.
        let mut first_seen_violation: Option<String> = None;

        for op in edits {
            let orig_s = op.start_line;
            let orig_e = op.end_line.unwrap_or(orig_s);
            if orig_s < 1 || orig_e < orig_s {
                return Err(ArahError::Edit(format!(
                    "invalid line span {orig_s}..={orig_e} for file with {} lines",
                    lines.len()
                )));
            }

            let raw_start_trimmed = op.start_tag.trim();
            let norm_start = normalize_tag(raw_start_trimmed);
            if !raw_start_trimmed.is_empty() && norm_start.is_empty() {
                return Err(ArahError::Edit(format!(
                    "malformed start_tag '{}' at '{rel_path}' line {orig_s}: expected a 4-hex tag (e.g. 'a1b2', '#a1b2', or '[{orig_s}#a1b2]')",
                    op.start_tag
                )));
            }
            let norm_end = match op.end_tag.as_deref() {
                Some(raw_end) if !raw_end.trim().is_empty() => {
                    let norm = normalize_tag(raw_end);
                    if norm.is_empty() {
                        return Err(ArahError::Edit(format!(
                            "malformed end_tag '{raw_end}' at '{rel_path}' line {orig_e}: expected a 4-hex tag (e.g. 'a1b2', '#a1b2', or '[{orig_e}#a1b2]')"
                        )));
                    }
                    Some(norm)
                }
                _ => None,
            };

            let mut s = orig_s;
            let mut e = orig_e;
            let span_len = orig_e - orig_s;

            if norm_start.is_empty() {
                if !file_tag_verified {
                    failing_lines.insert(orig_s);
                    failing_lines.insert(orig_e);
                    let detail = if req_file_tag.is_some() {
                        format!(
                            "missing start_tag at '{rel_path}' line {orig_s}: provided file_tag was not previously read/written in this session"
                        )
                    } else {
                        format!(
                            "missing start_tag at '{rel_path}' line {orig_s}: supply start_tag or a verified file_tag"
                        )
                    };
                    anchor_failures.push(detail);
                    continue;
                }
                if orig_s > lines.len() || orig_e > lines.len() {
                    return Err(ArahError::Edit(format!(
                        "invalid line span {orig_s}..={orig_e} for file with {} lines",
                        lines.len()
                    )));
                }
            } else {
                let start_matches = s <= lines.len() && all_tags[s - 1] == norm_start;
                if !start_matches {
                    let matching_lines: Vec<usize> = all_tags
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, t)| {
                            if t == &norm_start {
                                Some(idx + 1)
                            } else {
                                None
                            }
                        })
                        .collect();
                    let can_relocate = matching_lines.len() == 1
                        && (!enforce_seen
                            || file_tag_verified
                            || seen_map.is_some_and(|m| {
                                m.get(&orig_s)
                                    .is_some_and(|t| normalize_tag(t) == norm_start)
                            }));
                    let relocated_s = if can_relocate {
                        let cand_s = matching_lines[0];
                        let cand_e = cand_s + span_len;
                        let end_ok = cand_e <= lines.len()
                            && norm_end
                                .as_ref()
                                .is_none_or(|et| all_tags[cand_e - 1] == *et);
                        if end_ok { Some((cand_s, cand_e)) } else { None }
                    } else {
                        None
                    };

                    if let Some((new_s, new_e)) = relocated_s {
                        relocated_anchors.push(format!("{orig_s}->{new_s}"));
                        s = new_s;
                        e = new_e;
                    } else {
                        failing_lines.insert(orig_s);
                        failing_lines.insert(orig_e);
                        anchor_failures.push(format_single_stale_anchor(
                            rel_path,
                            orig_s,
                            &norm_start,
                            &all_tags,
                            &matching_lines,
                        ));
                        continue;
                    }
                }
            }

            if e > lines.len() {
                return Err(ArahError::Edit(format!(
                    "invalid line span {s}..={e} for file with {} lines",
                    lines.len()
                )));
            }
            if let Some(ref et) = norm_end {
                let actual_end_tag = &all_tags[e - 1];
                if actual_end_tag != et {
                    let matching_end: Vec<usize> = all_tags
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, t)| if t == et { Some(idx + 1) } else { None })
                        .collect();
                    failing_lines.insert(s);
                    failing_lines.insert(e);
                    anchor_failures.push(format_single_stale_anchor(
                        rel_path,
                        e,
                        et,
                        &all_tags,
                        &matching_end,
                    ));
                    continue;
                }
            }
            if enforce_seen && !whole_file_seen {
                let seen_start = seen_map
                    .and_then(|m| m.get(&orig_s))
                    .map(|t| normalize_tag(t.as_str()));
                if seen_start.as_deref() != Some(norm_start.as_str()) {
                    if first_seen_violation.is_none() {
                        first_seen_violation = Some(format!(
                            "enforce_seen_lines violation: line {orig_s} of '{rel_path}' was not read with matching tag before editing"
                        ));
                    }
                    continue;
                }
                if orig_e != orig_s {
                    let expected_end = norm_end
                        .as_deref()
                        .unwrap_or_else(|| all_tags[e - 1].as_str());
                    let seen_end = seen_map
                        .and_then(|m| m.get(&orig_e))
                        .map(|t| normalize_tag(t.as_str()));
                    if seen_end.as_deref() != Some(expected_end) {
                        if first_seen_violation.is_none() {
                            first_seen_violation = Some(format!(
                                "enforce_seen_lines violation: end line {orig_e} of '{rel_path}' was not read with matching tag before editing"
                            ));
                        }
                        continue;
                    }
                    let missing_mid = ((orig_s + 1)..orig_e).find(|ln| {
                        seen_map
                            .and_then(|m| m.get(ln))
                            .map(|t| normalize_tag(t.as_str()))
                            .is_none_or(|t| {
                                let shifted_ln = s + (*ln - orig_s);
                                shifted_ln > all_tags.len() || t != all_tags[shifted_ln - 1]
                            })
                    });
                    if let Some(mid_ln) = missing_mid {
                        if first_seen_violation.is_none() {
                            first_seen_violation = Some(format!(
                                "enforce_seen_lines violation: line {mid_ln} of '{rel_path}' inside span {orig_s}..={orig_e} was not read with matching tag before editing"
                            ));
                        }
                        continue;
                    }
                }
            }
            spans.push((s, e, op));
        }

        if !anchor_failures.is_empty() {
            return Err(ArahError::Edit(format_batch_anchor_failures(
                rel_path,
                &cur_file_tag,
                &anchor_failures,
                &failing_lines,
                &lines,
                &all_tags,
            )));
        }
        if let Some(seen_err) = first_seen_violation {
            return Err(ArahError::Edit(seen_err));
        }

        // 2. Reject overlapping spans
        spans.sort_by_key(|(s, e, _)| (*s, *e));
        for pair in spans.windows(2) {
            let (s1, e1, _) = pair[0];
            let (s2, e2, _) = pair[1];
            if s2 <= e1 {
                return Err(ArahError::Edit(format!(
                    "overlapping edit spans {s1}..={e1} and {s2}..={e2}"
                )));
            }
        }

        // 3. Normalize accidentally copied `[N#TAG] ` or uniform `+` diff prefixes & compute post-edit ranges
        let mut normalized_prefixes = 0usize;
        let mut prepared: Vec<(usize, usize, Vec<String>)> = Vec::with_capacity(spans.len());
        let mut edited_ranges: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
        let mut line_offset: isize = 0;
        for (s, e, op) in spans {
            let (clean_lines, stripped) = normalize_copied_prefixes(&op.new_lines);
            normalized_prefixes += stripped;
            let new_start = ((s as isize) + line_offset).max(1) as usize;
            let old_len = e - s + 1;
            let new_len = clean_lines.len();
            let new_end = if new_len == 0 {
                new_start
            } else {
                new_start + new_len - 1
            };
            edited_ranges.push((new_start, new_end));
            line_offset += (new_len as isize) - (old_len as isize);
            prepared.push((s, e, clean_lines));
        }

        let applied_spans: Vec<(usize, usize, usize)> = prepared
            .iter()
            .map(|(s, e, clean_lines)| (*s, *e, clean_lines.len()))
            .collect();

        let mut updated = lines.clone();
        for (s, e, clean_lines) in prepared.into_iter().rev() {
            updated.splice((s - 1)..e, clean_lines);
        }

        let mut after_lf = updated.join("\n");
        if had_trailing_nl && !updated.is_empty() {
            after_lf.push('\n');
        }
        let diff = TextDiff::from_lines(&lf_text, &after_lf)
            .unified_diff()
            .header(&format!("a/{rel_path}"), &format!("b/{rel_path}"))
            .to_string();

        // 4. Restore BOM + line endings and write atomically via same-dir temp + rename
        let mut out_bytes = String::with_capacity(bom.len() + after_lf.len() + 16);
        out_bytes.push_str(bom);
        match ending {
            LineEnding::Lf => out_bytes.push_str(&after_lf),
            LineEnding::CrLf => out_bytes.push_str(&after_lf.replace('\n', "\r\n")),
        }

        let parent = canon
            .parent()
            .ok_or_else(|| ArahError::Edit("target file has no parent dir".into()))?;
        let orig_perms = fs::metadata(&canon).ok().map(|m| m.permissions());
        let tmp_path = parent.join(format!(".arah_edit_{}.tmp", Uuid::new_v4().simple()));
        fs::write(&tmp_path, out_bytes.as_bytes())?;
        if let Some(perms) = orig_perms {
            let _ = fs::set_permissions(&tmp_path, perms);
        }
        if let Err(e) = fs::rename(&tmp_path, &canon) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.into());
        }

        // Refresh seen lines & file tag for the updated file.
        // Only mint/retain a whole-file `file_tag` and mark all lines seen when the ENTIRE file
        // was already seen before this edit; partial-read edits preserve `enforce_seen_lines`
        // protection on unread lines by shifting previously-seen indices and adding only newly
        // written lines.
        let new_tags: Vec<String> = updated.iter().map(|l| compute_line_tag(l)).collect();
        let outcome_file_tag = if whole_file_seen {
            let new_file_tag = compute_file_tag(&after_lf);
            let mut new_seen = HashMap::new();
            for (idx, tag) in new_tags.iter().enumerate() {
                new_seen.insert(idx + 1, tag.clone());
            }
            self.seen_lines.insert(canon.clone(), new_seen);
            self.seen_file_tags.insert(canon, new_file_tag.clone());
            new_file_tag
        } else {
            self.seen_file_tags.remove(&canon);
            let mut new_seen = HashMap::new();
            if let Some(prev_seen) = self.seen_lines.get(&canon) {
                for (&old_ln, old_tag) in prev_seen {
                    if old_ln < 1 || old_ln > lines.len() {
                        continue;
                    }
                    let mut inside_edit = false;
                    let mut delta: isize = 0;
                    for &(s, e, new_len) in &applied_spans {
                        if old_ln >= s && old_ln <= e {
                            inside_edit = true;
                            break;
                        }
                        if e < old_ln {
                            let old_len = e - s + 1;
                            delta += (new_len as isize) - (old_len as isize);
                        } else {
                            break;
                        }
                    }
                    if !inside_edit
                        && let Ok(new_ln) = usize::try_from((old_ln as isize) + delta)
                        && new_ln >= 1
                        && new_ln <= new_tags.len()
                    {
                        new_seen.insert(new_ln, old_tag.clone());
                    }
                }
            }
            let mut offset: isize = 0;
            for &(s, e, new_len) in &applied_spans {
                if new_len > 0
                    && let Ok(new_start) = usize::try_from((s as isize) + offset)
                {
                    for ln in new_start..(new_start + new_len) {
                        if ln >= 1 && ln <= new_tags.len() {
                            new_seen.insert(ln, new_tags[ln - 1].clone());
                        }
                    }
                }
                let old_len = e - s + 1;
                offset += (new_len as isize) - (old_len as isize);
            }
            self.seen_lines.insert(canon, new_seen);
            String::new()
        };

        let updated_anchors = format_updated_anchors(&updated, &new_tags, &edited_ranges, 40);

        Ok(HashlineEditOutcome {
            path: rel_path.to_string(),
            lines_before: lines.len(),
            lines_after: updated.len(),
            diff,
            relocated_anchors,
            normalized_prefixes,
            file_tag: outcome_file_tag,
            is_new_file: false,
            updated_anchors,
        })
    }

    /// Creates or atomically overwrites a workspace-contained file (rejecting lexical `..`
    /// escapes, dangling symlinks, and special files), preserving existing Unix permissions
    /// and populating `seen_lines` for subsequent Hashline edits.
    pub fn write_file_atomic(
        &mut self,
        raw_path: &str,
        content: &str,
        create_parents: bool,
    ) -> Result<HashlineEditOutcome> {
        let root = self.effective_workspace_root();
        let p = Path::new(raw_path);
        let candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        };
        // 1. Lexically normalize BEFORE touching the filesystem so `nonexistent/../../outside`
        //    can NEVER create directories outside `root`!
        let lexical = lexical_normalize(&candidate);
        if !lexical.starts_with(&root) {
            return Err(ArahError::Security(format!(
                "path escape denied: '{raw_path}' lexically resolves outside workspace root '{}'",
                root.display()
            )));
        }
        // Reject symlinks (including dangling symlinks) at target location
        if let Ok(lmeta) = fs::symlink_metadata(&lexical)
            && lmeta.file_type().is_symlink()
        {
            return Err(ArahError::Security(format!(
                "refusing to write through symlink '{raw_path}'"
            )));
        }

        if create_parents && let Some(parent) = lexical.parent() {
            // Walk every existing prefix component to ensure no symlink ancestor escapes root
            let mut ancestor = parent;
            while !ancestor.exists() {
                ancestor = ancestor.parent().ok_or_else(|| {
                    ArahError::Security(format!("cannot verify parent root for '{raw_path}'"))
                })?;
            }
            let canon_anc = fs::canonicalize(ancestor)?;
            if !canon_anc.starts_with(&root) {
                return Err(ArahError::Security(format!(
                    "path escape denied: '{raw_path}' resolves outside workspace root '{}'",
                    root.display()
                )));
            }
            fs::create_dir_all(parent)?;
        }
        let target = self.resolve_safe_path(lexical.to_str().unwrap_or(raw_path), false)?;
        let existed = target.exists();
        let (before_text, orig_perms) = if existed {
            reject_special_file(&target)?;
            enforce_max_file_size(&target)?;
            let perms = fs::metadata(&target).ok().map(|m| m.permissions());
            (fs::read_to_string(&target)?, perms)
        } else {
            (String::new(), None)
        };
        let (_, _, before_lf) = normalize_text(&before_text);
        let (_, _, after_lf) = normalize_text(content);
        let lines_before = split_logical_lines(&before_lf).len();
        let after_lines = split_logical_lines(&after_lf);

        let parent = target
            .parent()
            .ok_or_else(|| ArahError::Edit("target file has no parent dir".into()))?;
        let tmp_path = parent.join(format!(".arah_write_{}.tmp", Uuid::new_v4().simple()));
        fs::write(&tmp_path, content.as_bytes())?;
        if let Some(perms) = orig_perms {
            let _ = fs::set_permissions(&tmp_path, perms);
        }
        if let Err(e) = fs::rename(&tmp_path, &target) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.into());
        }

        let canon = fs::canonicalize(&target).unwrap_or(target);
        let file_tag = compute_file_tag(&after_lf);
        let mut new_seen = HashMap::new();
        for (idx, line) in after_lines.iter().enumerate() {
            new_seen.insert(idx + 1, compute_line_tag(line));
        }
        self.seen_lines.insert(canon.clone(), new_seen);
        self.seen_file_tags.insert(canon, file_tag.clone());

        let old_header = if existed {
            format!("a/{raw_path}")
        } else {
            "/dev/null".to_string()
        };
        let diff = TextDiff::from_lines(&before_lf, &after_lf)
            .unified_diff()
            .header(&old_header, &format!("b/{raw_path}"))
            .to_string();

        Ok(HashlineEditOutcome {
            path: raw_path.to_string(),
            lines_before,
            lines_after: after_lines.len(),
            diff,
            relocated_anchors: Vec::new(),
            normalized_prefixes: 0,
            file_tag,
            is_new_file: !existed,
            updated_anchors: None,
        })
    }
}

/// Opportunistically strips accidentally copied `[N#TAG] ` Hashline markers or uniform `+`
/// diff prefixes from model-emitted `new_lines` (from `oh-my-pi/crates/edit/src/modes/hashline/prefixes.rs`).
pub fn normalize_copied_prefixes(lines: &[String]) -> (Vec<String>, usize) {
    if lines.is_empty() {
        return (Vec::new(), 0);
    }
    // Check if ALL non-empty lines start with `[N#XXXX] `
    let mut hash_stripped = Vec::with_capacity(lines.len());
    let mut hash_hits = 0usize;
    let mut non_empty = 0usize;
    for l in lines {
        if l.is_empty() {
            hash_stripped.push(String::new());
            continue;
        }
        non_empty += 1;
        if let Some(rest) = strip_hashline_marker(l) {
            hash_hits += 1;
            hash_stripped.push(rest.to_string());
        } else {
            hash_stripped.push(l.clone());
        }
    }
    if non_empty > 0 && hash_hits == non_empty {
        return (hash_stripped, hash_hits);
    }

    // Check if >= 2 lines ALL carry a uniform `+` unified-diff prefix (excluding `+++`)
    if non_empty >= 2
        && lines
            .iter()
            .filter(|l| !l.is_empty())
            .all(|l| l.starts_with('+') && !l.starts_with("+++"))
    {
        let out: Vec<String> = lines
            .iter()
            .map(|l| l.strip_prefix('+').unwrap_or(l).to_string())
            .collect();
        return (out, non_empty);
    }

    (lines.to_vec(), 0)
}

fn strip_hashline_marker(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('[')?;
    let (num_and_tag, after) = rest.split_once("] ")?;
    let (num, tag) = num_and_tag.split_once('#')?;
    if !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
        && tag.len() == 4
        && tag.bytes().all(|b| b.is_ascii_hexdigit())
    {
        Some(after)
    } else {
        None
    }
}

fn format_single_stale_anchor(
    raw_path: &str,
    lineno: usize,
    expected_tag: &str,
    all_tags: &[String],
    matching_lines: &[usize],
) -> String {
    let actual = if lineno >= 1 && lineno <= all_tags.len() {
        format!("#{}", all_tags[lineno - 1])
    } else {
        "<out-of-range>".to_string()
    };
    let mut msg = format!(
        "stale anchor at '{raw_path}' line {lineno}: expected #{expected_tag}, actual {actual}."
    );
    if !matching_lines.is_empty() {
        let locs: Vec<String> = matching_lines
            .iter()
            .map(|n| format!("{lineno}->{n}"))
            .collect();
        msg.push_str(&format!(" Matching tag found at: {}.", locs.join(", ")));
    }
    msg
}

fn format_batch_anchor_failures(
    raw_path: &str,
    cur_file_tag: &str,
    failures: &[String],
    failing_lines: &BTreeSet<usize>,
    lines: &[String],
    all_tags: &[String],
) -> String {
    let mut msg = failures.join("\n");
    msg.push_str(&format!(
        "\nfile='{raw_path}' current file_tag=#{cur_file_tag}"
    ));
    if !lines.is_empty() && !failing_lines.is_empty() {
        let mut ctx_lines: BTreeSet<usize> = BTreeSet::new();
        for &ln in failing_lines {
            let ctx_start = ln.saturating_sub(2).clamp(1, lines.len());
            let ctx_end = ln.saturating_add(2).min(lines.len());
            for i in ctx_start..=ctx_end {
                ctx_lines.insert(i);
            }
        }
        msg.push_str("\nCurrent context:\n");
        let mut prev: Option<usize> = None;
        for i in ctx_lines {
            if let Some(p) = prev
                && i > p + 1
            {
                msg.push_str("  ...\n");
            }
            msg.push_str(&format!("  [{}#{}] {}\n", i, all_tags[i - 1], lines[i - 1]));
            prev = Some(i);
        }
    }
    msg
}

fn format_updated_anchors(
    updated_lines: &[String],
    updated_tags: &[String],
    edited_ranges: &[(usize, usize)],
    max_lines: usize,
) -> Option<String> {
    if updated_lines.is_empty() || edited_ranges.is_empty() {
        return None;
    }
    let total = updated_lines.len();
    let mut wanted: BTreeSet<usize> = BTreeSet::new();
    for &(s, e) in edited_ranges {
        let lo = s.saturating_sub(2).clamp(1, total);
        let hi = e.saturating_add(2).min(total);
        for i in lo..=hi {
            wanted.insert(i);
        }
    }
    if wanted.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut prev: Option<usize> = None;
    let total_wanted = wanted.len();
    for (emitted, i) in wanted.into_iter().enumerate() {
        if emitted >= max_lines {
            out.push_str(&format!(
                "... ({} more anchor line(s) omitted)\n",
                total_wanted - emitted
            ));
            break;
        }
        if let Some(p) = prev
            && i > p + 1
        {
            out.push_str("...\n");
        }
        out.push_str(&format!(
            "[{i}#{}] {}\n",
            updated_tags[i - 1],
            updated_lines[i - 1]
        ));
        prev = Some(i);
    }
    Some(out)
}

pub fn enforce_max_file_size(path: &Path) -> Result<()> {
    let len = fs::metadata(path)?.len();
    if len > MAX_TEXT_FILE_BYTES {
        return Err(ArahError::Security(format!(
            "refusing to read oversized file '{}' ({len} bytes > {MAX_TEXT_FILE_BYTES} byte limit)",
            path.display()
        )));
    }
    Ok(())
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

/// Blocks special files (FIFO, devices, sockets) before reading (from `oh-my-pi/crates/edit`).
pub fn reject_special_file(path: &Path) -> Result<()> {
    let meta = fs::metadata(path)?;
    if let Some(kind) = special_file_kind(meta.file_type()) {
        return Err(ArahError::Security(format!(
            "refusing to read special file ({kind}): '{}'",
            path.display()
        )));
    }
    Ok(())
}

fn special_file_kind(file_type: FileType) -> Option<&'static str> {
    if file_type.is_file() || file_type.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if file_type.is_char_device() {
            return Some("character device");
        }
        if file_type.is_block_device() {
            return Some("block device");
        }
        if file_type.is_fifo() {
            return Some("FIFO");
        }
        if file_type.is_socket() {
            return Some("socket");
        }
    }
    Some("special file")
}

fn normalize_text(raw: &str) -> (&'static str, LineEnding, String) {
    let (bom, rest) = if let Some(stripped) = raw.strip_prefix('\u{feff}') {
        ("\u{feff}", stripped)
    } else {
        ("", raw)
    };
    let ending = if rest.contains("\r\n") {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    };
    let lf = rest.replace("\r\n", "\n");
    (bom, ending, lf)
}

fn split_logical_lines(lf_text: &str) -> Vec<String> {
    if lf_text.is_empty() {
        return Vec::new();
    }
    let stripped = lf_text.strip_suffix('\n').unwrap_or(lf_text);
    stripped.split('\n').map(ToString::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn partial_read_does_not_mint_file_tag_and_malformed_tags_fail_closed() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("sample.txt");
        let content = "line 1\nline 2\nline 3\nline 4\nline 5\n";
        fs::write(&file_path, content).unwrap();

        let mut ed = HashlineEditor::new(tmp.path()).unwrap();
        // Partial slice read MUST NOT mint a whole-file tag
        let _ = ed.read_tagged("sample.txt", Some(1), Some(2)).unwrap();
        assert!(ed.seen_file_tag("sample.txt").is_none());

        // Attempting to edit unseen line 5 using a computed file_tag must fail closed
        let actual_ft = compute_file_tag(content);
        let bypass_err = ed
            .apply_edits_with_file_tag(
                "sample.txt",
                &[HashlineEditOp {
                    start_line: 5,
                    start_tag: String::new(),
                    end_line: None,
                    end_tag: None,
                    new_lines: vec!["tampered".into()],
                }],
                Some(&actual_ft),
                true,
            )
            .unwrap_err()
            .to_string();
        assert!(bypass_err.contains("missing start_tag"));

        // Malformed non-empty start_tag / end_tag normalizing to "" must error explicitly
        let bad_start = ed
            .apply_edits_with_file_tag(
                "sample.txt",
                &[HashlineEditOp {
                    start_line: 1,
                    start_tag: "1#".into(),
                    end_line: None,
                    end_tag: None,
                    new_lines: vec!["x".into()],
                }],
                None,
                true,
            )
            .unwrap_err()
            .to_string();
        assert!(bad_start.contains("malformed start_tag"));

        let t1 = compute_line_tag("line 1");
        let bad_end = ed
            .apply_edits_with_file_tag(
                "sample.txt",
                &[HashlineEditOp {
                    start_line: 1,
                    start_tag: t1,
                    end_line: Some(2),
                    end_tag: Some("#".into()),
                    new_lines: vec!["x".into()],
                }],
                None,
                true,
            )
            .unwrap_err()
            .to_string();
        assert!(bad_end.contains("malformed end_tag"));

        // Full read DOES mint whole-file tag
        let _ = ed.read_tagged("sample.txt", None, None).unwrap();
        assert_eq!(
            ed.seen_file_tag("sample.txt").as_deref(),
            Some(actual_ft.as_str())
        );
    }

    #[test]
    fn partial_read_edit_does_not_mint_file_tag_or_expose_unread_lines() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("partial.txt");
        fs::write(&file_path, "line 1\nline 2\nline 3\nline 4\nline 5\n").unwrap();

        let mut ed = HashlineEditor::new(tmp.path()).unwrap();
        // Read ONLY lines 1..=2; lines 3..=5 remain unread.
        let _ = ed.read_tagged("partial.txt", Some(1), Some(2)).unwrap();
        assert!(ed.seen_file_tag("partial.txt").is_none());

        // Expand line 1 into 3 lines (+2 delta), shifting previously-seen line 2 -> line 4.
        let t1 = compute_line_tag("line 1");
        let out = ed
            .apply_edits_with_file_tag(
                "partial.txt",
                &[HashlineEditOp {
                    start_line: 1,
                    start_tag: t1,
                    end_line: None,
                    end_tag: None,
                    new_lines: vec!["a".into(), "b".into(), "c".into()],
                }],
                None,
                true,
            )
            .unwrap();
        assert!(
            out.file_tag.is_empty(),
            "partial-read edit must not mint a whole-file file_tag"
        );
        assert!(
            ed.seen_file_tag("partial.txt").is_none(),
            "partial-read edit must keep seen_file_tags empty"
        );

        // Unread line 5 (originally line 3) MUST STILL fail enforce_seen_lines even with its real tag!
        let t_unread = compute_line_tag("line 3");
        let unread_err = ed
            .apply_edits_with_file_tag(
                "partial.txt",
                &[HashlineEditOp {
                    start_line: 5,
                    start_tag: t_unread,
                    end_line: None,
                    end_tag: None,
                    new_lines: vec!["hijacked".into()],
                }],
                None,
                true,
            )
            .unwrap_err()
            .to_string();
        assert!(unread_err.contains("enforce_seen_lines violation"));

        // Unread line 5 MUST ALSO fail even if caller computes disk file_tag externally!
        let disk_ft = compute_file_tag(&fs::read_to_string(&file_path).unwrap());
        let ft_err = ed
            .apply_edits_with_file_tag(
                "partial.txt",
                &[HashlineEditOp {
                    start_line: 5,
                    start_tag: String::new(),
                    end_line: None,
                    end_tag: None,
                    new_lines: vec!["hijacked".into()],
                }],
                Some(&disk_ft),
                true,
            )
            .unwrap_err()
            .to_string();
        assert!(ft_err.contains("missing start_tag"));

        // Shifted previously-seen line 4 (`line 2`) and newly written line 2 (`b`) ARE still editable!
        let t_b = compute_line_tag("b");
        let t_l2 = compute_line_tag("line 2");
        let out2 = ed
            .apply_edits_with_file_tag(
                "partial.txt",
                &[
                    HashlineEditOp {
                        start_line: 2,
                        start_tag: t_b,
                        end_line: None,
                        end_tag: None,
                        new_lines: vec!["b_edited".into()],
                    },
                    HashlineEditOp {
                        start_line: 4,
                        start_tag: t_l2,
                        end_line: None,
                        end_tag: None,
                        new_lines: vec![],
                    },
                ],
                None,
                true,
            )
            .unwrap();
        assert!(out2.file_tag.is_empty());
        // Deleting shifted line 4 (`line 2`) moved unread `line 3` into line 4; it MUST remain unseen!
        let del_unread_err = ed
            .apply_edits_with_file_tag(
                "partial.txt",
                &[HashlineEditOp {
                    start_line: 4,
                    start_tag: compute_line_tag("line 3"),
                    end_line: None,
                    end_tag: None,
                    new_lines: vec!["still blocked".into()],
                }],
                None,
                true,
            )
            .unwrap_err()
            .to_string();
        assert!(del_unread_err.contains("enforce_seen_lines violation"));
    }
}
