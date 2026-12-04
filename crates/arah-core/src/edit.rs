//! Stale-anchor-proof Hashline editor inspired by `oh-my-pi/crates/edit`:
//! - Rejects special files (FIFO, char/block devices, sockets) before reading
//! - Enforces workspace root containment (blocking `..` and symlink escapes)
//! - Preserves UTF-8 BOM and CRLF/LF line endings
//! - 4-hex BLAKE2s `[N#TAG]` anchors + `enforce_seen_lines` + overlap rejection
//! - Atomic same-directory temp-write + rename + unified diff via `similar`

use std::collections::HashMap;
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
    /// Expected 4-hex tag for `start_line`.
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

/// Workspace-scoped Hashline editor tracking every line seen by the agent.
#[derive(Debug)]
pub struct HashlineEditor {
    workspace_root: PathBuf,
    seen_lines: HashMap<PathBuf, HashMap<usize, String>>,
}

impl HashlineEditor {
    pub fn new(workspace_root: impl AsRef<Path>) -> Result<Self> {
        let canon = fs::canonicalize(workspace_root.as_ref())
            .unwrap_or_else(|_| workspace_root.as_ref().to_path_buf());
        Ok(Self {
            workspace_root: canon,
            seen_lines: HashMap::new(),
        })
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Records a line+tag already observed via `grep_search` so subsequent `hashline_edit` calls
    /// succeed in 1 turn without forcing a redundant `hashline_read` round-trip.
    pub fn record_seen_line(&mut self, raw_path: &str, line: usize, tag: &str) -> Result<()> {
        let resolved = self.resolve_safe_path(raw_path, true)?;
        self.seen_lines
            .entry(resolved)
            .or_default()
            .insert(line, tag.to_string());
        Ok(())
    }

    /// Resolves `raw_path` under `workspace_root`, rejecting `..` or symlink escapes outside root.
    pub fn resolve_safe_path(&self, raw_path: &str, must_exist: bool) -> Result<PathBuf> {
        let p = Path::new(raw_path);
        let candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.workspace_root.join(p)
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

        if !resolved.starts_with(&self.workspace_root) {
            return Err(ArahError::Security(format!(
                "path escape denied: '{raw_path}' resolves outside workspace root '{}'",
                self.workspace_root.display()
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
        if edits.is_empty() {
            return Err(ArahError::Edit("edits list cannot be empty".into()));
        }
        let canon = self.resolve_safe_path(raw_path, true)?;
        reject_special_file(&canon)?;
        enforce_max_file_size(&canon)?;
        let raw = fs::read_to_string(&canon)?;
        let (bom, ending, lf_text) = normalize_text(&raw);
        let had_trailing_nl = lf_text.ends_with('\n');
        let lines = split_logical_lines(&lf_text);

        // 1. Validate ranges, tags (with unambiguous shifted-anchor auto-recovery), and enforce_seen_lines
        let mut spans: Vec<(usize, usize, &HashlineEditOp)> = Vec::with_capacity(edits.len());
        let mut relocated_anchors: Vec<String> = Vec::new();
        let seen_map = self.seen_lines.get(&canon);
        let all_tags: Vec<String> = lines.iter().map(|l| compute_line_tag(l)).collect();

        for op in edits {
            let orig_s = op.start_line;
            let orig_e = op.end_line.unwrap_or(orig_s);
            if orig_s < 1 || orig_e < orig_s {
                return Err(ArahError::Edit(format!(
                    "invalid line span {orig_s}..={orig_e} for file with {} lines",
                    lines.len()
                )));
            }

            let mut s = orig_s;
            let mut e = orig_e;
            let span_len = orig_e - orig_s;

            // Check start anchor; if shifted (and file was previously seen), attempt unambiguous relocation
            let start_matches = s <= lines.len() && all_tags[s - 1] == op.start_tag;
            if !start_matches {
                let matching_lines: Vec<usize> = all_tags
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, t)| {
                        if t == &op.start_tag {
                            Some(idx + 1)
                        } else {
                            None
                        }
                    })
                    .collect();
                let can_relocate = matching_lines.len() == 1
                    && (!enforce_seen_lines
                        || seen_map.is_some_and(|m| m.get(&orig_s) == Some(&op.start_tag)));
                let relocated_s = if can_relocate {
                    let cand_s = matching_lines[0];
                    let cand_e = cand_s + span_len;
                    let end_ok = cand_e <= lines.len()
                        && op
                            .end_tag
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
                    return Err(ArahError::Edit(format_anchor_mismatch(
                        raw_path,
                        orig_s,
                        &op.start_tag,
                        &lines,
                        &all_tags,
                        &matching_lines,
                    )));
                }
            }

            if e > lines.len() {
                return Err(ArahError::Edit(format!(
                    "invalid line span {s}..={e} for file with {} lines",
                    lines.len()
                )));
            }
            if let Some(et) = &op.end_tag {
                let actual_end_tag = &all_tags[e - 1];
                if actual_end_tag != et {
                    let matching_end: Vec<usize> = all_tags
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, t)| if t == et { Some(idx + 1) } else { None })
                        .collect();
                    return Err(ArahError::Edit(format_anchor_mismatch(
                        raw_path,
                        e,
                        et,
                        &lines,
                        &all_tags,
                        &matching_end,
                    )));
                }
            }
            if enforce_seen_lines {
                let seen_start = seen_map.and_then(|m| m.get(&orig_s));
                if seen_start != Some(&op.start_tag) {
                    return Err(ArahError::Edit(format!(
                        "enforce_seen_lines violation: line {orig_s} of '{raw_path}' was not read with matching tag before editing"
                    )));
                }
                if orig_e != orig_s {
                    let expected_end = op
                        .end_tag
                        .as_deref()
                        .unwrap_or_else(|| all_tags[e - 1].as_str());
                    if seen_map.and_then(|m| m.get(&orig_e)).map(String::as_str)
                        != Some(expected_end)
                    {
                        return Err(ArahError::Edit(format!(
                            "enforce_seen_lines violation: end line {orig_e} of '{raw_path}' was not read with matching tag before editing"
                        )));
                    }
                }
            }
            spans.push((s, e, op));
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

        // 3. Normalize accidentally copied `[N#TAG] ` or uniform `+` diff prefixes & apply in reverse
        let mut updated = lines.clone();
        let mut normalized_prefixes = 0usize;
        for (s, e, op) in spans.into_iter().rev() {
            let (clean_lines, stripped) = normalize_copied_prefixes(&op.new_lines);
            normalized_prefixes += stripped;
            updated.splice((s - 1)..e, clean_lines);
        }

        let mut after_lf = updated.join("\n");
        if had_trailing_nl && !updated.is_empty() {
            after_lf.push('\n');
        }
        let diff = TextDiff::from_lines(&lf_text, &after_lf)
            .unified_diff()
            .header(&format!("a/{raw_path}"), &format!("b/{raw_path}"))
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

        // Refresh seen lines map for the updated file
        let mut new_seen = HashMap::new();
        for (idx, line) in updated.iter().enumerate() {
            new_seen.insert(idx + 1, compute_line_tag(line));
        }
        self.seen_lines.insert(canon, new_seen);

        Ok(HashlineEditOutcome {
            path: raw_path.to_string(),
            lines_before: lines.len(),
            lines_after: updated.len(),
            diff,
            relocated_anchors,
            normalized_prefixes,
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
        let p = Path::new(raw_path);
        let candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.workspace_root.join(p)
        };
        // 1. Lexically normalize BEFORE touching the filesystem so `nonexistent/../../outside`
        //    can NEVER create directories outside `workspace_root`!
        let lexical = lexical_normalize(&candidate);
        if !lexical.starts_with(&self.workspace_root) {
            return Err(ArahError::Security(format!(
                "path escape denied: '{raw_path}' lexically resolves outside workspace root '{}'",
                self.workspace_root.display()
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
            // Walk every existing prefix component to ensure no symlink ancestor escapes workspace_root
            let mut ancestor = parent;
            while !ancestor.exists() {
                ancestor = ancestor.parent().ok_or_else(|| {
                    ArahError::Security(format!("cannot verify parent root for '{raw_path}'"))
                })?;
            }
            let canon_anc = fs::canonicalize(ancestor)?;
            if !canon_anc.starts_with(&self.workspace_root) {
                return Err(ArahError::Security(format!(
                    "path escape denied: '{raw_path}' resolves outside workspace root '{}'",
                    self.workspace_root.display()
                )));
            }
            fs::create_dir_all(parent)?;
        }
        let target = self.resolve_safe_path(lexical.to_str().unwrap_or(raw_path), false)?;
        let (before_text, orig_perms) = if target.exists() {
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
        let mut new_seen = HashMap::new();
        for (idx, line) in after_lines.iter().enumerate() {
            new_seen.insert(idx + 1, compute_line_tag(line));
        }
        self.seen_lines.insert(canon, new_seen);

        let diff = TextDiff::from_lines(&before_lf, &after_lf)
            .unified_diff()
            .header(&format!("a/{raw_path}"), &format!("b/{raw_path}"))
            .to_string();

        Ok(HashlineEditOutcome {
            path: raw_path.to_string(),
            lines_before,
            lines_after: after_lines.len(),
            diff,
            relocated_anchors: Vec::new(),
            normalized_prefixes: 0,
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

fn format_anchor_mismatch(
    raw_path: &str,
    lineno: usize,
    expected_tag: &str,
    lines: &[String],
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
    if !lines.is_empty() {
        let ctx_start = lineno.saturating_sub(2).max(1).min(lines.len());
        let ctx_end = (lineno + 2).min(lines.len());
        msg.push_str("\nCurrent context:\n");
        for i in ctx_start..=ctx_end {
            msg.push_str(&format!("  [{}#{}] {}\n", i, all_tags[i - 1], lines[i - 1]));
        }
    }
    msg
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
