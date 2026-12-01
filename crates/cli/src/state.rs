//! Per-container runtime state (`meta.json`, `control.sock`, `console.log`) and daemon RPC types.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerStatus {
    Starting,
    Running,
    Stopped,
    Exited,
    Failed,
}

impl std::fmt::Display for ContainerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            ContainerStatus::Starting => "starting",
            ContainerStatus::Running => "running",
            ContainerStatus::Stopped => "stopped",
            ContainerStatus::Exited => "exited",
            ContainerStatus::Failed => "failed",
        };
        f.pad(s)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerMeta {
    pub id: String,
    pub name: String,
    pub pid: u32,
    pub rootfs: String,
    #[serde(default)]
    pub ports: Vec<String>,
    #[serde(default)]
    pub command: Vec<String>,
    pub status: ContainerStatus,
    pub created_at: u64,
    #[serde(default)]
    pub error: Option<String>,
}

/// Serialized launch configuration written by `boxer run` and consumed by `boxer __daemon`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonLaunchSpec {
    pub id: String,
    pub name: String,
    pub kernel: Option<PathBuf>,
    pub rootfs: PathBuf,
    pub memory: usize,
    pub verbose: bool,
    pub publish: Vec<String>,
    pub net_tap: Option<String>,
    pub net_sock: Option<PathBuf>,
    pub net_dgram: Option<PathBuf>,
    pub guest_ip: Option<String>,
    pub guest_gw: Option<String>,
    pub dns: Option<String>,
    pub mac: Option<String>,
    pub command: Vec<String>,
}

/// Request sent from CLI (`ps`, `exec`, `stop`) to a container's background daemon over `control.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Exec {
        argv: Vec<String>,
        env: BTreeMap<String, String>,
        workdir: String,
        attach_stdin: bool,
        #[serde(default)]
        tty: bool,
        #[serde(default)]
        cols: u16,
        #[serde(default)]
        rows: u16,
    },
    /// Raw stdin bytes carried in the binary tail.
    ExecInput,
    ExecStdinEof,
    ExecResize {
        cols: u16,
        rows: u16,
    },
    Stop,
}

/// Response sent from a container's background daemon back to the CLI over `control.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonResponse {
    Pong,
    /// Raw output bytes carried in the binary tail.
    ExecOutput {
        is_stderr: bool,
    },
    ExecExit {
        exit_code: i32,
    },
    Stopped,
    Error {
        message: String,
    },
}

/// Base directory storing container state directories (`<id>/meta.json`, `control.sock`, `console.log`).
pub fn containers_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        if !xdg.is_empty() {
            let candidate = PathBuf::from(xdg).join("boxer").join("containers");
            if fs::create_dir_all(&candidate).is_ok() {
                return candidate;
            }
        }
    }
    let uid = unsafe { libc::geteuid() };
    let fallback = PathBuf::from(format!("/tmp/boxer-{uid}/containers"));
    let _ = fs::create_dir_all(&fallback);
    fallback
}

pub fn container_dir(id: &str) -> PathBuf {
    containers_dir().join(id)
}

pub fn meta_path(id: &str) -> PathBuf {
    container_dir(id).join("meta.json")
}

pub fn launch_spec_path(id: &str) -> PathBuf {
    container_dir(id).join("launch.json")
}

pub fn control_sock_path(id: &str) -> PathBuf {
    container_dir(id).join("control.sock")
}

pub fn console_log_path(id: &str) -> PathBuf {
    container_dir(id).join("console.log")
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Generate a short, collision-resistant 8-hex-character container ID.
pub fn generate_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = u64::from(std::process::id());
    let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut x = nanos ^ (pid.wrapping_mul(0x9E37_79B9_7F4A_7C15)) ^ seq.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    format!("{:08x}", (x as u32))
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn save_meta(meta: &ContainerMeta) -> Result<()> {
    let dir = container_dir(&meta.id);
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create container state dir {}", dir.display()))?;
    let path = meta_path(&meta.id);
    let tmp = dir.join(format!("meta.json.tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(meta)?;
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

pub fn load_meta(id: &str) -> Result<ContainerMeta> {
    let path = meta_path(id);
    let bytes = fs::read(&path)
        .with_context(|| format!("failed to read container metadata {}", path.display()))?;
    let meta: ContainerMeta = serde_json::from_slice(&bytes)?;
    Ok(meta)
}

/// List all containers (refreshing status if a daemon PID is no longer alive), sorted newest first.
pub fn list_containers() -> Result<Vec<ContainerMeta>> {
    let root = containers_dir();
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(&root) else {
        return Ok(out);
    };

    for entry in entries.flatten() {
        let path = entry.path().join("meta.json");
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(mut meta) = serde_json::from_slice::<ContainerMeta>(&bytes) else {
            continue;
        };

        if matches!(
            meta.status,
            ContainerStatus::Running | ContainerStatus::Starting
        ) && !is_pid_alive(meta.pid)
        {
            meta.status = ContainerStatus::Exited;
            let _ = save_meta(&meta);
            let _ = fs::remove_file(control_sock_path(&meta.id));
        }

        out.push(meta);
    }

    out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.id.cmp(&b.id)));
    Ok(out)
}

/// Resolve a container by exact name, exact ID, or unique ID prefix.
/// If `only_running` is true, prefers/restricts matches to running containers.
pub fn resolve_container(target: &str, only_running: bool) -> Result<ContainerMeta> {
    let all = list_containers()?;
    let candidates: Vec<ContainerMeta> = if only_running {
        all.into_iter()
            .filter(|c| c.status == ContainerStatus::Running)
            .collect()
    } else {
        all
    };

    // 1. Exact ID or exact name match
    if let Some(m) = candidates.iter().find(|c| c.id == target || c.name == target) {
        return Ok(m.clone());
    }

    // 2. Unique ID prefix match
    let prefix_matches: Vec<&ContainerMeta> = candidates
        .iter()
        .filter(|c| c.id.starts_with(target))
        .collect();

    match prefix_matches.len() {
        1 => Ok(prefix_matches[0].clone()),
        0 => {
            if only_running {
                bail!("no running container matching '{target}' (use `boxer ps -a` to inspect all containers)")
            } else {
                bail!("no container matching '{target}'")
            }
        }
        _ => bail!("ambiguous container prefix '{target}'; specify a longer ID or full name"),
    }
}

/// Check that neither the requested name nor the canonical rootfs path is currently held by a running container.
pub fn validate_new_container(name: &str, canonical_rootfs: &Path) -> Result<()> {
    let rootfs_str = canonical_rootfs.to_string_lossy();
    for existing in list_containers()? {
        if matches!(
            existing.status,
            ContainerStatus::Running | ContainerStatus::Starting
        ) {
            if existing.name == name {
                bail!(
                    "container name '{name}' is already in use by running container {}",
                    existing.id
                );
            }
            if existing.rootfs == rootfs_str {
                bail!(
                    "rootfs '{}' is already in use by running container {} ('{}'); stop it first or use a separate rootfs copy",
                    rootfs_str,
                    existing.id,
                    existing.name
                );
            }
        }
    }
    Ok(())
}
