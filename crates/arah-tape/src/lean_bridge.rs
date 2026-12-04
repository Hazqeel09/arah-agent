//! Multi-toolchain Lean 4 verifier backend:
//! - Resolves installed `~/.elan/toolchains/*/bin/{lean,lake}` directly so missing
//!   global `elan default` never blocks formal proof checking.
//! - Executes `lean` on theorem code with `#print axioms <theorem_name>`.
//! - Enforces zero `sorryAx` and restricts axioms strictly to
//!   `["propext", "Classical.choice", "Quot.sound"]`.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use arah_types::{ArahError, Result};

use crate::ir::{VerificationLevel, VerificationReceipt};

pub const ALLOWED_AXIOMS: &[&str] = &["propext", "Classical.choice", "Quot.sound"];
pub const LEAN_VERIFY_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeanToolchainInfo {
    pub lean_bin: PathBuf,
    pub lake_bin: Option<PathBuf>,
    pub version_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeanCheckReport {
    pub passed: bool,
    pub toolchain: String,
    pub axioms: Vec<String>,
    pub forbidden_axioms: Vec<String>,
    pub stdout: String,
    pub stderr: String,
}

/// Discovers an executable Lean 4 toolchain, prioritizing `~/.elan/toolchains/*/bin/lean`
/// (matching `preferred_pin` if supplied, else choosing the highest version label).
pub fn find_lean_toolchain(preferred_pin: Option<&str>) -> Option<LeanToolchainInfo> {
    let mut candidates: Vec<(String, PathBuf, Option<PathBuf>)> = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let toolchains_dir = Path::new(&home).join(".elan").join("toolchains");
        if let Ok(entries) = fs::read_dir(toolchains_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let lean_bin = entry.path().join("bin").join("lean");
                if lean_bin.is_file() {
                    let lake_bin = entry.path().join("bin").join("lake");
                    let lake_opt = if lake_bin.is_file() {
                        Some(lake_bin)
                    } else {
                        None
                    };
                    candidates.push((name, lean_bin, lake_opt));
                }
            }
        }
    }

    candidates.sort_by(|a, b| a.0.cmp(&b.0));

    if let Some(pin) = preferred_pin.filter(|s| !s.trim().is_empty())
        && let Some((name, lean_bin, lake_bin)) =
            candidates.iter().rev().find(|(n, _, _)| n.contains(pin))
    {
        return Some(LeanToolchainInfo {
            lean_bin: lean_bin.clone(),
            lake_bin: lake_bin.clone(),
            version_label: name.clone(),
        });
    }

    if let Some((name, lean_bin, lake_bin)) = candidates.last() {
        return Some(LeanToolchainInfo {
            lean_bin: lean_bin.clone(),
            lake_bin: lake_bin.clone(),
            version_label: name.clone(),
        });
    }

    // Fallback to PATH if `lean --version` succeeds directly
    if let Ok(out) = Command::new("lean").arg("--version").output()
        && out.status.success()
    {
        let label = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Some(LeanToolchainInfo {
            lean_bin: PathBuf::from("lean"),
            lake_bin: Some(PathBuf::from("lake")),
            version_label: label,
        });
    }

    None
}

#[derive(Debug, Clone)]
pub struct LeanVerifierBackend {
    pub preferred_pin: Option<String>,
}

impl Default for LeanVerifierBackend {
    fn default() -> Self {
        Self::new(None)
    }
}

impl LeanVerifierBackend {
    pub fn new(preferred_pin: Option<String>) -> Self {
        Self { preferred_pin }
    }

    pub fn resolve_toolchain(&self) -> Option<LeanToolchainInfo> {
        find_lean_toolchain(self.preferred_pin.as_deref())
    }

