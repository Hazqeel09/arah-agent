//! Bundled hardened NDJSON v3 multi-venv Python worker pool (`WorkerKernel` +
//! `MultiVenvKernelPool`) with generation-counted lifecycle, crash/timeout auto-recovery,
//! and sibling-venv auto-discovery (`../arah/.venv`, `../openrose/.venv`, `../demotic/.venv`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use uuid::Uuid;

use arah_tape::sha256_hex;
use arah_types::{ArahError, Result};

/// Hardened NDJSON v3 stdio worker script compiled directly into the Rust binary.
pub const BUNDLED_WORKER_PY: &str = include_str!("../../../runtime/worker.py");

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerExecResult {
    pub ok: bool,
    pub value: Value,
    pub stdout: String,
    pub stderr: String,
    pub traceback: Option<String>,
    pub worker_pid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerLifecycle {
    Idle,
    Running { pid: u32, generation: u64 },
    ShuttingDown { generation: u64 },
    Defunct,
}

struct LiveChild {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    pid: u32,
}

struct WorkerState {
    lifecycle: WorkerLifecycle,
    generation: u64,
    live: Option<LiveChild>,
}

/// Persistent single-venv hardened NDJSON v3 Python worker with crash & timeout auto-recovery.
pub struct WorkerKernel {
    name: String,
    python_executable: PathBuf,
    cwd: PathBuf,
    extra_env: BTreeMap<String, String>,
    script_path: PathBuf,
    state: Mutex<WorkerState>,
}

impl WorkerKernel {
    pub fn new(
        name: impl Into<String>,
        python_executable: impl AsRef<Path>,
        cwd: impl AsRef<Path>,
        extra_env: BTreeMap<String, String>,
    ) -> Result<Self> {
        let script_path = materialize_bundled_worker()?;
        Ok(Self {
            name: name.into(),
            python_executable: python_executable.as_ref().to_path_buf(),
            cwd: cwd.as_ref().to_path_buf(),
            extra_env,
            script_path,
            state: Mutex::new(WorkerState {
                lifecycle: WorkerLifecycle::Idle,
                generation: 0,
                live: None,
            }),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn python_executable(&self) -> &Path {
        &self.python_executable
    }

    pub async fn pid(&self) -> Result<u32> {
        let mut guard = self.state.lock().await;
        self.ensure_started(&mut guard).await?;
        Ok(guard.live.as_ref().map_or(0, |c| c.pid))
    }

    pub async fn lifecycle(&self) -> WorkerLifecycle {
        self.state.lock().await.lifecycle
    }

    async fn ensure_started(&self, st: &mut WorkerState) -> Result<()> {
        if let Some(live) = st.live.as_mut() {
            if live.child.try_wait()?.is_none() {
                return Ok(());
            }
            st.live = None;
            st.lifecycle = WorkerLifecycle::Defunct;
        }

        st.generation += 1;
        let gen_id = st.generation;

        let mut cmd = Command::new(&self.python_executable);
        cmd.arg("-u")
            .arg(&self.script_path)
            .current_dir(&self.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|e| {
            ArahError::Runtime(format!(
                "failed to spawn worker '{}' with '{}': {e}",
                self.name,
                self.python_executable.display()
            ))
        })?;
        let pid = child.id().unwrap_or(0);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ArahError::Runtime("worker stdin unavailable".into()))?;
        let stdout_raw = child
            .stdout
            .take()
            .ok_or_else(|| ArahError::Runtime("worker stdout unavailable".into()))?;
        let mut stdout = BufReader::new(stdout_raw);

        // Wait for protocol v3 ready frame
        let mut ready_line = String::new();
        let read_res =
            tokio::time::timeout(Duration::from_secs(15), stdout.read_line(&mut ready_line))
                .await
                .map_err(|_| {
                    ArahError::Runtime(format!("worker '{}' handshake timed out", self.name))
                })?;
        let n = read_res?;
        if n == 0 {
            let _ = child.kill().await;
            return Err(ArahError::Runtime(format!(
                "worker '{}' exited before ready handshake (python={})",
                self.name,
                self.python_executable.display()
            )));
        }
        let frame: Value = serde_json::from_str(ready_line.trim()).map_err(|e| {
            ArahError::Runtime(format!(
                "worker '{}' sent malformed ready frame '{}': {e}",
                self.name,
                ready_line.trim()
            ))
        })?;
        if frame.get("type").and_then(Value::as_str) != Some("ready")
            || frame.get("protocol_version").and_then(Value::as_u64) != Some(3)
        {
            let _ = child.kill().await;
            return Err(ArahError::Runtime(format!(
                "worker '{}' handshake mismatch: {frame}",
                self.name
            )));
        }

        let reported_pid = frame
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok())
            .unwrap_or(pid);

        st.live = Some(LiveChild {
            child,
            stdin,
            stdout,
            pid: reported_pid,
        });
        st.lifecycle = WorkerLifecycle::Running {
            pid: reported_pid,
            generation: gen_id,
        };
        Ok(())
    }

    async fn kill_current(st: &mut WorkerState) {
        if let Some(mut live) = st.live.take() {
            let _ = live.child.kill().await;
            let _ = live.child.wait().await;
        }
        st.lifecycle = WorkerLifecycle::Defunct;
    }

    async fn send_request(&self, payload: Value, timeout_s: f64) -> Result<(Value, u32)> {
        let mut guard = self.state.lock().await;
        self.ensure_started(&mut guard).await?;
        let req_id = format!("req_{}", Uuid::new_v4().simple());
        let mut frame = payload;
        frame["id"] = Value::String(req_id.clone());

        let mut encoded = serde_json::to_string(&frame)?;
        encoded.push('\n');

        let pid = guard.live.as_ref().map_or(0, |l| l.pid);
        let timeout_dur = Duration::from_secs_f64(timeout_s.max(0.5));

        let resp_result: Result<Value> = async {
            let live = guard
                .live
                .as_mut()
                .ok_or_else(|| ArahError::Runtime("worker disappeared".into()))?;
            live.stdin.write_all(encoded.as_bytes()).await?;
            live.stdin.flush().await?;

            let mut line = String::new();
            let read_n = tokio::time::timeout(timeout_dur, live.stdout.read_line(&mut line))
                .await
                .map_err(|_| {
                    ArahError::Runtime(format!(
                        "worker '{}' request timed out after {timeout_s}s",
                        self.name
                    ))
                })??;
            if read_n == 0 {
                return Err(ArahError::Runtime(format!(
                    "worker '{}' crashed (EOF on protocol pipe)",
                    self.name
                )));
            }
            let parsed: Value = serde_json::from_str(line.trim()).map_err(|e| {
                ArahError::Runtime(format!(
                    "worker '{}' returned invalid JSON '{}': {e}",
                    self.name,
                    line.trim()
                ))
            })?;
            Ok(parsed)
        }
        .await;

        match resp_result {
            Ok(resp) => Ok((resp, pid)),
            Err(err) => {
                // Cleanly reap crashed/timed-out worker so the next call auto-recovers
                Self::kill_current(&mut guard).await;
                Err(err)
            }
        }
    }

    pub async fn ping(&self) -> Result<Value> {
        let (resp, _) = self
            .send_request(serde_json::json!({"op": "ping"}), 10.0)
            .await?;
        Ok(resp)
    }

    pub async fn exec(&self, code: &str, timeout_s: f64) -> Result<WorkerExecResult> {
        let (resp, pid) = self
            .send_request(serde_json::json!({"op": "exec", "code": code}), timeout_s)
            .await?;
        Ok(WorkerExecResult {
            ok: resp.get("ok").and_then(Value::as_bool).unwrap_or(false),
            value: resp.get("value").cloned().unwrap_or(Value::Null),
            stdout: resp
                .get("stdout")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            stderr: resp
                .get("stderr")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            traceback: resp
                .get("traceback")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            worker_pid: pid,
        })
    }

    pub async fn call(
        &self,
        module: &str,
        symbol: &str,
        args: Vec<Value>,
        kwargs: serde_json::Map<String, Value>,
        timeout_s: f64,
    ) -> Result<WorkerExecResult> {
        let (resp, pid) = self
            .send_request(
                serde_json::json!({
                    "op": "call",
                    "module": module,
                    "symbol": symbol,
                    "args": args,
                    "kwargs": kwargs,
                }),
                timeout_s,
            )
            .await?;
        Ok(WorkerExecResult {
            ok: resp.get("ok").and_then(Value::as_bool).unwrap_or(false),
            value: resp.get("value").cloned().unwrap_or(Value::Null),
            stdout: resp
                .get("stdout")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            stderr: resp
                .get("stderr")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            traceback: resp
                .get("traceback")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            worker_pid: pid,
        })
    }

    pub async fn inspect_vars(&self) -> Result<Value> {
        let (resp, _) = self
            .send_request(serde_json::json!({"op": "inspect_vars"}), 10.0)
            .await?;
        Ok(resp)
    }

    pub async fn shutdown(&self) -> Result<()> {
        let mut guard = self.state.lock().await;
        let gen_id = guard.generation;
        if guard.live.is_some() {
            guard.lifecycle = WorkerLifecycle::ShuttingDown { generation: gen_id };
        }
        if let Some(live) = guard.live.as_mut() {
            let req = "{\"id\":\"shutdown\",\"op\":\"shutdown\"}\n";
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                let _ = live.stdin.write_all(req.as_bytes()).await;
                let _ = live.stdin.flush().await;
                let mut line = String::new();
                let _ = live.stdout.read_line(&mut line).await;
                let _ = live.child.wait().await;
            })
            .await;
        }
        Self::kill_current(&mut guard).await;
        Ok(())
    }
}

