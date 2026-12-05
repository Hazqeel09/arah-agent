//! Git worktree isolation and stashless verified merge engine for `arah-agent` swarms.
//!
//! Synthesizes battle-tested multi-agent workspace invariants:
//! - Scrubbed, non-interactive `git` execution via `tokio::task::spawn_blocking`
//! - Zero-mutation `baseWip` snapshot using a temporary `GIT_INDEX_FILE` (never mutates the
//!   user's real `.git/index` or working tree)
//! - Boot-stable PID + Linux `/proc/<pid>/stat` field-22 `starttime` worktree ownership markers
//!   stored outside the worktree checkout so `git status` inside the worktree stays clean
//! - Serialized `SharedCheckoutGuard` stashless patch merge with pre-flight conflict detection
//!   and automatic `arah-swarm/rescue/<swarm_id>/<worker_name>` rescue branch preservation
//! - Symlink-aware and traversal-safe `canonicalize_within_root` path confinement

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arah_tape::sha256_hex;
use arah_types::{ArahError, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use uuid::Uuid;

/// Maximum number of bytes retained in [`WorktreeDiffSummary::unified_diff`].
/// `diff_sha256` is always computed over the complete, untruncated binary-safe diff bytes
/// (`git diff --binary --no-renames`).
pub const MAX_UNIFIED_DIFF_BYTES: usize = 256 * 1024;

const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_SYMLINK_DEPTH: usize = 40;
const SWARM_GIT_AUTHOR_NAME: &str = "arah-swarm";
const SWARM_GIT_AUTHOR_EMAIL: &str = "arah-swarm@localhost";

const ARAH_AGENT_EXCLUDE_PATHSPECS: &[&str] = &[
    ":!.arah-agent",
    ":!.arah-agent/**",
    ":(exclude,glob)**/.arah-agent",
    ":(exclude,glob)**/.arah-agent/**",
];

const SCRUBBED_GIT_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationMode {
    GitWorktree,
    SharedWorkspaceWithLeases,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseSnapshot {
    pub repo_root: PathBuf,
    pub head_sha: String,
    pub wip_commit_sha: String,
    pub had_dirty_changes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeOwnerMarker {
    pub swarm_id: String,
    pub worker_name: String,
    pub pid: u32,
    pub process_start_ticks: Option<u64>,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeHandle {
    pub swarm_id: String,
    pub worker_name: String,
    pub isolation: IsolationMode,
    pub root_dir: PathBuf,
    pub branch_name: Option<String>,
    pub base_sha: Option<String>,
}

impl WorktreeHandle {
    /// Returns the git worktree checkout root directory for this handle.
    ///
    /// When the workspace is a subdirectory of a git repository, `root_dir` points to
    /// `<worktree>/<subdir>` so worker file tools match the user's subdirectory workspace,
    /// while git operations and worktree cleanup run at the enclosing `<worktree>` root.
    pub fn git_root(&self) -> PathBuf {
        if self.isolation != IsolationMode::GitWorktree {
            return self.root_dir.clone();
        }
        // Match `<ws>/.arah-agent/swarm/<swarm_id>/worktrees/<worker>` structurally even if
        // the worktree directory has already been deleted, so cleanup never escapes to `repo_root`.
        for anc in self.root_dir.ancestors() {
            if let Some(worktrees_dir) = anc.parent()
                && worktrees_dir.file_name() == Some(OsStr::new("worktrees"))
                && let Some(swarm_id_dir) = worktrees_dir.parent()
                && swarm_id_dir.file_name() == Some(OsStr::new(self.swarm_id.as_str()))
                && let Some(swarm_dir) = swarm_id_dir.parent()
                && swarm_dir.file_name() == Some(OsStr::new("swarm"))
                && let Some(arah_dir) = swarm_dir.parent()
                && arah_dir.file_name() == Some(OsStr::new(".arah-agent"))
            {
                return anc.to_path_buf();
            }
        }
        // Fallback for custom worktree locations: nearest ancestor with a worktree `.git` file,
        // never crossing `.arah-agent`.
        for anc in self.root_dir.ancestors() {
            if anc.file_name() == Some(OsStr::new(".arah-agent")) {
                break;
            }
            if anc.join(".git").is_file() {
                return anc.to_path_buf();
            }
        }
        self.root_dir.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeDiffSummary {
    pub base_sha: String,
    pub worker_sha: String,
    pub files_changed: Vec<String>,
    pub insertions: usize,
    pub deletions: usize,
    pub unified_diff: String,
    pub diff_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum MergeOutcome {
    Merged {
        merged_sha: String,
        files_changed: Vec<String>,
        insertions: usize,
        deletions: usize,
    },
    NoChanges,
    Conflict {
        conflicting_files: Vec<String>,
        rescue_branch: String,
        message: String,
    },
}

/// Builds a scrubbed, non-interactive `git` command rooted at `cwd`.
/// Removes inherited git repository override env vars and disables prompts/askpass.
pub fn scrubbed_git_command(cwd: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd);
    for key in SCRUBBED_GIT_ENV_VARS {
        cmd.env_remove(key);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "/bin/false")
        .env("SSH_ASKPASS", "/bin/false")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C");
    cmd
}

/// Reads Linux `/proc/<pid>/stat` field 22 (`starttime` in clock ticks since boot).
/// Returns `None` on non-Linux targets or if the process does not exist.
pub fn process_start_ticks(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{pid}/stat");
        let content = std::fs::read_to_string(stat_path).ok()?;
        let rparen = content.rfind(')')?;
        let after_comm = content.get(rparen + 1..)?;
        // Field 3 (`state`) is index 0 after the closing `)` of field 2 `(comm)`.
        // Field 22 (`starttime`) is therefore index 22 - 3 = 19.
        after_comm
            .split_ascii_whitespace()
            .nth(19)?
            .parse::<u64>()
            .ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// Returns whether the process recorded in `marker` is still alive, distinguishing
/// dead PIDs from PID reuse on Linux via `/proc/<pid>/stat` field-22 `starttime`.
pub fn is_owner_process_alive(marker: &WorktreeOwnerMarker) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Some(live_ticks) = process_start_ticks(marker.pid) else {
            return false;
        };
        match marker.process_start_ticks {
            Some(saved_ticks) => live_ticks == saved_ticks,
            None => true,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Conservatively assume alive on platforms without `/proc` start-time inspection.
        let _ = marker;
        true
    }
}

/// Captures a zero-mutation `baseWip` snapshot commit of `workspace` using a temporary
/// `GIT_INDEX_FILE` so the user's real `.git/index` and working tree are never touched.
///
/// Returns `Ok(None)` when `workspace` is not inside a git work tree or has an unborn `HEAD`,
/// allowing the caller to fall back to [`IsolationMode::SharedWorkspaceWithLeases`].
pub async fn capture_base_wip_snapshot(workspace: &Path) -> Result<Option<BaseSnapshot>> {
    let ws = workspace.to_path_buf();
    tokio::task::spawn_blocking(move || capture_base_wip_snapshot_blocking(&ws))
        .await
        .map_err(|e| ArahError::Runtime(format!("baseWip snapshot task join failed: {e}")))?
}

fn capture_base_wip_snapshot_blocking(workspace: &Path) -> Result<Option<BaseSnapshot>> {
    if !workspace.exists() {
        return Ok(None);
    }

    let inside = run_git_blocking(
        workspace,
        &["rev-parse", "--is-inside-work-tree"],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    if !inside.success || inside.stdout_trimmed() != "true" {
        return Ok(None);
    }

    let top = run_git_blocking(
        workspace,
        &["rev-parse", "--show-toplevel"],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    if !top.success {
        return Ok(None);
    }
    let repo_root = PathBuf::from(top.stdout_trimmed());

    let head = run_git_blocking(
        &repo_root,
        &["rev-parse", "--verify", "HEAD"],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    if !head.success {
        // Unborn HEAD (repository has no commits yet) -> fall back to shared workspace + leases.
        return Ok(None);
    }
    let head_sha = head.stdout_trimmed();

    let mut status_args = vec![
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
        "--",
        ".",
    ];
    status_args.extend_from_slice(ARAH_AGENT_EXCLUDE_PATHSPECS);
    let status = run_git_blocking(&repo_root, &status_args, &[], None, DEFAULT_GIT_TIMEOUT)?;
    ensure_git_ok(&status, "git status")?;

    let status_stdout = status.stdout_str();
    let has_dirty = status_stdout.lines().any(|line| {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return false;
        }
        let path_part = line.get(3..).unwrap_or("").trim();
        !is_arah_agent_path(path_part)
    });

    if !has_dirty {
        return Ok(Some(BaseSnapshot {
            repo_root,
            head_sha: head_sha.clone(),
            wip_commit_sha: head_sha,
            had_dirty_changes: false,
        }));
    }

    // Build snapshot in a private temp index file; RAII guard always removes it on drop.
    let tmp_index_path = std::env::temp_dir().join(format!(
        "arah-swarm-basewip-{}-{}.idx",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let _index_guard = TempIndexGuard::new(tmp_index_path.clone());
    let tmp_index_os = tmp_index_path.as_os_str().to_os_string();
    let idx_env = vec![(OsString::from("GIT_INDEX_FILE"), tmp_index_os.clone())];

    let read_tree = run_git_blocking(
        &repo_root,
        &["read-tree", "HEAD"],
        &idx_env,
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&read_tree, "git read-tree HEAD (temp index)")?;

    let mut add_args = vec!["add", "-A", "--", "."];
    add_args.extend_from_slice(ARAH_AGENT_EXCLUDE_PATHSPECS);
    let add_all = run_git_blocking(&repo_root, &add_args, &idx_env, None, DEFAULT_GIT_TIMEOUT)?;
    ensure_git_ok(&add_all, "git add -A (temp index)")?;

    let write_tree = run_git_blocking(
        &repo_root,
        &["write-tree"],
        &idx_env,
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&write_tree, "git write-tree (temp index)")?;
    let tree_sha = write_tree.stdout_trimmed();

    let head_tree = run_git_blocking(
        &repo_root,
        &["rev-parse", "HEAD^{tree}"],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    if head_tree.success && head_tree.stdout_trimmed() == tree_sha {
        return Ok(Some(BaseSnapshot {
            repo_root,
            head_sha: head_sha.clone(),
            wip_commit_sha: head_sha,
            had_dirty_changes: false,
        }));
    }

    let commit_env = deterministic_author_env();
    let commit_tree = run_git_blocking(
        &repo_root,
        &[
            "commit-tree",
            &tree_sha,
            "-p",
            &head_sha,
            "-m",
            "arah-swarm baseWip snapshot",
        ],
        &commit_env,
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&commit_tree, "git commit-tree baseWip")?;
    let wip_commit_sha = commit_tree.stdout_trimmed();

    Ok(Some(BaseSnapshot {
        repo_root,
        head_sha,
        wip_commit_sha,
        had_dirty_changes: true,
    }))
}

/// Manages per-worker git worktrees, diff checkpoints, serialized stashless merges, and
/// crash-recovery sweeps for a workspace.
#[derive(Debug, Clone)]
pub struct SwarmWorktreeManager {
    workspace_root: PathBuf,
    shared_checkout_guard: Arc<Mutex<()>>,
    worktree_locks: Arc<std::sync::Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>>,
}

impl SwarmWorktreeManager {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            shared_checkout_guard: Arc::new(Mutex::new(())),
            worktree_locks: Arc::new(std::sync::Mutex::new(BTreeMap::new())),
        }
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn shared_checkout_guard(&self) -> &Arc<Mutex<()>> {
        &self.shared_checkout_guard
    }

    fn worktree_lock_for_path(&self, path: &Path) -> (PathBuf, Arc<Mutex<()>>) {
        let key = normalize_lock_key(path);
        let mut map = self
            .worktree_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let lock = map
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        (key, lock)
    }

    pub async fn capture_base_wip_snapshot(&self) -> Result<Option<BaseSnapshot>> {
        capture_base_wip_snapshot(&self.workspace_root).await
    }

    /// Provisions an isolated git worktree for `worker_name` inside `swarm_id`, or falls back
    /// to [`IsolationMode::SharedWorkspaceWithLeases`] when `base` is `None`.
    pub async fn provision_worktree(
        &self,
        swarm_id: &str,
        worker_name: &str,
        base: Option<&BaseSnapshot>,
    ) -> Result<WorktreeHandle> {
        let sid = sanitize_identifier("swarm_id", swarm_id)?.to_string();
        let worker = sanitize_identifier("worker_name", worker_name)?.to_string();

        let Some(snap) = base.cloned() else {
            return Ok(WorktreeHandle {
                swarm_id: sid,
                worker_name: worker,
                isolation: IsolationMode::SharedWorkspaceWithLeases,
                root_dir: self.workspace_root.clone(),
                branch_name: None,
                base_sha: None,
            });
        };

        let _guard = self.shared_checkout_guard.lock().await;
        let ws = self.workspace_root.clone();
        let wt_path = ws
            .join(".arah-agent")
            .join("swarm")
            .join(&sid)
            .join("worktrees")
            .join(&worker);
        let (_lock_key, wt_lock) = self.worktree_lock_for_path(&wt_path);
        let _wt_guard = wt_lock.lock().await;
        tokio::task::spawn_blocking(move || provision_worktree_blocking(&ws, &sid, &worker, &snap))
            .await
            .map_err(|e| ArahError::Runtime(format!("provision_worktree task join failed: {e}")))?
    }

    /// Stages and checkpoints worker changes inside a git worktree and computes the diff
    /// summary and full SHA-256 digest relative to `handle.base_sha`.
    pub async fn compute_worktree_diff(
        &self,
        handle: &WorktreeHandle,
    ) -> Result<WorktreeDiffSummary> {
        if handle.isolation != IsolationMode::GitWorktree {
            return Err(ArahError::Orchestration(
                "compute_worktree_diff requires GitWorktree isolation mode".into(),
            ));
        }
        let (_lock_key, wt_lock) = self.worktree_lock_for_path(&handle.git_root());
        let _wt_guard = wt_lock.lock().await;
        let handle_cloned = handle.clone();
        tokio::task::spawn_blocking(move || compute_worktree_diff_blocking(&handle_cloned))
            .await
            .map_err(|e| {
                ArahError::Runtime(format!("compute_worktree_diff task join failed: {e}"))
            })?
    }

    /// Serializes against `shared_checkout_guard` and applies a verified worker's worktree
    /// delta onto the main checkout without ever invoking `git stash`.
    ///
    /// If the main repository is mid-merge/rebase/cherry-pick, if any changed file has staged
    /// index changes or diverged concurrently in main since `base_sha`, or if `git apply --check`
    /// fails, main is left completely untouched and the worker's commit is preserved on
    /// `arah-swarm/rescue/<swarm_id>/<worker_name>`.
    pub async fn merge_worker_into_main(&self, handle: &WorktreeHandle) -> Result<MergeOutcome> {
        if handle.isolation != IsolationMode::GitWorktree {
            return Err(ArahError::Orchestration(
                "merge_worker_into_main requires GitWorktree isolation mode".into(),
            ));
        }
        let _guard = self.shared_checkout_guard.lock().await;
        let (_lock_key, wt_lock) = self.worktree_lock_for_path(&handle.git_root());
        let _wt_guard = wt_lock.lock().await;
        let ws = self.workspace_root.clone();
        let handle_cloned = handle.clone();
        tokio::task::spawn_blocking(move || merge_worker_into_main_blocking(&ws, &handle_cloned))
            .await
            .map_err(|e| {
                ArahError::Runtime(format!("merge_worker_into_main task join failed: {e}"))
            })?
    }

    /// Removes a worker's git worktree, prunes git metadata, deletes its temporary swarm
    /// branch (`arah-swarm/<swarm_id>/<worker_name>`), and removes its owner marker file.
    /// Never deletes `arah-swarm/rescue/*` branches.
    pub async fn cleanup_worktree(&self, handle: &WorktreeHandle) -> Result<()> {
        if handle.isolation != IsolationMode::GitWorktree {
            return Ok(());
        }
        let _guard = self.shared_checkout_guard.lock().await;
        let (lock_key, wt_lock) = self.worktree_lock_for_path(&handle.git_root());
        let _wt_guard = wt_lock.lock().await;
        let ws = self.workspace_root.clone();
        let handle_cloned = handle.clone();
        let res =
            tokio::task::spawn_blocking(move || cleanup_worktree_blocking(&ws, &handle_cloned))
                .await
                .map_err(|e| {
                    ArahError::Runtime(format!("cleanup_worktree task join failed: {e}"))
                })?;
        drop(_wt_guard);
        if let Ok(mut map) = self.worktree_locks.lock()
            && map.get(&lock_key).is_some_and(|existing| {
                Arc::ptr_eq(existing, &wt_lock) && Arc::strong_count(existing) == 2
            })
        {
            map.remove(&lock_key);
        }
        res
    }

    /// Scans `.arah-agent/swarm/<swarm_id>/owners/*.json` and cleans up worktrees whose owning
    /// process is no longer alive (checking both PID and Linux `/proc/<pid>/stat` start ticks).
    pub async fn sweep_stale_worktrees(&self, swarm_id: &str) -> Result<usize> {
        let sid = sanitize_identifier("swarm_id", swarm_id)?.to_string();
        let _guard = self.shared_checkout_guard.lock().await;
        let ws = self.workspace_root.clone();
        tokio::task::spawn_blocking(move || sweep_stale_worktrees_blocking(&ws, &sid))
            .await
            .map_err(|e| {
                ArahError::Runtime(format!("sweep_stale_worktrees task join failed: {e}"))
            })?
    }
}

fn provision_worktree_blocking(
    workspace_root: &Path,
    swarm_id: &str,
    worker_name: &str,
    snap: &BaseSnapshot,
) -> Result<WorktreeHandle> {
    let swarm_dir = workspace_root
        .join(".arah-agent")
        .join("swarm")
        .join(swarm_id);
    let worktrees_dir = swarm_dir.join("worktrees");
    let owners_dir = swarm_dir.join("owners");
    std::fs::create_dir_all(&worktrees_dir)?;
    std::fs::create_dir_all(&owners_dir)?;

    let wt_path = worktrees_dir.join(worker_name);
    let owner_path = owners_dir.join(format!("{worker_name}.json"));
    let branch_name = format!("arah-swarm/{swarm_id}/{worker_name}");

    // Write owner marker BEFORE materializing the worktree so crash recovery always sees it.
    let marker = WorktreeOwnerMarker {
        swarm_id: swarm_id.to_string(),
        worker_name: worker_name.to_string(),
        pid: std::process::id(),
        process_start_ticks: process_start_ticks(std::process::id()),
        created_at_ms: now_ms(),
    };
    let marker_json = serde_json::to_string_pretty(&marker)?;
    std::fs::write(&owner_path, marker_json)?;

    // Clean any leftover worktree directory at the same path from an interrupted run.
    if wt_path.exists() {
        let wt_str = path_to_str(&wt_path)?;
        let _ = run_git_blocking(
            &snap.repo_root,
            &["worktree", "remove", "--force", wt_str],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        );
        let _ = run_git_blocking(
            &snap.repo_root,
            &["worktree", "prune"],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        );
        if wt_path.exists() {
            let _ = std::fs::remove_dir_all(&wt_path);
        }
    }

    let wt_str = path_to_str(&wt_path)?;
    let add_out = run_git_blocking(
        &snap.repo_root,
        &[
            "worktree",
            "add",
            "-B",
            &branch_name,
            wt_str,
            &snap.wip_commit_sha,
        ],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    if !add_out.success {
        let _ = std::fs::remove_file(&owner_path);
        return Err(ArahError::Orchestration(format!(
            "git worktree add failed for worker '{worker_name}': {}",
            add_out.stderr_trimmed()
        )));
    }

    let root_dir = if let Some(rel_sub) = relative_subdir_in_repo(workspace_root, &snap.repo_root) {
        let scoped = wt_path.join(rel_sub);
        if !scoped.exists() {
            std::fs::create_dir_all(&scoped)?;
        }
        scoped
    } else {
        wt_path
    };

    Ok(WorktreeHandle {
        swarm_id: swarm_id.to_string(),
        worker_name: worker_name.to_string(),
        isolation: IsolationMode::GitWorktree,
        root_dir,
        branch_name: Some(branch_name),
        base_sha: Some(snap.wip_commit_sha.clone()),
    })
}

fn compute_worktree_diff_blocking(handle: &WorktreeHandle) -> Result<WorktreeDiffSummary> {
    let base_sha = handle
        .base_sha
        .as_deref()
        .ok_or_else(|| ArahError::Orchestration("worktree handle is missing base_sha".into()))?;
    let git_root = handle.git_root();

    let mut add_args = vec!["add", "-A", "--", "."];
    add_args.extend_from_slice(ARAH_AGENT_EXCLUDE_PATHSPECS);
    let add_out = run_git_blocking(&git_root, &add_args, &[], None, DEFAULT_GIT_TIMEOUT)?;
    ensure_git_ok(&add_out, "git add -A (worktree)")?;

    let cached_quiet = run_git_blocking(
        &git_root,
        &["diff", "--cached", "--quiet"],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    if !cached_quiet.success {
        let msg = format!("arah-swarm({}): checkpoint", handle.worker_name);
        let commit_env = deterministic_author_env();
        let commit_out = run_git_blocking(
            &git_root,
            &["commit", "--no-verify", "-m", &msg],
            &commit_env,
            None,
            DEFAULT_GIT_TIMEOUT,
        )?;
        ensure_git_ok(&commit_out, "git commit (worktree checkpoint)")?;
    }

    let rev = run_git_blocking(
        &git_root,
        &["rev-parse", "HEAD"],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&rev, "git rev-parse HEAD (worktree)")?;
    let worker_sha = rev.stdout_trimmed();

    if worker_sha == base_sha {
        return Ok(WorktreeDiffSummary {
            base_sha: base_sha.to_string(),
            worker_sha,
            files_changed: Vec::new(),
            insertions: 0,
            deletions: 0,
            unified_diff: String::new(),
            diff_sha256: sha256_hex(b""),
        });
    }

    let range = format!("{base_sha}..{worker_sha}");

    // Use `-z --no-renames` so file paths with spaces/special chars are never C-quoted.
    let names_out = run_git_blocking(
        &git_root,
        &["diff", "--name-only", "--no-renames", "-z", &range],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&names_out, "git diff --name-only")?;
    let files_changed: Vec<String> = names_out
        .stdout
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect();

    let numstat_out = run_git_blocking(
        &git_root,
        &["diff", "--numstat", "--no-renames", &range],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&numstat_out, "git diff --numstat")?;
    let mut insertions: usize = 0;
    let mut deletions: usize = 0;
    for line in numstat_out.stdout_str().lines() {
        let mut cols = line.split('\t');
        if let (Some(ins), Some(del), Some(_path)) = (cols.next(), cols.next(), cols.next()) {
            insertions = insertions.saturating_add(ins.trim().parse::<usize>().unwrap_or(0));
            deletions = deletions.saturating_add(del.trim().parse::<usize>().unwrap_or(0));
        }
    }

    // Compute tamper-evident `diff_sha256` over the full binary-safe patch so any 1-byte
    // mutation in a binary file changes the digest, while keeping `unified_diff` readable text.
    let binary_diff_out = run_git_blocking(
        &git_root,
        &["diff", "--binary", "--no-renames", &range],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&binary_diff_out, "git diff --binary")?;
    let diff_sha256 = sha256_hex(&binary_diff_out.stdout);

    let diff_out = run_git_blocking(
        &git_root,
        &["diff", "--no-renames", &range],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&diff_out, "git diff")?;
    let unified_diff = truncate_utf8_bytes(&diff_out.stdout, MAX_UNIFIED_DIFF_BYTES);

    Ok(WorktreeDiffSummary {
        base_sha: base_sha.to_string(),
        worker_sha,
        files_changed,
        insertions,
        deletions,
        unified_diff,
        diff_sha256,
    })
}

fn merge_worker_into_main_blocking(
    workspace_root: &Path,
    handle: &WorktreeHandle,
) -> Result<MergeOutcome> {
    let summary = compute_worktree_diff_blocking(handle)?;
    if summary.files_changed.is_empty() || summary.worker_sha == summary.base_sha {
        return Ok(MergeOutcome::NoChanges);
    }

    let git_root = handle.git_root();
    let repo_root = resolve_repo_root(workspace_root)?;
    let git_dir = resolve_git_dir(&repo_root)?;
    let rescue_branch = format!(
        "arah-swarm/rescue/{}/{}",
        handle.swarm_id, handle.worker_name
    );

    // 1. Refuse to apply if main repository has an in-progress merge, rebase, or cherry-pick.
    let in_progress_markers = [
        "MERGE_HEAD",
        "REBASE_HEAD",
        "CHERRY_PICK_HEAD",
        "rebase-merge",
        "rebase-apply",
    ];
    if let Some(marker) = in_progress_markers
        .iter()
        .find(|m| git_dir.join(m).exists())
    {
        create_rescue_branch(&repo_root, &rescue_branch, &summary.worker_sha)?;
        return Ok(MergeOutcome::Conflict {
            conflicting_files: summary.files_changed,
            rescue_branch,
            message: format!(
                "main repository has in-progress git operation ({marker}); preserved worker commit on rescue branch"
            ),
        });
    }

    // 2. Guard against silent staged-index desync: if any worker-modified file has staged
    // changes in main's index (`git diff --cached`), applying to the working tree would leave
    // the index stale relative to disk. Preserve the worker commit on the rescue branch instead.
    let mut staged_conflicts = Vec::new();
    for chunk in summary.files_changed.chunks(200) {
        let mut cached_args: Vec<&str> = vec![
            "--literal-pathspecs",
            "diff",
            "--cached",
            "--name-only",
            "--no-renames",
            "-z",
            "--",
        ];
        for rel in chunk {
            cached_args.push(rel.as_str());
        }
        let cached_out =
            run_git_blocking(&repo_root, &cached_args, &[], None, DEFAULT_GIT_TIMEOUT)?;
        ensure_git_ok(&cached_out, "git diff --cached --name-only")?;
        for slice in cached_out.stdout.split(|&b| b == 0) {
            if !slice.is_empty() {
                staged_conflicts.push(String::from_utf8_lossy(slice).into_owned());
            }
        }
    }
    if !staged_conflicts.is_empty() {
        create_rescue_branch(&repo_root, &rescue_branch, &summary.worker_sha)?;
        return Ok(MergeOutcome::Conflict {
            conflicting_files: staged_conflicts.clone(),
            rescue_branch,
            message: format!(
                "main repository has staged index changes that would desync from working tree for: {}",
                staged_conflicts.join(", ")
            ),
        });
    }

    // 3. Check whether ANY changed file diverged concurrently in main relative to `base_sha`.
    // Comparing via git's clean-filtered diff preserves user dirty files that existed at
    // snapshot time and respects `core.autocrlf` / `.gitattributes` filters while catching
    // concurrent edits on the same file.
    let mut conflicting_files = Vec::new();
    for rel in &summary.files_changed {
        if main_file_diverged_from_base(&repo_root, &summary.base_sha, rel)? {
            conflicting_files.push(rel.clone());
        }
    }
    if !conflicting_files.is_empty() {
        create_rescue_branch(&repo_root, &rescue_branch, &summary.worker_sha)?;
        return Ok(MergeOutcome::Conflict {
            conflicting_files: conflicting_files.clone(),
            rescue_branch,
            message: format!(
                "concurrent changes in main checkout would be clobbered for: {}",
                conflicting_files.join(", ")
            ),
        });
    }

    // 4. Generate binary-safe delta patch and preflight with `git apply --check` BEFORE touching main.
    let range = format!("{}..{}", summary.base_sha, summary.worker_sha);
    let patch_out = run_git_blocking(
        &git_root,
        &["diff", "--binary", "--no-renames", &range],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&patch_out, "git diff --binary")?;
    if patch_out.stdout.is_empty() {
        return Ok(MergeOutcome::NoChanges);
    }

    let check_out = run_git_blocking(
        &repo_root,
        &["apply", "--check", "--whitespace=nowarn"],
        &[],
        Some(&patch_out.stdout),
        DEFAULT_GIT_TIMEOUT,
    )?;
    if !check_out.success {
        create_rescue_branch(&repo_root, &rescue_branch, &summary.worker_sha)?;
        return Ok(MergeOutcome::Conflict {
            conflicting_files: summary.files_changed,
            rescue_branch,
            message: format!(
                "stashless git apply --check failed without mutating main: {}",
                check_out.stderr_trimmed()
            ),
        });
    }

    // 5. Clean preflight passed: apply patch onto main checkout without ever using `git stash`.
    let apply_out = run_git_blocking(
        &repo_root,
        &["apply", "--whitespace=nowarn"],
        &[],
        Some(&patch_out.stdout),
        DEFAULT_GIT_TIMEOUT,
    )?;
    if !apply_out.success {
        create_rescue_branch(&repo_root, &rescue_branch, &summary.worker_sha)?;
        return Ok(MergeOutcome::Conflict {
            conflicting_files: summary.files_changed,
            rescue_branch,
            message: format!("stashless git apply failed: {}", apply_out.stderr_trimmed()),
        });
    }

    Ok(MergeOutcome::Merged {
        merged_sha: summary.worker_sha,
        files_changed: summary.files_changed,
        insertions: summary.insertions,
        deletions: summary.deletions,
    })
}

fn main_file_diverged_from_base(repo_root: &Path, base_sha: &str, rel_path: &str) -> Result<bool> {
    let spec = format!("{base_sha}:{rel_path}");
    let exists_in_base = run_git_blocking(
        repo_root,
        &["cat-file", "-e", &spec],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?
    .success;

    let main_path = repo_root.join(rel_path);
    let main_meta = std::fs::symlink_metadata(&main_path);

    if !exists_in_base {
        // Newly created by worker: conflict if a file/symlink already exists at that path in main.
        return Ok(main_meta.is_ok());
    }

    let Ok(meta) = main_meta else {
        // Existed in base snapshot but was deleted concurrently in main.
        return Ok(true);
    };

    // Determine whether `rel_path` is tracked in main's index.
    let is_tracked = run_git_blocking(
        repo_root,
        &[
            "--literal-pathspecs",
            "ls-files",
            "--error-unmatch",
            "--",
            rel_path,
        ],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?
    .success;

    if is_tracked {
        // Use git's own clean-filtered working-tree diff (`git diff --quiet <base_sha> -- <rel>`)
        // so `core.autocrlf=true` and `.gitattributes` smudge/clean filters never cause false conflicts.
        let diff_out = run_git_blocking(
            repo_root,
            &[
                "--literal-pathspecs",
                "diff",
                "--quiet",
                base_sha,
                "--",
                rel_path,
            ],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        )?;
        return match diff_out.code {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => {
                ensure_git_ok(&diff_out, "git diff --quiet (divergence check)")?;
                Ok(true)
            }
        };
    }

    // Untracked file captured in `baseWip` (present in `base_sha`, absent from main's index):
    // compare via git's own clean-filtered object hash (`git hash-object`, no `-w`) so CRLF
    // and `.gitattributes` filters are handled identically to tracked files.
    let ls_tree = run_git_blocking(
        repo_root,
        &[
            "--literal-pathspecs",
            "ls-tree",
            "-r",
            "--full-tree",
            base_sha,
            "--",
            rel_path,
        ],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&ls_tree, "git ls-tree (base snapshot)")?;
    let tree_line = ls_tree.stdout_trimmed();
    let mut header_parts = tree_line.split_whitespace();
    let base_mode = header_parts.next().unwrap_or("");
    let _obj_type = header_parts.next().unwrap_or("");
    let base_oid = header_parts.next().unwrap_or("");
    if base_mode.is_empty() || base_oid.is_empty() {
        return Ok(true);
    }

    if meta.file_type().is_symlink() {
        if base_mode != "120000" {
            return Ok(true);
        }
        let base_blob = run_git_blocking(
            repo_root,
            &["cat-file", "blob", &spec],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        )?;
        ensure_git_ok(&base_blob, "git cat-file blob (base symlink)")?;
        let target = std::fs::read_link(&main_path)?;
        return Ok(target.to_string_lossy().as_bytes() != base_blob.stdout.as_slice());
    }

    if !meta.is_file() || base_mode == "120000" {
        return Ok(true);
    }

    let disk_hash = run_git_blocking(
        repo_root,
        &["hash-object", "--", rel_path],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&disk_hash, "git hash-object (divergence check)")?;
    Ok(disk_hash.stdout_trimmed() != base_oid)
}

fn create_rescue_branch(repo_root: &Path, rescue_branch: &str, worker_sha: &str) -> Result<()> {
    let out = run_git_blocking(
        repo_root,
        &["branch", "-f", rescue_branch, worker_sha],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&out, "git branch -f (rescue branch)")
}

fn cleanup_worktree_blocking(workspace_root: &Path, handle: &WorktreeHandle) -> Result<()> {
    let repo_root = resolve_repo_root(workspace_root)?;
    let ws_swarm_root = workspace_root.join(".arah-agent").join("swarm");
    let repo_swarm_root = repo_root.join(".arah-agent").join("swarm");
    let wt_root = handle.git_root();

    if wt_root.exists() {
        let wt_str = path_to_str(&wt_root)?;
        let remove_out = run_git_blocking(
            &repo_root,
            &["worktree", "remove", "--force", wt_str],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        )?;
        if !remove_out.success {
            let norm_wt = normalize_lock_key(&wt_root);
            let norm_ws_swarm = normalize_lock_key(&ws_swarm_root);
            let norm_repo_swarm = normalize_lock_key(&repo_swarm_root);
            if norm_wt.starts_with(&norm_ws_swarm) || norm_wt.starts_with(&norm_repo_swarm) {
                let _ = std::fs::remove_dir_all(&wt_root);
            }
        }
    }

    let _ = run_git_blocking(
        &repo_root,
        &["worktree", "prune"],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    );

    if let Some(branch) = &handle.branch_name
        && branch.starts_with("arah-swarm/")
        && !branch.starts_with("arah-swarm/rescue/")
    {
        let _ = run_git_blocking(
            &repo_root,
            &["branch", "-D", branch],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        );
    }

    for swarm_root in [&ws_swarm_root, &repo_swarm_root] {
        let owner_path = swarm_root
            .join(&handle.swarm_id)
            .join("owners")
            .join(format!("{}.json", handle.worker_name));
        if owner_path.exists() {
            let _ = std::fs::remove_file(&owner_path);
        }
    }

    Ok(())
}

fn sweep_stale_worktrees_blocking(workspace_root: &Path, swarm_id: &str) -> Result<usize> {
    let repo_root = match resolve_repo_root(workspace_root) {
        Ok(root) => root,
        Err(_) => return Ok(0),
    };
    let mut swarm_dirs = vec![
        workspace_root
            .join(".arah-agent")
            .join("swarm")
            .join(swarm_id),
    ];
    let repo_swarm_dir = repo_root.join(".arah-agent").join("swarm").join(swarm_id);
    if normalize_lock_key(&repo_swarm_dir) != normalize_lock_key(&swarm_dirs[0]) {
        swarm_dirs.push(repo_swarm_dir);
    }

    let mut swept = 0usize;
    for swarm_dir in swarm_dirs {
        let owners_dir = swarm_dir.join("owners");
        if !owners_dir.exists() {
            continue;
        }
        for entry in std::fs::read_dir(&owners_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let raw = match std::fs::read_to_string(&path) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let marker: WorktreeOwnerMarker = match serde_json::from_str(&raw) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if marker.swarm_id != swarm_id {
                continue;
            }
            if sanitize_identifier("worker_name", &marker.worker_name).is_err() {
                continue;
            }
            if is_owner_process_alive(&marker) {
                continue;
            }

            let handle = WorktreeHandle {
                swarm_id: marker.swarm_id.clone(),
                worker_name: marker.worker_name.clone(),
                isolation: IsolationMode::GitWorktree,
                root_dir: swarm_dir.join("worktrees").join(&marker.worker_name),
                branch_name: Some(format!(
                    "arah-swarm/{}/{}",
                    marker.swarm_id, marker.worker_name
                )),
                base_sha: None,
            };
            cleanup_worktree_blocking(workspace_root, &handle)?;
            swept += 1;
        }
    }

    Ok(swept)
}

fn is_arah_agent_path(path: &str) -> bool {
    let unquoted = path.trim().trim_matches('"');
    unquoted
        .split(['/', '\\'])
        .any(|segment| segment == ".arah-agent")
}

fn relative_subdir_in_repo(workspace_root: &Path, repo_root: &Path) -> Option<PathBuf> {
    let canon_ws = std::fs::canonicalize(workspace_root).ok()?;
    let canon_repo = std::fs::canonicalize(repo_root).ok()?;
    let rel = canon_ws.strip_prefix(&canon_repo).ok()?;
    if rel.as_os_str().is_empty() {
        None
    } else {
        Some(rel.to_path_buf())
    }
}

fn normalize_lock_key(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        match cur.parent() {
            Some(parent) => {
                cur = parent;
                if let Ok(mut canon) = std::fs::canonicalize(cur) {
                    for seg in tail.into_iter().rev() {
                        canon.push(seg);
                    }
                    return canon;
                }
            }
            None => break,
        }
    }
    path.to_path_buf()
}

/// Resolves `candidate` within `root`, rejecting symlink escapes and `..` traversal outside `root`.
/// Handles both existing paths and not-yet-created files by canonicalizing the nearest existing
/// ancestor (and resolving dangling symlinks) before normalizing remaining relative components.
pub fn canonicalize_within_root(root: &Path, candidate: &Path) -> Result<PathBuf> {
    if candidate.to_string_lossy().contains('\0') {
        return Err(ArahError::Security(
            "candidate path must not contain NUL bytes".into(),
        ));
    }
    let canon_root = std::fs::canonicalize(root).map_err(|e| {
        ArahError::Security(format!(
            "failed to canonicalize root '{}': {e}",
            root.display()
        ))
    })?;
    let raw = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canon_root.join(candidate)
    };
    let resolved = resolve_path_checking_symlinks(&raw, &canon_root, 0)?;
    if !resolved.starts_with(&canon_root) {
        return Err(ArahError::Security(format!(
            "path '{}' escapes allowed root '{}'",
            candidate.display(),
            canon_root.display()
        )));
    }
    Ok(resolved)
}

fn resolve_path_checking_symlinks(path: &Path, canon_root: &Path, depth: usize) -> Result<PathBuf> {
    if depth > MAX_SYMLINK_DEPTH {
        return Err(ArahError::Security(format!(
            "symlink resolution exceeded maximum depth ({MAX_SYMLINK_DEPTH}) for '{}'",
            path.display()
        )));
    }

    // Fast path: full path already exists on disk (follows all symlinks cleanly).
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Ok(canon);
    }

    let mut cur = path.to_path_buf();
    let mut tail: Vec<Component<'static>> = Vec::new();
    let mut tail_owned: Vec<OsString> = Vec::new();

    // Walk upward until we hit either a canonicalizable ancestor or a dangling symlink.
    let mut base: Option<PathBuf> = None;
    loop {
        if let Ok(canon) = std::fs::canonicalize(&cur) {
            base = Some(canon);
            break;
        }
        if let Ok(meta) = std::fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            let target = std::fs::read_link(&cur).map_err(|e| {
                ArahError::Security(format!("failed to read symlink '{}': {e}", cur.display()))
            })?;
            let mut rebuilt = if target.is_absolute() {
                target
            } else {
                cur.parent().unwrap_or_else(|| Path::new("/")).join(target)
            };
            for seg in tail_owned.iter().rev() {
                rebuilt.push(seg);
            }
            return resolve_path_checking_symlinks(&rebuilt, canon_root, depth + 1);
        }

        let Some(last) = cur.components().next_back() else {
            break;
        };
        match last {
            Component::Normal(seg) => {
                tail_owned.push(seg.to_os_string());
                tail.push(Component::CurDir); // placeholder, paired with tail_owned index
            }
            Component::ParentDir => {
                tail_owned.push(OsString::from(".."));
                tail.push(Component::ParentDir);
            }
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => break,
        }
        if !cur.pop() {
            break;
        }
    }

    let mut resolved = base.ok_or_else(|| {
        ArahError::Security(format!(
            "unable to resolve existing ancestor for '{}'",
            path.display()
        ))
    })?;
    let started_inside = resolved.starts_with(canon_root);

    for (kind, raw_seg) in tail.iter().rev().zip(tail_owned.iter().rev()) {
        match kind {
            Component::ParentDir => {
                if !resolved.pop() {
                    return Err(ArahError::Security(format!(
                        "path '{}' traverses above filesystem root",
                        path.display()
                    )));
                }
                if started_inside && !resolved.starts_with(canon_root) {
                    return Err(ArahError::Security(format!(
                        "path '{}' escapes allowed root '{}' via '..'",
                        path.display(),
                        canon_root.display()
                    )));
                }
            }
            _ => {
                resolved.push(raw_seg);
                // Check if pushing this segment lands on a symlink we haven't dereferenced yet.
                if let Ok(meta) = std::fs::symlink_metadata(&resolved)
                    && meta.file_type().is_symlink()
                {
                    let target = std::fs::read_link(&resolved).map_err(|e| {
                        ArahError::Security(format!(
                            "failed to read symlink '{}': {e}",
                            resolved.display()
                        ))
                    })?;
                    resolved = if target.is_absolute() {
                        resolve_path_checking_symlinks(&target, canon_root, depth + 1)?
                    } else {
                        let joined = resolved
                            .parent()
                            .unwrap_or_else(|| Path::new("/"))
                            .join(target);
                        resolve_path_checking_symlinks(&joined, canon_root, depth + 1)?
                    };
                }
            }
        }
    }

    Ok(resolved)
}

fn sanitize_identifier<'a>(label: &str, value: &'a str) -> Result<&'a str> {
    if value.is_empty() || value.len() > 96 {
        return Err(ArahError::Security(format!(
            "invalid {label} '{value}': must be 1..=96 ASCII characters"
        )));
    }
    if value.starts_with('-') || value.starts_with('.') || value.contains("..") {
        return Err(ArahError::Security(format!(
            "invalid {label} '{value}': must not start with '-' or '.' or contain '..'"
        )));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ArahError::Security(format!(
            "invalid {label} '{value}': only [a-zA-Z0-9_-] characters are allowed"
        )));
    }
    Ok(value)
}

fn resolve_repo_root(workspace: &Path) -> Result<PathBuf> {
    let out = run_git_blocking(
        workspace,
        &["rev-parse", "--show-toplevel"],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&out, "git rev-parse --show-toplevel")?;
    Ok(PathBuf::from(out.stdout_trimmed()))
}

fn resolve_git_dir(repo_root: &Path) -> Result<PathBuf> {
    let out = run_git_blocking(
        repo_root,
        &["rev-parse", "--git-dir"],
        &[],
        None,
        DEFAULT_GIT_TIMEOUT,
    )?;
    ensure_git_ok(&out, "git rev-parse --git-dir")?;
    let raw = PathBuf::from(out.stdout_trimmed());
    if raw.is_absolute() {
        Ok(raw)
    } else {
        Ok(repo_root.join(raw))
    }
}

fn deterministic_author_env() -> Vec<(OsString, OsString)> {
    vec![
        (
            OsString::from("GIT_AUTHOR_NAME"),
            OsString::from(SWARM_GIT_AUTHOR_NAME),
        ),
        (
            OsString::from("GIT_AUTHOR_EMAIL"),
            OsString::from(SWARM_GIT_AUTHOR_EMAIL),
        ),
        (
            OsString::from("GIT_COMMITTER_NAME"),
            OsString::from(SWARM_GIT_AUTHOR_NAME),
        ),
        (
            OsString::from("GIT_COMMITTER_EMAIL"),
            OsString::from(SWARM_GIT_AUTHOR_EMAIL),
        ),
    ]
}

fn path_to_str(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| {
        ArahError::Orchestration(format!("path '{}' is not valid UTF-8", path.display()))
    })
}

fn truncate_utf8_bytes(bytes: &[u8], max_bytes: usize) -> String {
    if bytes.len() <= max_bytes {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut end = max_bytes;
    while end > 0 && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    if end == 0 {
        end = max_bytes;
    }
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

struct TempIndexGuard {
    path: PathBuf,
}

impl TempIndexGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let mut lock_os = self.path.as_os_str().to_os_string();
        lock_os.push(".lock");
        let _ = std::fs::remove_file(PathBuf::from(lock_os));
    }
}

struct GitOutput {
    success: bool,
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl GitOutput {
    fn stdout_str(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.stdout)
    }

    fn stdout_trimmed(&self) -> String {
        self.stdout_str().trim().to_string()
    }

    fn stderr_trimmed(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_string()
    }
}

fn ensure_git_ok(out: &GitOutput, label: &str) -> Result<()> {
    if out.success {
        return Ok(());
    }
    let code = out
        .code
        .map_or_else(|| "signal".to_string(), |c| c.to_string());
    Err(ArahError::Orchestration(format!(
        "{label} failed (exit {code}): {}",
        out.stderr_trimmed()
    )))
}

fn run_git_blocking(
    cwd: &Path,
    args: &[&str],
    extra_env: &[(OsString, OsString)],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOutput> {
    let mut cmd = scrubbed_git_command(cwd);
    cmd.args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| ArahError::Runtime(format!("failed to spawn git {:?}: {e}", args)))?;

    let stdin_handle = if let Some(payload) = stdin_bytes {
        let mut child_stdin = child.stdin.take();
        let bytes = payload.to_vec();
        Some(thread::spawn(move || {
            if let Some(ref mut s) = child_stdin {
                let _ = s.write_all(&bytes);
                let _ = s.flush();
            }
            drop(child_stdin);
        }))
    } else {
        None
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_handle = thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
        }
        buf
    });
    let stderr_handle = thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
        }
        buf
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdin_handle {
                        let _ = h.join();
                    }
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(ArahError::Runtime(format!(
                        "git {:?} timed out after {}s",
                        args,
                        timeout.as_secs()
                    )));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ArahError::Runtime(format!(
                    "failed waiting on git {:?}: {e}",
                    args
                )));
            }
        }
    };

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();

    Ok(GitOutput {
        success: status.success(),
        code: status.code(),
        stdout,
        stderr,
    })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn init_test_repo(dir: &Path) {
        let init = run_git_blocking(dir, &["init"], &[], None, DEFAULT_GIT_TIMEOUT).unwrap();
        assert!(init.success, "git init failed: {}", init.stderr_trimmed());

        std::fs::write(dir.join("tracked.txt"), "line1\nline2\n").unwrap();
        std::fs::write(dir.join("shared.txt"), "alpha\nbeta\n").unwrap();

        let add = run_git_blocking(dir, &["add", "-A"], &[], None, DEFAULT_GIT_TIMEOUT).unwrap();
        assert!(add.success);

        let commit = run_git_blocking(
            dir,
            &["commit", "-m", "initial commit"],
            &deterministic_author_env(),
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert!(
            commit.success,
            "initial commit failed: {}",
            commit.stderr_trimmed()
        );
    }

    #[tokio::test]
    async fn dirty_checkout_basewip_worktree_diff_stashless_merge_and_cleanup() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_test_repo(repo);

        // Create dirty user checkout: modified tracked file + untracked file
        std::fs::write(repo.join("tracked.txt"), "line1\nuser_dirty_edit\n").unwrap();
        std::fs::write(repo.join("user_untracked.txt"), "keep me safe\n").unwrap();

        let status_before = run_git_blocking(
            repo,
            &["status", "--porcelain=v1"],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap()
        .stdout_str()
        .into_owned();
        let index_before = std::fs::read(repo.join(".git/index")).unwrap();

        // Capture baseWip snapshot -> must NOT mutate user's git index or working tree!
        let mgr = SwarmWorktreeManager::new(repo);
        let snap = mgr.capture_base_wip_snapshot().await.unwrap().unwrap();
        assert!(snap.had_dirty_changes);
        assert_ne!(snap.head_sha, snap.wip_commit_sha);

        let status_after_snap = run_git_blocking(
            repo,
            &["status", "--porcelain=v1"],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap()
        .stdout_str()
        .into_owned();
        let index_after_snap = std::fs::read(repo.join(".git/index")).unwrap();
        assert_eq!(status_before, status_after_snap);
        assert_eq!(index_before, index_after_snap);

        // Provision isolated worktree -> worker sees user's dirty snapshot!
        let handle = mgr
            .provision_worktree("sw_01", "builder_a", Some(&snap))
            .await
            .unwrap();
        assert_eq!(handle.isolation, IsolationMode::GitWorktree);
        assert_eq!(
            std::fs::read_to_string(handle.root_dir.join("tracked.txt")).unwrap(),
            "line1\nuser_dirty_edit\n"
        );
        assert_eq!(
            std::fs::read_to_string(handle.root_dir.join("user_untracked.txt")).unwrap(),
            "keep me safe\n"
        );

        // Owner marker exists outside the worktree checkout so worktree git status is clean
        let owner_marker_path = repo.join(".arah-agent/swarm/sw_01/owners/builder_a.json");
        assert!(owner_marker_path.exists());
        let wt_clean = run_git_blocking(
            &handle.root_dir,
            &["status", "--porcelain=v1"],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert!(wt_clean.stdout_trimmed().is_empty());

        // Worker edits existing file and creates a brand-new file
        std::fs::write(handle.root_dir.join("shared.txt"), "alpha\nbeta\ngamma\n").unwrap();
        std::fs::create_dir_all(handle.root_dir.join("src")).unwrap();
        std::fs::write(
            handle.root_dir.join("src/new_module.rs"),
            "pub fn answer() -> u32 { 42 }\n",
        )
        .unwrap();

        let diff = mgr.compute_worktree_diff(&handle).await.unwrap();
        assert_eq!(diff.files_changed, vec!["shared.txt", "src/new_module.rs"]);
        assert!(diff.insertions >= 2);
        assert_eq!(diff.diff_sha256.len(), 64);
        assert!(diff.unified_diff.contains("gamma"));
        assert!(diff.unified_diff.contains("answer()"));

        // Merge into main cleanly while preserving user's dirty tracked & untracked files!
        let outcome = mgr.merge_worker_into_main(&handle).await.unwrap();
        match outcome {
            MergeOutcome::Merged {
                merged_sha,
                files_changed,
                insertions,
                ..
            } => {
                assert_eq!(merged_sha, diff.worker_sha);
                assert_eq!(files_changed, vec!["shared.txt", "src/new_module.rs"]);
                assert!(insertions >= 2);
            }
            other => panic!("expected Merged outcome, got {other:?}"),
        }

        // Verify worker changes landed AND user's unrelated dirty files are 100% preserved!
        assert_eq!(
            std::fs::read_to_string(repo.join("shared.txt")).unwrap(),
            "alpha\nbeta\ngamma\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("src/new_module.rs")).unwrap(),
            "pub fn answer() -> u32 { 42 }\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("tracked.txt")).unwrap(),
            "line1\nuser_dirty_edit\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("user_untracked.txt")).unwrap(),
            "keep me safe\n"
        );

        // Cleanup removes worktree, branch, and owner marker
        mgr.cleanup_worktree(&handle).await.unwrap();
        assert!(!handle.root_dir.exists());
        assert!(!owner_marker_path.exists());
        let branch_check = run_git_blocking(
            repo,
            &[
                "rev-parse",
                "--verify",
                handle.branch_name.as_deref().unwrap(),
            ],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert!(!branch_check.success);
    }

    #[tokio::test]
    async fn concurrent_main_edit_returns_conflict_creates_rescue_branch_and_preserves_main() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_test_repo(repo);

        let mgr = SwarmWorktreeManager::new(repo);
        let snap = mgr.capture_base_wip_snapshot().await.unwrap().unwrap();
        assert!(!snap.had_dirty_changes);

        let handle = mgr
            .provision_worktree("sw_conflict", "worker_1", Some(&snap))
            .await
            .unwrap();

        // Worker edits shared.txt in worktree
        std::fs::write(handle.root_dir.join("shared.txt"), "worker version\n").unwrap();

        // Concurrently, main edits the SAME file shared.txt!
        std::fs::write(repo.join("shared.txt"), "main authoritative version\n").unwrap();

        let outcome = mgr.merge_worker_into_main(&handle).await.unwrap();
        let rescue_branch = match outcome {
            MergeOutcome::Conflict {
                conflicting_files,
                rescue_branch,
                ..
            } => {
                assert_eq!(conflicting_files, vec!["shared.txt"]);
                assert_eq!(rescue_branch, "arah-swarm/rescue/sw_conflict/worker_1");
                rescue_branch
            }
            other => panic!("expected Conflict outcome, got {other:?}"),
        };

        // Main's version MUST remain 100% untouched!
        assert_eq!(
            std::fs::read_to_string(repo.join("shared.txt")).unwrap(),
            "main authoritative version\n"
        );

        // Rescue branch MUST exist and survive cleanup_worktree!
        mgr.cleanup_worktree(&handle).await.unwrap();
        let rescue_check = run_git_blocking(
            repo,
            &["rev-parse", "--verify", &rescue_branch],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert!(
            rescue_check.success,
            "rescue branch must survive cleanup: {}",
            rescue_check.stderr_trimmed()
        );
    }

    #[tokio::test]
    async fn non_git_workspace_falls_back_to_shared_workspace_with_leases() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("plain.txt"), "not a git repo").unwrap();

        let mgr = SwarmWorktreeManager::new(tmp.path());
        let snap = mgr.capture_base_wip_snapshot().await.unwrap();
        assert!(snap.is_none());

        let handle = mgr
            .provision_worktree("sw_nogit", "worker_plain", snap.as_ref())
            .await
            .unwrap();
        assert_eq!(handle.isolation, IsolationMode::SharedWorkspaceWithLeases);
        assert_eq!(handle.root_dir, tmp.path());
        assert!(handle.branch_name.is_none());
        assert!(handle.base_sha.is_none());
    }

    #[tokio::test]
    async fn stale_worktree_sweep_removes_dead_pid_and_keeps_live_pid() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_test_repo(repo);

        let mgr = SwarmWorktreeManager::new(repo);
        let snap = mgr.capture_base_wip_snapshot().await.unwrap().unwrap();

        let live = mgr
            .provision_worktree("sw_sweep", "live_w", Some(&snap))
            .await
            .unwrap();
        let dead = mgr
            .provision_worktree("sw_sweep", "dead_w", Some(&snap))
            .await
            .unwrap();

        // Rewrite dead_w owner marker with an impossible/dead PID + mismatched start ticks
        let dead_owner_path = repo.join(".arah-agent/swarm/sw_sweep/owners/dead_w.json");
        let dead_marker = WorktreeOwnerMarker {
            swarm_id: "sw_sweep".into(),
            worker_name: "dead_w".into(),
            pid: u32::MAX - 1,
            process_start_ticks: Some(1),
            created_at_ms: 1,
        };
        std::fs::write(
            &dead_owner_path,
            serde_json::to_string_pretty(&dead_marker).unwrap(),
        )
        .unwrap();

        let swept = mgr.sweep_stale_worktrees("sw_sweep").await.unwrap();
        #[cfg(target_os = "linux")]
        {
            assert_eq!(swept, 1);
            assert!(!dead.root_dir.exists());
            assert!(live.root_dir.exists());
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (swept, &dead);
            assert!(live.root_dir.exists());
        }

        mgr.cleanup_worktree(&live).await.unwrap();
    }

    #[test]
    fn canonicalize_within_root_rejects_parent_traversal_and_symlink_escape() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("worktree");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("sub/ok.txt"), "inside").unwrap();
        std::fs::write(outside.join("secret.txt"), "outside").unwrap();

        // Existing and not-yet-created files inside root succeed
        let ok_existing = canonicalize_within_root(&root, Path::new("sub/ok.txt")).unwrap();
        assert!(ok_existing.ends_with("sub/ok.txt"));
        let ok_new = canonicalize_within_root(&root, Path::new("new_dir/nested/file.rs")).unwrap();
        assert!(ok_new.ends_with("new_dir/nested/file.rs"));

        // `..` traversal escaping root is rejected (existing & non-existing)
        assert!(canonicalize_within_root(&root, Path::new("../escape")).is_err());
        assert!(canonicalize_within_root(&root, Path::new("../outside/secret.txt")).is_err());
        assert!(canonicalize_within_root(&root, Path::new("sub/../../escape.txt")).is_err());
        assert!(
            canonicalize_within_root(&root, Path::new("no_such_dir/../../escape.txt")).is_err()
        );

        // Symlinks pointing outside worktree (existing target and dangling target) are rejected
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside, root.join("link_out")).unwrap();
            symlink(outside.join("does_not_exist"), root.join("dangling_out")).unwrap();
            symlink(root.join("sub"), root.join("link_in")).unwrap();

            assert!(canonicalize_within_root(&root, Path::new("link_out/secret.txt")).is_err());
            assert!(canonicalize_within_root(&root, Path::new("link_out/new_file.txt")).is_err());
            assert!(canonicalize_within_root(&root, Path::new("dangling_out")).is_err());
            assert!(canonicalize_within_root(&root, Path::new("dangling_out/child.txt")).is_err());

            // Symlink staying inside root is allowed
            let ok_link = canonicalize_within_root(&root, Path::new("link_in/new.txt")).unwrap();
            assert!(ok_link.starts_with(std::fs::canonicalize(&root).unwrap()));
        }
    }

    #[tokio::test]
    async fn arah_agent_dir_ignored_in_snapshot_no_changes_merge_and_invalid_ids_rejected() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_test_repo(repo);

        // Untracked files inside .arah-agent/ must NOT mark the repo dirty or leak into worktrees
        std::fs::create_dir_all(repo.join(".arah-agent/meta")).unwrap();
        std::fs::write(repo.join(".arah-agent/meta/state.json"), "{}").unwrap();

        let mgr = SwarmWorktreeManager::new(repo);
        let snap = mgr.capture_base_wip_snapshot().await.unwrap().unwrap();
        assert!(!snap.had_dirty_changes);
        assert_eq!(snap.head_sha, snap.wip_commit_sha);

        // Invalid swarm_id / worker_name rejected fail-closed
        assert!(
            mgr.provision_worktree("../escape", "w1", Some(&snap))
                .await
                .is_err()
        );
        assert!(
            mgr.provision_worktree("sw_ok", "bad/name", Some(&snap))
                .await
                .is_err()
        );

        // Worker with no edits yields MergeOutcome::NoChanges
        let idle = mgr
            .provision_worktree("sw_idle", "w_noop", Some(&snap))
            .await
            .unwrap();
        assert!(!idle.root_dir.join(".arah-agent/meta/state.json").exists());
        assert_eq!(
            mgr.merge_worker_into_main(&idle).await.unwrap(),
            MergeOutcome::NoChanges
        );
        mgr.cleanup_worktree(&idle).await.unwrap();

        // Two disjoint parallel workers merge sequentially cleanly; third conflicting worker is rescued
        let w1 = mgr
            .provision_worktree("sw_par", "w1", Some(&snap))
            .await
            .unwrap();
        let w2 = mgr
            .provision_worktree("sw_par", "w2", Some(&snap))
            .await
            .unwrap();
        let w3 = mgr
            .provision_worktree("sw_par", "w3", Some(&snap))
            .await
            .unwrap();

        std::fs::write(w1.root_dir.join("tracked.txt"), "from w1\n").unwrap();
        std::fs::write(w2.root_dir.join("shared.txt"), "from w2\n").unwrap();
        std::fs::write(w3.root_dir.join("tracked.txt"), "conflicting w3\n").unwrap();

        assert!(matches!(
            mgr.merge_worker_into_main(&w1).await.unwrap(),
            MergeOutcome::Merged { .. }
        ));
        assert!(matches!(
            mgr.merge_worker_into_main(&w2).await.unwrap(),
            MergeOutcome::Merged { .. }
        ));
        assert!(matches!(
            mgr.merge_worker_into_main(&w3).await.unwrap(),
            MergeOutcome::Conflict { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(repo.join("tracked.txt")).unwrap(),
            "from w1\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("shared.txt")).unwrap(),
            "from w2\n"
        );

        mgr.cleanup_worktree(&w1).await.unwrap();
        mgr.cleanup_worktree(&w2).await.unwrap();
        mgr.cleanup_worktree(&w3).await.unwrap();
    }

    #[test]
    fn scrubbed_git_command_removes_repo_overrides_and_disables_prompts() {
        let tmp = TempDir::new().unwrap();
        let cmd = scrubbed_git_command(tmp.path());
        let envs: Vec<_> = cmd.get_envs().collect();
        for key in SCRUBBED_GIT_ENV_VARS {
            assert!(
                envs.iter()
                    .any(|(k, v)| k.to_str() == Some(*key) && v.is_none()),
                "expected {key} to be removed"
            );
        }
        assert!(
            envs.iter()
                .any(|(k, v)| k.to_str() == Some("GIT_TERMINAL_PROMPT")
                    && v.and_then(|s| s.to_str()) == Some("0"))
        );
        assert!(
            envs.iter()
                .any(|(k, v)| k.to_str() == Some("LC_ALL")
                    && v.and_then(|s| s.to_str()) == Some("C"))
        );
    }

    #[tokio::test]
    async fn binary_file_one_byte_change_updates_diff_sha256_and_merges_cleanly() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_test_repo(repo);

        let mgr = SwarmWorktreeManager::new(repo);
        let snap = mgr.capture_base_wip_snapshot().await.unwrap().unwrap();
        let handle = mgr
            .provision_worktree("sw_bin", "bin_worker", Some(&snap))
            .await
            .unwrap();

        // Write a binary file (contains NUL and non-UTF8 bytes), compute diff_sha256
        let mut payload = vec![0x89, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02, 0xFF, 0x10, 0x20];
        std::fs::write(handle.root_dir.join("weights.bin"), &payload).unwrap();
        let diff1 = mgr.compute_worktree_diff(&handle).await.unwrap();
        assert_eq!(diff1.files_changed, vec!["weights.bin"]);
        assert_eq!(diff1.diff_sha256.len(), 64);
        assert!(
            !diff1.unified_diff.contains("GIT binary patch"),
            "unified_diff should stay human-readable text without base85 binary patch payload"
        );

        // Flip exactly 1 byte in the binary file -> diff_sha256 MUST change!
        payload[6] ^= 0x01;
        std::fs::write(handle.root_dir.join("weights.bin"), &payload).unwrap();
        let diff2 = mgr.compute_worktree_diff(&handle).await.unwrap();
        assert_eq!(diff2.files_changed, vec!["weights.bin"]);
        assert_ne!(
            diff1.diff_sha256, diff2.diff_sha256,
            "1-byte binary mutation must change diff_sha256"
        );

        // Merge binary update cleanly onto main and verify exact bytes
        assert!(matches!(
            mgr.merge_worker_into_main(&handle).await.unwrap(),
            MergeOutcome::Merged { .. }
        ));
        assert_eq!(
            std::fs::read(repo.join("weights.bin")).unwrap(),
            payload,
            "merged binary bytes on main must match exact worker payload"
        );

        mgr.cleanup_worktree(&handle).await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_compute_worktree_diff_calls_do_not_collide_on_index_lock() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_test_repo(repo);

        let mgr = SwarmWorktreeManager::new(repo);
        let snap = mgr.capture_base_wip_snapshot().await.unwrap().unwrap();
        let handle = mgr
            .provision_worktree("sw_conc", "worker_c", Some(&snap))
            .await
            .unwrap();

        std::fs::write(handle.root_dir.join("shared.txt"), "concurrent change\n").unwrap();

        let mut tasks = Vec::new();
        for i in 0..8usize {
            let mgr_c = mgr.clone();
            let h_c = handle.clone();
            tasks.push(tokio::spawn(async move {
                std::fs::write(
                    h_c.root_dir.join(format!("note_{i}.txt")),
                    format!("content {i}\n"),
                )
                .unwrap();
                mgr_c.compute_worktree_diff(&h_c).await
            }));
        }

        for task in tasks {
            let diff = task.await.unwrap().expect(
                "concurrent compute_worktree_diff on same worktree must never hit index.lock",
            );
            assert_eq!(diff.diff_sha256.len(), 64);
        }

        mgr.cleanup_worktree(&handle).await.unwrap();
    }

    #[tokio::test]
    async fn subdirectory_workspace_excludes_nested_arah_agent_scopes_root_dir_and_merges_cleanly()
    {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_test_repo(repo);

        let sub = repo.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("app.txt"), "v1\n").unwrap();
        let add = run_git_blocking(repo, &["add", "-A"], &[], None, DEFAULT_GIT_TIMEOUT).unwrap();
        assert!(add.success);
        let commit = run_git_blocking(
            repo,
            &["commit", "-m", "add sub/app.txt"],
            &deterministic_author_env(),
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert!(commit.success);

        // Untracked SQLite WAL/manifests in `/repo/sub/.arah-agent/` MUST be excluded from baseWip!
        let sub_arah = sub.join(".arah-agent/swarm");
        std::fs::create_dir_all(&sub_arah).unwrap();
        std::fs::write(sub_arah.join("state.db"), "sqlite-bytes").unwrap();
        std::fs::write(sub_arah.join("state.db-wal"), "wal-bytes").unwrap();

        let mgr = SwarmWorktreeManager::new(&sub);
        let clean_snap = mgr.capture_base_wip_snapshot().await.unwrap().unwrap();
        assert!(
            !clean_snap.had_dirty_changes,
            "sub/.arah-agent/** must NOT mark baseWip dirty"
        );
        assert_eq!(clean_snap.head_sha, clean_snap.wip_commit_sha);

        // Even when `sub/app.txt` IS dirty, `sub/.arah-agent/**` must NOT enter the baseWip tree
        std::fs::write(sub.join("app.txt"), "v1-dirty\n").unwrap();
        let dirty_snap = mgr.capture_base_wip_snapshot().await.unwrap().unwrap();
        assert!(dirty_snap.had_dirty_changes);
        let tree_files = run_git_blocking(
            repo,
            &["ls-tree", "-r", "--name-only", &dirty_snap.wip_commit_sha],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert!(tree_files.success);
        assert!(
            !tree_files.stdout_str().contains(".arah-agent"),
            "baseWip tree must exclude sub/.arah-agent/**: {}",
            tree_files.stdout_str()
        );

        // Provision worktree: checked out under `sub/.arah-agent/swarm/.../worktrees/w1`,
        // with `handle.root_dir` scoped to `<wt>/sub` and `handle.git_root()` == `<wt>`.
        let handle = mgr
            .provision_worktree("sw_sub", "w1", Some(&dirty_snap))
            .await
            .unwrap();
        let expected_wt = sub.join(".arah-agent/swarm/sw_sub/worktrees/w1");
        assert_eq!(handle.git_root(), expected_wt);
        assert_eq!(handle.root_dir, expected_wt.join("sub"));
        assert_eq!(
            std::fs::read_to_string(handle.root_dir.join("app.txt")).unwrap(),
            "v1-dirty\n"
        );
        assert!(!handle.root_dir.join(".arah-agent").exists());

        // Worker edits relative to scoped `handle.root_dir` and creates a nested `.arah-agent` file
        std::fs::write(handle.root_dir.join("app.txt"), "v2-from-worker\n").unwrap();
        std::fs::write(handle.root_dir.join("added.rs"), "pub const X: i32 = 7;\n").unwrap();
        std::fs::create_dir_all(handle.root_dir.join(".arah-agent")).unwrap();
        std::fs::write(handle.root_dir.join(".arah-agent/scratch.wal"), "ignore me").unwrap();

        let diff = mgr.compute_worktree_diff(&handle).await.unwrap();
        assert_eq!(diff.files_changed, vec!["sub/added.rs", "sub/app.txt"]);
        assert!(!diff.files_changed.iter().any(|p| p.contains(".arah-agent")));

        // Merge into main cleanly
        let outcome = mgr.merge_worker_into_main(&handle).await.unwrap();
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "expected Merged outcome for subdir workspace, got {outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(sub.join("app.txt")).unwrap(),
            "v2-from-worker\n"
        );
        assert_eq!(
            std::fs::read_to_string(sub.join("added.rs")).unwrap(),
            "pub const X: i32 = 7;\n"
        );
        assert_eq!(
            std::fs::read_to_string(sub_arah.join("state.db-wal")).unwrap(),
            "wal-bytes"
        );

        // Cleanup removes the ENTIRE `<wt>` git worktree checkout root, not just `<wt>/sub`
        mgr.cleanup_worktree(&handle).await.unwrap();
        assert!(!handle.root_dir.exists());
        assert!(!expected_wt.exists());
    }

    #[tokio::test]
    async fn crlf_autocrlf_repo_merges_without_false_divergence_conflict() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_test_repo(repo);

        let cfg = run_git_blocking(
            repo,
            &["config", "core.autocrlf", "true"],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert!(cfg.success);

        std::fs::write(repo.join("crlf.txt"), b"line1\r\nline2\r\n").unwrap();
        let add =
            run_git_blocking(repo, &["add", "crlf.txt"], &[], None, DEFAULT_GIT_TIMEOUT).unwrap();
        assert!(add.success);
        let commit = run_git_blocking(
            repo,
            &["commit", "-m", "add crlf file"],
            &deterministic_author_env(),
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert!(commit.success);

        // Ensure working tree copy has CRLF while committed blob has LF
        std::fs::write(repo.join("crlf.txt"), b"line1\r\nline2\r\n").unwrap();

        let mgr = SwarmWorktreeManager::new(repo);
        let snap = mgr.capture_base_wip_snapshot().await.unwrap().unwrap();
        let handle = mgr
            .provision_worktree("sw_crlf", "w_crlf", Some(&snap))
            .await
            .unwrap();

        std::fs::write(
            handle.root_dir.join("crlf.txt"),
            b"line1\r\nline2\r\nline3\r\n",
        )
        .unwrap();

        let outcome = mgr.merge_worker_into_main(&handle).await.unwrap();
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "core.autocrlf=true must not trigger false divergence conflict, got {outcome:?}"
        );
        assert_eq!(
            std::fs::read(repo.join("crlf.txt")).unwrap(),
            b"line1\r\nline2\r\nline3\r\n"
        );

        mgr.cleanup_worktree(&handle).await.unwrap();
    }

    #[tokio::test]
    async fn staged_index_edit_on_same_file_conflicts_with_rescue_branch_and_preserves_index() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_test_repo(repo);

        // User stages a change to `shared.txt` BEFORE snapshot (working tree == index == baseWip!)
        std::fs::write(repo.join("shared.txt"), "alpha\nstaged_by_user\n").unwrap();
        let stage =
            run_git_blocking(repo, &["add", "shared.txt"], &[], None, DEFAULT_GIT_TIMEOUT).unwrap();
        assert!(stage.success);
        let index_before = std::fs::read(repo.join(".git/index")).unwrap();

        let mgr = SwarmWorktreeManager::new(repo);
        let snap = mgr.capture_base_wip_snapshot().await.unwrap().unwrap();
        let handle = mgr
            .provision_worktree("sw_staged", "w_staged", Some(&snap))
            .await
            .unwrap();

        // Worker edits the SAME staged file `shared.txt`
        std::fs::write(
            handle.root_dir.join("shared.txt"),
            "alpha\nstaged_by_user\nworker_addition\n",
        )
        .unwrap();

        let outcome = mgr.merge_worker_into_main(&handle).await.unwrap();
        let rescue_branch = match outcome {
            MergeOutcome::Conflict {
                conflicting_files,
                rescue_branch,
                message,
            } => {
                assert_eq!(conflicting_files, vec!["shared.txt"]);
                assert_eq!(rescue_branch, "arah-swarm/rescue/sw_staged/w_staged");
                assert!(
                    message.contains("staged index"),
                    "expected staged index desync message, got: {message}"
                );
                rescue_branch
            }
            other => panic!("expected Conflict for staged file, got {other:?}"),
        };

        // Main's staged index AND working tree MUST remain 100% untouched!
        assert_eq!(
            std::fs::read(repo.join(".git/index")).unwrap(),
            index_before
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("shared.txt")).unwrap(),
            "alpha\nstaged_by_user\n"
        );
        let staged_blob = run_git_blocking(
            repo,
            &["show", ":shared.txt"],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert_eq!(staged_blob.stdout_str(), "alpha\nstaged_by_user\n");

        // Rescue branch preserves worker's commit even after cleanup
        mgr.cleanup_worktree(&handle).await.unwrap();
        let rescue_check = run_git_blocking(
            repo,
            &["rev-parse", "--verify", &rescue_branch],
            &[],
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert!(rescue_check.success);

        // Meanwhile, a worker touching an UNRELATED file (`tracked.txt`) MUST still merge cleanly
        // even while `shared.txt` remains staged in main's index!
        let unrelated = mgr
            .provision_worktree("sw_staged", "w_other", Some(&snap))
            .await
            .unwrap();
        std::fs::write(
            unrelated.root_dir.join("tracked.txt"),
            "line1\nfrom_other\n",
        )
        .unwrap();
        assert!(matches!(
            mgr.merge_worker_into_main(&unrelated).await.unwrap(),
            MergeOutcome::Merged { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(repo.join("tracked.txt")).unwrap(),
            "line1\nfrom_other\n"
        );
        assert_eq!(
            std::fs::read(repo.join(".git/index")).unwrap(),
            index_before
        );
        mgr.cleanup_worktree(&unrelated).await.unwrap();
    }
}
