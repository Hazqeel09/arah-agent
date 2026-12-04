//! Host & GPU `ComputeWatchdog`:
//! - Samples Linux `/proc/meminfo`, `/proc/loadavg`, `nproc`, and `nvidia-smi`
//! - Enforces CPU/RAM/VRAM politeness caps
//! - Detects 0% GPU stalls (with timer reset on recovery) & silent CPU fallback
//! - Emits active auto-intervention actions when configured

use std::fs;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use arah_config::WatchdogConfig;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceSnapshot {
    pub cpu_load_pct: f64,
    pub ram_used_pct: f64,
    pub free_ram_gb: f64,
    pub gpu_present: bool,
    pub gpu_util_pct: f64,
    pub gpu_mem_used_mb: f64,
    pub gpu_mem_total_mb: f64,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchdogVerdict {
    pub healthy: bool,
    pub alerts: Vec<String>,
    pub interventions: Vec<String>,
    pub zero_gpu_stall_s: f64,
    pub silent_cpu_fallback: bool,
}

pub struct ComputeWatchdog {
    config: WatchdogConfig,
    zero_gpu_stall_start_ms: Option<u64>,
}

impl ComputeWatchdog {
    pub fn new(config: WatchdogConfig) -> Self {
        Self {
            config,
            zero_gpu_stall_start_ms: None,
        }
    }

    /// Reads real Linux `/proc` + optional `nvidia-smi` host telemetry.
    pub fn sample_host() -> ResourceSnapshot {
        let (ram_used_pct, free_ram_gb) = read_proc_meminfo().unwrap_or((0.0, 8.0));
        let cpu_load_pct = read_proc_cpu_load_pct().unwrap_or(0.0);
        let (gpu_present, gpu_util_pct, gpu_mem_used_mb, gpu_mem_total_mb) =
            read_nvidia_smi().unwrap_or((false, 0.0, 0.0, 0.0));
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        ResourceSnapshot {
            cpu_load_pct,
            ram_used_pct,
            free_ram_gb,
            gpu_present,
            gpu_util_pct,
            gpu_mem_used_mb,
            gpu_mem_total_mb,
            timestamp_ms,
        }
    }

    /// Evaluates one telemetry snapshot against politeness caps, 0% GPU stalls, and silent CPU fallback.
    pub fn evaluate(&mut self, snap: &ResourceSnapshot, gpu_job_active: bool) -> WatchdogVerdict {
        let mut alerts = Vec::new();
        let mut interventions = Vec::new();
        let mut silent_cpu_fallback = false;
        let mut zero_gpu_stall_s = 0.0;

        if !self.config.enabled {
            return WatchdogVerdict {
                healthy: true,
                alerts,
                interventions,
                zero_gpu_stall_s,
                silent_cpu_fallback,
            };
        }

        if snap.cpu_load_pct > self.config.max_cpu_pct {
            alerts.push(format!(
                "CPU load {:.1}% exceeds cap {:.1}%",
                snap.cpu_load_pct, self.config.max_cpu_pct
            ));
            if self.config.auto_intervene {
                interventions.push("throttle_parallel_batches".to_string());
            }
        }

        if snap.ram_used_pct > self.config.max_ram_pct
            || snap.free_ram_gb < self.config.min_free_ram_gb
        {
            alerts.push(format!(
                "RAM pressure: used={:.1}% (cap {:.1}%), free={:.2}GB (min {:.2}GB)",
                snap.ram_used_pct,
                self.config.max_ram_pct,
                snap.free_ram_gb,
                self.config.min_free_ram_gb
            ));
            if self.config.auto_intervene {
                interventions.push("spill_tape_and_gc_workers".to_string());
            }
        }

        if snap.gpu_present && snap.gpu_mem_total_mb > 0.0 {
            let vram_frac = snap.gpu_mem_used_mb / snap.gpu_mem_total_mb;
            if vram_frac > self.config.max_gpu_mem_fraction {
                alerts.push(format!(
                    "GPU VRAM fraction {:.2} exceeds cap {:.2} ({:.0}/{:.0} MB)",
                    vram_frac,
                    self.config.max_gpu_mem_fraction,
                    snap.gpu_mem_used_mb,
                    snap.gpu_mem_total_mb
                ));
                if self.config.auto_intervene {
                    interventions.push("empty_cuda_cache_or_reduce_batch".to_string());
                }
            }
        }

        if gpu_job_active && snap.gpu_present {
            if snap.gpu_util_pct < 1.0 {
                let start = *self
                    .zero_gpu_stall_start_ms
                    .get_or_insert(snap.timestamp_ms);
                zero_gpu_stall_s = snap.timestamp_ms.saturating_sub(start) as f64 / 1000.0;
                if snap.cpu_load_pct > 50.0 {
                    silent_cpu_fallback = true;
                    alerts.push(format!(
                        "silent CPU fallback suspected: GPU util={:.1}% while CPU load={:.1}%",
                        snap.gpu_util_pct, snap.cpu_load_pct
                    ));
                    if self.config.auto_intervene {
                        interventions.push("abort_cpu_fallback_and_verify_cuda_device".to_string());
                    }
                }
                if zero_gpu_stall_s >= self.config.zero_gpu_stall_timeout_s {
                    alerts.push(format!(
                        "0% GPU stall persisted for {:.1}s (threshold {:.1}s)",
                        zero_gpu_stall_s, self.config.zero_gpu_stall_timeout_s
                    ));
                    if self.config.auto_intervene {
                        interventions.push("dump_stack_and_restart_stalled_gpu_worker".to_string());
                    }
                }
            } else if snap.gpu_util_pct >= 5.0 {
                // Reset stall timer cleanly on GPU recovery!
                self.zero_gpu_stall_start_ms = None;
            }
        } else {
            self.zero_gpu_stall_start_ms = None;
        }

        WatchdogVerdict {
            healthy: alerts.is_empty(),
            alerts,
            interventions,
            zero_gpu_stall_s,
            silent_cpu_fallback,
        }
    }
}

fn read_proc_meminfo() -> Option<(f64, f64)> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    let mut total_kb: f64 = 0.0;
    let mut avail_kb: f64 = 0.0;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest.split_whitespace().next()?.parse().ok()?;
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest.split_whitespace().next()?.parse().ok()?;
        }
    }
    if total_kb <= 0.0 {
        return None;
    }
    let used_pct = ((total_kb - avail_kb) / total_kb) * 100.0;
    let free_gb = avail_kb / (1024.0 * 1024.0);
    Some((used_pct.clamp(0.0, 100.0), free_gb.max(0.0)))
}

fn read_proc_cpu_load_pct() -> Option<f64> {
    let loadavg = fs::read_to_string("/proc/loadavg").ok()?;
    let load1: f64 = loadavg.split_whitespace().next()?.parse().ok()?;
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1) as f64;
    Some(((load1 / cpus) * 100.0).clamp(0.0, 400.0))
}

fn read_nvidia_smi() -> Option<(bool, f64, f64, f64)> {
    let out = Command::new("nvidia-smi")
        .args([
            "--query-gpu=utilization.gpu,memory.used,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .trim()
        .to_string();
    let parts: Vec<f64> = line
        .split(',')
        .filter_map(|s| s.trim().parse::<f64>().ok())
        .collect();
    if parts.len() < 3 {
        return None;
    }
    Some((true, parts[0], parts[1], parts[2]))
}