    pub fn verify_source(&self, lean_code: &str, theorem_name: &str) -> Result<LeanCheckReport> {
        if !is_valid_lean_ident(theorem_name) {
            return Err(ArahError::Security(format!(
                "invalid Lean theorem identifier '{theorem_name}'"
            )));
        }
        let tc = self.resolve_toolchain().ok_or_else(|| {
            ArahError::Tape(format!(
                "no executable Lean 4 toolchain found (preferred_pin={:?})",
                self.preferred_pin
            ))
        })?;

        let tmp = TempDir::new()?;
        let file_path = tmp.path().join("CheckTheorem.lean");
        let mut full_src = lean_code.to_string();
        if !full_src.ends_with('\n') {
            full_src.push('\n');
        }
        // Always append a fresh trailing `#print axioms <theorem_name>` unconditionally so an
        // attacker cannot spoof the check with an earlier `#eval IO.println` or comment!
        let print_directive = format!("#print axioms {theorem_name}\n");
        full_src.push_str(&print_directive);
        fs::write(&file_path, &full_src)?;

        let mut child = Command::new(&tc.lean_bin)
            .arg(&file_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let deadline = Instant::now() + Duration::from_secs(LEAN_VERIFY_TIMEOUT_SECS);
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ArahError::Tape(format!(
                    "Lean 4 verification timed out after {LEAN_VERIFY_TIMEOUT_SECS}s for '{theorem_name}'"
                )));
            }
            std::thread::sleep(Duration::from_millis(20));
        };

        let mut stdout = String::new();
        let mut stderr = String::new();
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_string(&mut stdout);
        }
        if let Some(mut err) = child.stderr.take() {
            let _ = err.read_to_string(&mut stderr);
        }
        let combined = format!("{stdout}\n{stderr}");

        let (found_axiom_line, axioms) = parse_print_axioms(&combined, theorem_name);
        let mut forbidden: Vec<String> = axioms
            .iter()
            .filter(|ax| !ALLOWED_AXIOMS.contains(&ax.as_str()))
            .cloned()
            .collect();

        if (combined.contains("sorryAx") || combined.contains("declaration uses 'sorry'"))
            && !forbidden.iter().any(|a| a == "sorryAx")
        {
            forbidden.push("sorryAx".to_string());
        }

        let passed = status.success() && found_axiom_line && forbidden.is_empty();
        Ok(LeanCheckReport {
            passed,
            toolchain: tc.version_label,
            axioms,
            forbidden_axioms: forbidden,
            stdout,
            stderr,
        })
    }

    /// Promotes a passing structural/heuristic receipt to [`VerificationLevel::Formal`]
    /// only when the Lean 4 theorem compiles cleanly with allowed axioms and zero `sorry`.
    pub fn promote_receipt(
        &self,
        receipt: &mut VerificationReceipt,
        lean_code: &str,
        theorem_name: &str,
    ) -> Result<LeanCheckReport> {
        let report = self.verify_source(lean_code, theorem_name)?;
        receipt.lean_toolchain = Some(report.toolchain.clone());
        receipt.lean_axioms = report.axioms.clone();
        if receipt.passed && report.passed {
            receipt.level = VerificationLevel::Formal;
        } else if !report.passed {
            receipt.passed = false;
            receipt.violations.push(format!(
                "Lean 4 formal check failed for '{theorem_name}' (forbidden_axioms={:?})",
                report.forbidden_axioms
            ));
        }
        Ok(report)
    }
}

fn is_valid_lean_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() && first != '_' {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '\''))
}

/// Scans in REVERSE so we inspect the REAL trailing `#print axioms <theorem_name>` emitted by
/// Lean's kernel rather than any spoofed earlier `#eval IO.println` output!
fn parse_print_axioms(output: &str, theorem_name: &str) -> (bool, Vec<String>) {
    let target_prefix = format!("'{theorem_name}'");
    for line in output.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with(&target_prefix) {
            continue;
        }
        if trimmed.contains("does not depend on any axioms") {
            return (true, Vec::new());
        }
        if let Some((_, rhs)) = trimmed.split_once("depends on axioms:") {
            let cleaned = rhs
                .trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim();
            let axioms: Vec<String> = cleaned
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            return (true, axioms);
        }
    }
    (false, Vec::new())
}