fn materialize_bundled_worker() -> Result<PathBuf> {
    let hash = sha256_hex(BUNDLED_WORKER_PY.as_bytes());
    let short = &hash[..12];
    let dir = std::env::temp_dir().join("arah-agent-workers");
    fs::create_dir_all(&dir)?;
    let target = dir.join(format!("worker_{short}.py"));
    if !target.exists() {
        let tmp = dir.join(format!(".worker_{short}_{}.tmp", Uuid::new_v4().simple()));
        fs::write(&tmp, BUNDLED_WORKER_PY.as_bytes())?;
        // Best-effort atomic publish (another process may race and succeed simultaneously)
        if fs::rename(&tmp, &target).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }
    Ok(target)
}

/// Manages multiple persistent Python venv workers keyed by role/environment name.
pub struct MultiVenvKernelPool {
    cwd: PathBuf,
    kernels: Mutex<BTreeMap<String, Arc<WorkerKernel>>>,
}

impl MultiVenvKernelPool {
    pub fn new(cwd: impl AsRef<Path>) -> Self {
        Self {
            cwd: cwd.as_ref().to_path_buf(),
            kernels: Mutex::new(BTreeMap::new()),
        }
    }

    pub async fn get_or_spawn(
        &self,
        name: &str,
        python_executable: Option<&Path>,
        extra_env: BTreeMap<String, String>,
    ) -> Result<Arc<WorkerKernel>> {
        let mut map = self.kernels.lock().await;
        if let Some(k) = map.get(name) {
            return Ok(Arc::clone(k));
        }
        let py = python_executable
            .map(Path::to_path_buf)
            .unwrap_or_else(default_python_executable);
        let kernel = Arc::new(WorkerKernel::new(name, &py, &self.cwd, extra_env)?);
        map.insert(name.to_string(), Arc::clone(&kernel));
        Ok(kernel)
    }

