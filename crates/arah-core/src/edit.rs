//! Stale-anchor-proof Hashline editor inspired by `oh-my-pi/crates/edit`:
//! - Rejects special files (FIFO, char/block devices, sockets) before reading
//! - Enforces workspace root containment (blocking `..` and symlink escapes)
//! - Preserves UTF-8 BOM and CRLF/LF line endings
//! - 4-hex BLAKE2s `[N#TAG]` anchors + `enforce_seen_lines` + overlap rejection
//! - Atomic same-directory temp-write + rename + unified diff via `similar`

use std::collections::HashMap;
use std::fs::{self, FileType};
use std::path::{Path, PathBuf};

use blake2::{Blake2s256, Digest};
use serde::{Deserialize, Serialize};
use similar::TextDiff;
use uuid::Uuid;

use arah_types::{ArahError, Result};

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
        let raw = fs::read_to_string(&canon)?;
        let (bom, ending, lf_text) = normalize_text(&raw);
        let had_trailing_nl = lf_text.ends_with('\n');
        let lines = split_logical_lines(&lf_text);

        // 1. Validate ranges, tags, and enforce_seen_lines
        let mut spans: Vec<(usize, usize, &HashlineEditOp)> = Vec::with_capacity(edits.len());
        let seen_map = self.seen_lines.get(&canon);

        for op in edits {
            let s = op.start_line;
            let e = op.end_line.unwrap_or(s);
            if s < 1 || e < s || e > lines.len() {
                return Err(ArahError::Edit(format!(
                    "invalid line span {s}..={e} for file with {} lines",
                    lines.len()
                )));
            }
            let actual_start_tag = compute_line_tag(&lines[s - 1]);
            if actual_start_tag != op.start_tag {
                return Err(ArahError::Edit(format!(
                    "stale anchor at line {s}: expected tag #{}, actual #{actual_start_tag}",
                    op.start_tag
                )));
            }
            if let Some(et) = &op.end_tag {
                let actual_end_tag = compute_line_tag(&lines[e - 1]);
                if actual_end_tag != *et {
                    return Err(ArahError::Edit(format!(
                        "stale end anchor at line {e}: expected tag #{et}, actual #{actual_end_tag}"
                    )));
                }
            }
            if enforce_seen_lines {
                let seen_start = seen_map.and_then(|m| m.get(&s));
                if seen_start != Some(&actual_start_tag) {
                    return Err(ArahError::Edit(format!(
                        "enforce_seen_lines violation: line {s} of '{raw_path}' was not read with matching tag before editing"
                    )));
                }
                if e != s {
                    let actual_end_tag = compute_line_tag(&lines[e - 1]);
                    if seen_map.and_then(|m| m.get(&e)) != Some(&actual_end_tag) {
                        return Err(ArahError::Edit(format!(
                            "enforce_seen_lines violation: end line {e} of '{raw_path}' was not read with matching tag before editing"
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

        // 3. Apply in reverse order so earlier indices stay valid
        let mut updated = lines.clone();
        for (s, e, op) in spans.into_iter().rev() {
            updated.splice((s - 1)..e, op.new_lines.clone());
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
        let tmp_path = parent.join(format!(".arah_edit_{}.tmp", Uuid::new_v4().simple()));
        fs::write(&tmp_path, out_bytes.as_bytes())?;
        fs::rename(&tmp_path, &canon)?;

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
        })
    }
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
