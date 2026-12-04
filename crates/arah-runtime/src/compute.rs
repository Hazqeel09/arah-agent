//! Compute drivers:
//! - `LocalComputeDriver` with strict timeout + `kill_on_drop(true)` subprocess cleanup
//! - `RunPodComputeDriver` enforcing MooseFS-safe `rsync --no-o --no-g --no-p`,
//!   `sync_sibling_packages`, `*.incomplete` cleanup, USD budget cap, and active-`tmux` teardown refusal
//! - `ShellRecipeDriver` (BYO TOML shell recipes)

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;

use arah_config::ComputeConfig;
use arah_types::{ArahError, Result};

const MAX_STREAM_CAPTURE_BYTES: usize = 2 * 1024 * 1024;

async fn drain_bounded_stream<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    sink: Arc<Mutex<Vec<u8>>>,
    max_bytes: usize,
) {
    let mut buf = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut guard) = sink.lock()
                    && guard.len() < max_bytes
                {
                    let remain = max_bytes - guard.len();
                    let take = n.min(remain);
                    guard.extend_from_slice(&buf[..take]);
                    if take < n && !truncated {
                        truncated = true;
                        guard.extend_from_slice(b"\n...[output capped at 2 MiB]...\n");
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

#[async_trait]
pub trait ComputeDriver: Send + Sync {
    fn driver_name(&self) -> &str;
    async fn run_command(
        &self,
        command: &str,
        cwd: &Path,
        timeout_s: f64,
    ) -> Result<CommandOutcome>;
}

/// Local shell compute driver with guaranteed subprocess reaping on timeout or drop.
pub struct LocalComputeDriver;

#[async_trait]
impl ComputeDriver for LocalComputeDriver {
    fn driver_name(&self) -> &str {
        "local"
    }

    async fn run_command(
        &self,
        command: &str,
        cwd: &Path,
        timeout_s: f64,
    ) -> Result<CommandOutcome> {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(command)
            .current_dir(cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.as_std_mut().process_group(0);
        }
        crate::worker_pool::scrub_sensitive_env(&mut cmd);
        let mut child = cmd.spawn()?;
        #[cfg(unix)]
        let pid = child.id();

        let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let stdout_task = child.stdout.take().map(|r| {
            let sink = Arc::clone(&stdout_buf);
            tokio::spawn(drain_bounded_stream(r, sink, MAX_STREAM_CAPTURE_BYTES))
        });
        let stderr_task = child.stderr.take().map(|r| {
            let sink = Arc::clone(&stderr_buf);
            tokio::spawn(drain_bounded_stream(r, sink, MAX_STREAM_CAPTURE_BYTES))
        });

        let dur = Duration::from_secs_f64(timeout_s.max(0.2));
        match tokio::time::timeout(dur, child.wait()).await {
            Ok(Ok(status)) => {
                if let Some(mut t) = stdout_task
                    && tokio::time::timeout(Duration::from_secs(2), &mut t)
                        .await
                        .is_err()
                {
                    t.abort();
                }
                if let Some(mut t) = stderr_task
                    && tokio::time::timeout(Duration::from_secs(2), &mut t)
                        .await
                        .is_err()
                {
                    t.abort();
                }
                let stdout_bytes = stdout_buf
                    .lock()
                    .map(|mut g| std::mem::take(&mut *g))
                    .unwrap_or_default();
                let stderr_bytes = stderr_buf
                    .lock()
                    .map(|mut g| std::mem::take(&mut *g))
                    .unwrap_or_default();
                Ok(CommandOutcome {
                    exit_code: status.code().unwrap_or(-1),
                    stdout: String::from_utf8_lossy(&stdout_bytes).to_string(),
                    stderr: String::from_utf8_lossy(&stderr_bytes).to_string(),
                    timed_out: false,
                })
            }
            Ok(Err(e)) => {
                if let Some(t) = stdout_task {
                    t.abort();
                }
                if let Some(t) = stderr_task {
                    t.abort();
                }
                Err(ArahError::Io(e))
            }
            Err(_) => {
                #[cfg(unix)]
                if let Some(pgid) = pid {
                    let target = format!("-{pgid}");
                    let _ = Command::new("kill")
                        .args(["-TERM", "--", &target])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .await;
                    // Wait 200ms BEFORE reaping leader so PGID cannot be recycled, then SIGKILL entire group.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    let _ = Command::new("kill")
                        .args(["-KILL", "--", &target])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .await;
                }
                let _ = child.kill().await;
                let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;

                if let Some(mut t) = stdout_task
                    && tokio::time::timeout(Duration::from_millis(250), &mut t)
                        .await
                        .is_err()
                {
                    t.abort();
                }
                if let Some(mut t) = stderr_task
                    && tokio::time::timeout(Duration::from_millis(250), &mut t)
                        .await
                        .is_err()
                {
                    t.abort();
                }

                let stdout_bytes = stdout_buf
                    .lock()
                    .map(|mut g| std::mem::take(&mut *g))
                    .unwrap_or_default();
                let stderr_bytes = stderr_buf
                    .lock()
                    .map(|mut g| std::mem::take(&mut *g))
                    .unwrap_or_default();
                let mut stderr_str = String::from_utf8_lossy(&stderr_bytes).to_string();
                if !stderr_str.is_empty() && !stderr_str.ends_with('\n') {
                    stderr_str.push('\n');
                }
                stderr_str.push_str(&format!(
                    "command timed out after {timeout_s}s and was terminated"
                ));
                Ok(CommandOutcome {
                    exit_code: -1,
                    stdout: String::from_utf8_lossy(&stdout_bytes).to_string(),
                    stderr: stderr_str,
                    timed_out: true,
                })
            }
        }
    }
}

/// Production-hardened RunPod/SSH compute driver preventing MooseFS rsync failures,
/// missing sibling packages, stale `*.incomplete` artifacts, budget overruns, and
/// premature pod teardown while `tmux` runs are active.
#[derive(Debug, Clone)]
pub struct RunPodComputeDriver {
    pub config: ComputeConfig,
}

impl RunPodComputeDriver {
    pub fn new(config: ComputeConfig) -> Self {
        Self { config }
    }

    /// Generates MooseFS-safe rsync argv (always includes `--no-o --no-g --no-p` when configured).
    pub fn build_rsync_args(&self, local_dir: &Path, remote_subdir: &str) -> Result<Vec<String>> {
        if self.config.ssh_host.trim().is_empty() {
            return Err(ArahError::Config(
                "compute.ssh_host must be configured for RunPodComputeDriver".into(),
            ));
        }
        let user_prefix = if self.config.ssh_user.trim().is_empty() {
            String::new()
        } else {
            format!("{}@", self.config.ssh_user.trim())
        };
        let remote_path = format!(
            "{}:{}/{}",
            format_args!("{user_prefix}{}", self.config.ssh_host.trim()),
            self.config.runpod_workspace.trim_end_matches('/'),
            remote_subdir.trim_start_matches('/')
        );
        let mut args = vec!["rsync".to_string(), "-avz".to_string()];
        if self.config.moosefs_safe_rsync {
            args.extend([
                "--no-o".to_string(),
                "--no-g".to_string(),
                "--no-p".to_string(),
            ]);
        }
        args.extend([
            "--exclude=.venv".to_string(),
            "--exclude=target".to_string(),
            "--exclude=*.incomplete".to_string(),
            "-e".to_string(),
            format!("ssh -p {}", self.config.ssh_port),
            format!("{}/", local_dir.display()),
            remote_path,
        ]);
        Ok(args)
    }

    /// Generates full sync plan: `*.incomplete` cleanup + workspace + all configured sibling packages.
    pub fn build_full_sync_plan(&self, workspace: &Path) -> Result<Vec<Vec<String>>> {
        let mut plan = Vec::new();
        plan.push(vec![
            "ssh".to_string(),
            "-p".to_string(),
            self.config.ssh_port.to_string(),
            self.ssh_target()?,
            format!(
                "find {} -maxdepth 4 -name '*.incomplete' -delete",
                self.config.runpod_workspace
            ),
        ]);
        let ws_name = workspace
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace");
        plan.push(self.build_rsync_args(workspace, ws_name)?);

        if let Some(parent) = workspace.parent() {
            for sibling in &self.config.sync_sibling_packages {
                let sib_path = parent.join(sibling);
                if sib_path.is_dir() {
                    plan.push(self.build_rsync_args(&sib_path, sibling)?);
                }
            }
        }
        Ok(plan)
    }

    pub fn ssh_target(&self) -> Result<String> {
        if self.config.ssh_host.trim().is_empty() {
            return Err(ArahError::Config("compute.ssh_host is empty".into()));
        }
        if self.config.ssh_user.trim().is_empty() {
            Ok(self.config.ssh_host.trim().to_string())
        } else {
            Ok(format!(
                "{}@{}",
                self.config.ssh_user.trim(),
                self.config.ssh_host.trim()
            ))
        }
    }

    /// Enforces `compute.runpod_max_usd_budget` before launching paid compute.
    pub fn check_budget(&self, spent_usd: f64, projected_usd: f64) -> Result<()> {
        let total = spent_usd + projected_usd;
        if total > self.config.runpod_max_usd_budget {
            return Err(ArahError::Security(format!(
                "RunPod USD budget cap exceeded: spent ${spent_usd:.2} + projected ${projected_usd:.2} = ${total:.2} > cap ${:.2}",
                self.config.runpod_max_usd_budget
            )));
        }
        Ok(())
    }

    /// Refuses teardown while active `tmux` sessions exist on the remote pod.
    pub fn authorize_teardown(&self, active_tmux_sessions: &[String], force: bool) -> Result<()> {
        if !force && self.config.refuse_teardown_if_tmux_active && !active_tmux_sessions.is_empty()
        {
            return Err(ArahError::Security(format!(
                "refusing RunPod teardown: {} active tmux session(s) detected ({active_tmux_sessions:?})",
                active_tmux_sessions.len()
            )));
        }
        Ok(())
    }
}

/// BYO shell recipe driver (Orca-inspired) for Modal/Slurm/SkyPilot/custom clusters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellRecipeSpec {
    pub name: String,
    pub up: Option<String>,
    pub exec: String,
    pub sync: Option<String>,
    pub down: Option<String>,
}

pub struct ShellRecipeDriver {
    spec: ShellRecipeSpec,
    local: LocalComputeDriver,
}

impl ShellRecipeDriver {
    pub fn from_toml_file(path: impl AsRef<Path>) -> Result<Self> {
        let raw = std::fs::read_to_string(path.as_ref())?;
        let spec: ShellRecipeSpec = toml::from_str(&raw)
            .map_err(|e| ArahError::Config(format!("invalid shell recipe TOML: {e}")))?;
        Ok(Self {
            spec,
            local: LocalComputeDriver,
        })
    }

    pub fn render_template(template: &str, vars: &BTreeMap<String, String>) -> String {
        let mut out = template.to_string();
        for (k, v) in vars {
            out = out.replace(&format!("{{{{{k}}}}}"), v);
        }
        out
    }

    pub async fn run_step(
        &self,
        step: &str,
        vars: &BTreeMap<String, String>,
        cwd: &Path,
        timeout_s: f64,
    ) -> Result<CommandOutcome> {
        let tpl = match step {
            "up" => self.spec.up.as_deref(),
            "exec" => Some(self.spec.exec.as_str()),
            "sync" => self.spec.sync.as_deref(),
            "down" => self.spec.down.as_deref(),
            other => {
                return Err(ArahError::Runtime(format!(
                    "unknown shell recipe step '{other}'"
                )));
            }
        }
        .ok_or_else(|| {
            ArahError::Runtime(format!(
                "shell recipe '{}' has no '{step}' command",
                self.spec.name
            ))
        })?;
        let rendered = Self::render_template(tpl, vars);
        self.local.run_command(&rendered, cwd, timeout_s).await
    }

    pub fn recipe_path_or_default(path: &str) -> Option<PathBuf> {
        if path.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(path))
        }
    }
}