    pub async fn list_names(&self) -> Vec<String> {
        self.kernels.lock().await.keys().cloned().collect()
    }

    pub async fn shutdown_all(&self) -> Result<()> {
        let kernels: Vec<Arc<WorkerKernel>> = {
            let mut map = self.kernels.lock().await;
            let vals = map.values().cloned().collect();
            map.clear();
            vals
        };
        for k in kernels {
            let _ = k.shutdown().await;
        }
        Ok(())
    }
}

pub fn default_python_executable() -> PathBuf {
    for candidate in ["python3", "python"] {
        if let Ok(status) = std::process::Command::new(candidate)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            && status.success()
        {
            return PathBuf::from(candidate);
        }
    }
    PathBuf::from("python3")
}

/// Auto-detects a sibling virtual environment Python interpreter (e.g., `../arah/.venv/bin/python`,
/// `../openrose/.venv/bin/python`, `$ARAH_PYTHON`/`$DEMOTIC_PYTHON`, or `~/Documents/<repo>/.venv/bin/python`).
pub fn detect_sibling_venv_python(
    workspace: &Path,
    explicit_override: &str,
    candidate_repo_names: &[&str],
) -> Option<PathBuf> {
    if !explicit_override.trim().is_empty() {
        let p = PathBuf::from(explicit_override.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    for repo in candidate_repo_names {
        let env_key = format!("{}_PYTHON", repo.to_ascii_uppercase());
        if let Ok(val) = std::env::var(&env_key)
            && !val.trim().is_empty()
        {
            let p = PathBuf::from(val.trim());
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let mut roots = vec![workspace.to_path_buf()];
    if let Some(parent) = workspace.parent() {
        roots.push(parent.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd.clone());
        if let Some(parent) = cwd.parent() {
            roots.push(parent.to_path_buf());
        }
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        let h = PathBuf::from(home);
        for sub in ["Documents", "projects", "src", "code", "work", ""] {
            let dir = if sub.is_empty() {
                h.clone()
            } else {
                h.join(sub)
            };
            if dir.is_dir() && !roots.contains(&dir) {
                roots.push(dir);
            }
        }
    }
    for root in roots {
        for repo in candidate_repo_names {
            for rel in [
                PathBuf::from(repo).join(".venv/bin/python"),
                PathBuf::from(repo).join(".venv/bin/python3"),
                PathBuf::from(repo).join("venv/bin/python"),
            ] {
                let full = root.join(rel);
                if full.is_file() {
                    return Some(full);
                }
            }
        }
    }
    None
}
