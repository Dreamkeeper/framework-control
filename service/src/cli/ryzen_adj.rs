use crate::cli::ryzen_adj_parser::{self, RyzenAdjInfo};
use crate::types::{PowerCapabilities, PowerProfile, PowerState, RyzenAdjStatus};
use crate::utils::global_cache;
use crate::utils::{download as dl, github as gh};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::process::Command;
use tracing::info;
use which::which;

pub type RyzenAdjState = Arc<tokio::sync::RwLock<Result<RyzenAdj, RyzenAdjStatus>>>;

/// Thin wrapper around the `ryzenadj` CLI.
/// Resolves the binary path once and provides async helpers to run commands.
#[derive(Clone)]
pub struct RyzenAdj {
    pub(crate) path: String,
    pub status: RyzenAdjStatus,
    suspect: Arc<AtomicBool>,
}

impl RyzenAdj {
    pub async fn new() -> Result<Self, RyzenAdjStatus> {
        let path = resolve_ryzenadj().await.map_err(|_| RyzenAdjStatus::Missing)?;
        let status = super::ryzen_adj_deps::inspect(std::path::Path::new(&path));
        if !matches!(status, RyzenAdjStatus::Ready | RyzenAdjStatus::PawnioReady) {
            return Err(status);
        }
        let cli = Self {
            path,
            status,
            suspect: Arc::default(),
        };
        // A replaced executable must prove it can read the CPU, even during the old cache TTL.
        global_cache::invalidate("ryzenadj.info").await;
        cli.info_with_error_cache(false).await.map_err(|e| {
            tracing::debug!("ryzenadj probe failed: {e}");
            RyzenAdjStatus::ProbeFailed
        })?;
        Ok(cli)
    }

    pub fn needs_probe(&self) -> bool {
        self.suspect.load(Ordering::Relaxed)
    }

    /// Set TDP by applying stapm/fast/slow limits equally (expects watts)
    pub async fn set_tdp_watts(&self, watts: u32) -> Result<(), String> {
        let mw = watts.saturating_mul(1000).to_string();
        let _ = self
            .run(&["--stapm-limit", &mw, "--fast-limit", &mw, "--slow-limit", &mw])
            .await?;
        global_cache::invalidate("ryzenadj.info").await;
        Ok(())
    }

    /// Set thermal limit (Tctl) in degrees Celsius
    pub async fn set_thermal_limit_c(&self, celsius: u32) -> Result<(), String> {
        let _ = self.run(&["--tctl-temp", &celsius.to_string()]).await?;
        global_cache::invalidate("ryzenadj.info").await;
        Ok(())
    }

    /// Get parsed info from ryzenadj `--info` output
    pub async fn info(&self) -> Result<RyzenAdjInfo, String> {
        self.info_with_error_cache(true).await
    }

    /// Variant of `info` that allows callers to opt out of error caching.
    /// Useful for validation flows after install where we want fresh attempts
    async fn info_with_error_cache(&self, cache_errors: bool) -> Result<RyzenAdjInfo, String> {
        const INFO_TTL: Duration = Duration::from_secs(15);
        global_cache::cache_get_or_update("ryzenadj.info", INFO_TTL, cache_errors, || async {
            let raw = self.run(&["--info"]).await?;
            let info = ryzen_adj_parser::parse_info(&raw);
            if self.status == RyzenAdjStatus::PawnioReady && !has_limits(&info) {
                self.suspect.store(true, Ordering::Relaxed);
                return Err("PawnIO returned no power limits".to_string());
            }
            Ok(info)
        })
        .await
    }

    /// Get capabilities (what RyzenAdj supports)
    pub fn get_capabilities(&self) -> PowerCapabilities {
        PowerCapabilities {
            supports_tdp: true,
            supports_thermal: true,
            supports_epp: false,
            supports_governor: false,
            supports_frequency_limits: false,
            available_epp_preferences: None,
            available_governors: None,
            frequency_min_mhz: None,
            frequency_max_mhz: None,
            tdp_min_watts: Some(5),
            tdp_max_watts: Some(145),
        }
    }

    /// Get current power state
    pub async fn get_state(&self) -> Result<PowerState, String> {
        let info = self.info().await?;
        Ok(PowerState {
            tdp_limit_watts: info.tdp_watts,
            thermal_limit_c: info.thermal_limit_c,
            epp_preference: None,
            governor: None,
            min_freq_mhz: None,
            max_freq_mhz: None,
        })
    }

    /// Apply a power profile (uses TDP and thermal fields, ignores Linux-specific fields)
    pub async fn apply_profile(&self, profile: &PowerProfile) -> Result<(), String> {
        if let Some(tdp) = &profile.tdp_watts {
            if tdp.enabled && tdp.value > 0 {
                self.set_tdp_watts(tdp.value).await?;
            }
        }

        if let Some(thermal) = &profile.thermal_limit_c {
            if thermal.enabled && thermal.value > 0 {
                self.set_thermal_limit_c(thermal.value).await?;
            }
        }

        Ok(())
    }

    async fn run(&self, args: &[&str]) -> Result<String, String> {
        let result = self.execute(args).await;
        if result.is_err() {
            self.suspect.store(true, Ordering::Relaxed);
        }
        result
    }

    async fn execute(&self, args: &[&str]) -> Result<String, String> {
        use tokio::time::{timeout, Duration};
        let args: Vec<&str> = {
            let mut v: Vec<&str> = args.to_vec();
            let has_dump = v.iter().any(|a| a.eq_ignore_ascii_case("--dump-table"));
            if !has_dump {
                v.push("--dump-table");
            }
            v
        };
        let child = Command::new(&self.path)
            .args(&args)
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn failed: {e}"))?;
        let output = timeout(Duration::from_secs(60), child.wait_with_output())
            .await
            .map_err(|_| "ryzenadj timed out".to_string())
            .and_then(|res| res.map_err(|e| format!("wait failed: {e}")))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        } else {
            Err(format!(
                "exit {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ))
        }
    }
}

fn has_limits(info: &RyzenAdjInfo) -> bool {
    info.thermal_limit_c.is_some_and(|v| v > 0) || info.tdp_watts.is_some_and(|v| v > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pawnio_probe_requires_a_limit_not_just_a_temperature() {
        let sample = "| THM VALUE CORE      |    79.984 |                    |";
        assert!(!has_limits(&ryzen_adj_parser::parse_info(sample)));
        assert!(!has_limits(&ryzen_adj_parser::parse_info("")));
        assert!(has_limits(&ryzen_adj_parser::parse_info(
            "| THM LIMIT CORE      |    80.000 | tctl-temp          |"
        )));
        assert!(has_limits(&ryzen_adj_parser::parse_info(
            "| STAPM LIMIT         |    28.000 | stapm-limit        |"
        )));
    }
}

async fn resolve_ryzenadj() -> Result<String, String> {
    if let Some(dir) = crate::utils::fs::tools_dir() {
        let candidate = if cfg!(windows) {
            dir.join("ryzenadj/ryzenadj.exe")
        } else {
            dir.join("ryzenadj/ryzenadj")
        };
        if candidate.exists() {
            if let Some(s) = candidate.to_str() {
                return Ok(s.to_string());
            }
        }
        // Also allow a root-level binary in the tools directory
        let root_candidate = if cfg!(windows) {
            dir.join("ryzenadj.exe")
        } else {
            dir.join("ryzenadj")
        };
        if root_candidate.exists() {
            if let Some(s) = root_candidate.to_str() {
                return Ok(s.to_string());
            }
        }
    }

    if let Ok(p) = which("ryzenadj") {
        return Ok(p.to_string_lossy().to_string());
    }
    if let Ok(p) = which("ryzenadj.exe") {
        return Ok(p.to_string_lossy().to_string());
    }

    Err("ryzenadj not found".into())
}

/// Fallback: direct download of ryzenadj from GitHub Releases (Windows/Linux)
pub async fn attempt_install_via_direct_download() -> Result<(), String> {
    let base_dir = match crate::utils::fs::tools_dir() {
        Some(p) => p,
        None => return Err("could not resolve tools directory for direct download".into()),
    };
    #[cfg(target_os = "windows")]
    let ext: &str = ".exe";
    #[cfg(target_os = "linux")]
    let ext: &str = "";
    let filename = format!("ryzenadj{}", ext);

    // Try to find a direct .exe (Windows) or bare binary asset
    let url = gh::get_release("FlyGoat", "RyzenAdj", None, &[filename.as_str()])
        .await
        .map_err(|e| format!("failed to resolve ryzenadj asset: {e}"))?
        .ok_or_else(|| "ryzenadj asset not found in latest release".to_string())?;
    info!(
        "Attempting direct download of ryzenadj into '{}' from '{}'",
        base_dir.to_string_lossy(),
        url
    );
    let final_path = dl::download_to_path(&url, &base_dir.to_string_lossy().to_string()).await?;

    if let Ok(meta) = std::fs::metadata(&final_path) {
        info!("ryzenadj downloaded size: {} bytes", meta.len());
    }
    // If we extracted a directory, normalize its name to a stable folder: "ryzenadj"
    let final_p = std::path::Path::new(&final_path);
    if final_p.is_dir() {
        let stable_dir = base_dir.join("ryzenadj");
        if stable_dir != final_p {
            if stable_dir.exists() {
                info!(
                    "existing ryzenadj dir found at '{}', merging new contents",
                    stable_dir.to_string_lossy()
                );
                crate::utils::fs::copy_dir_replace(&final_p, &stable_dir);
                // Best-effort cleanup of temporary extracted directory
                let _ = std::fs::remove_dir_all(&final_p);
            } else {
                std::fs::rename(&final_p, &stable_dir)
                    .map_err(|e| format!("failed to move install dir into stable location: {e}"))?;
            }
        }
    }
    Ok(())
}

/// Remove any ryzenadj artifacts that we may have downloaded into the tools directory.
/// This targets both a nested `ryzenadj/` directory and a root-level `ryzenadj(.exe)` file.
pub async fn remove_installed_files() -> Result<(), String> {
    let base_dir = match crate::utils::fs::tools_dir() {
        Some(p) => p,
        None => return Err("could not resolve tools directory for uninstall".into()),
    };

    // Remove nested ryzenadj directory if present
    let nested_dir = base_dir.join("ryzenadj");
    if nested_dir.exists() {
        if let Err(e) = std::fs::remove_dir_all(&nested_dir) {
            return Err(format!("failed to remove ryzenadj dir: {e}"));
        }
    }

    // Remove root-level binary if present (Windows: .exe, others: no extension)
    let root_bin = if cfg!(windows) {
        base_dir.join("ryzenadj.exe")
    } else {
        base_dir.join("ryzenadj")
    };
    if root_bin.exists() {
        if let Err(e) = std::fs::remove_file(&root_bin) {
            return Err(format!("failed to remove ryzenadj binary: {e}"));
        }
    }

    Ok(())
}
