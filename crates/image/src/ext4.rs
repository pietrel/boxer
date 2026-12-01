//! Unprivileged `rootfs.ext4` creation using `mkfs.ext4 -d`, guest-init injection,
//! image config persistence, and `e2fsck` verification.

use anyhow::{Context, Result, bail};
use boxer_protocol::{GUEST_IMAGE_CONFIG_PATH, GUEST_INIT_PATH, ImageConfig};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use tracing::info;

const MIN_DISK_MIB: u64 = 256;
const DEFAULT_HEADROOM_MIB: u64 = 256;

/// Prepare a staging rootfs directory for booting inside Boxer:
/// - Ensures standard mountpoint directories (`/proc`, `/sys`, `/dev`, `/dev/pts`, `/tmp`, `/etc`, `/sbin`) exist.
/// - Copies the statically-linked `guest-init` binary to `/sbin/boxer-init` (mode `0755`).
/// - Writes the initial `ImageConfig` to `/etc/boxer-image.json`.
pub fn prepare_staging_rootfs(
    staging_dir: &Path,
    guest_init_bin: &Path,
    initial_config: &ImageConfig,
) -> Result<()> {
    for rel in ["proc", "sys", "dev", "dev/pts", "tmp", "etc", "sbin", "run"] {
        let dir = staging_dir.join(rel);
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create staging dir {}", dir.display()))?;
    }
    let _ = fs::set_permissions(staging_dir.join("tmp"), fs::Permissions::from_mode(0o1777));

    // Install /sbin/boxer-init
    let init_rel = GUEST_INIT_PATH.trim_start_matches('/');
    let init_dest = staging_dir.join(init_rel);
    if let Some(parent) = init_dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(guest_init_bin, &init_dest).with_context(|| {
        format!(
            "failed to copy guest-init from {} to {}",
            guest_init_bin.display(),
            init_dest.display()
        )
    })?;
    fs::set_permissions(&init_dest, fs::Permissions::from_mode(0o755))?;

    // Write /etc/boxer-image.json
    let cfg_rel = GUEST_IMAGE_CONFIG_PATH.trim_start_matches('/');
    let cfg_dest = staging_dir.join(cfg_rel);
    let cfg_json = serde_json::to_vec_pretty(initial_config)?;
    fs::write(&cfg_dest, cfg_json)
        .with_context(|| format!("failed to write {}", cfg_dest.display()))?;

    Ok(())
}

/// Build an `ext4` filesystem image at `output_path` populated from `staging_dir`
/// without requiring root privileges (uses `mkfs.ext4 -d`).
pub fn build_ext4_image(
    staging_dir: &Path,
    output_path: &Path,
    disk_size_mib: Option<u64>,
) -> Result<u64> {
    let used_bytes = dir_disk_usage(staging_dir)?;
    let used_mib = used_bytes.div_ceil(1024 * 1024);

    let size_mib = match disk_size_mib {
        Some(explicit) => {
            if explicit < used_mib + 32 {
                bail!(
                    "requested --disk-size {explicit} MiB is too small for rootfs content ({used_mib} MiB)"
                );
            }
            explicit
        }
        None => ((used_mib * 3) / 2 + DEFAULT_HEADROOM_MIB).max(MIN_DISK_MIB),
    };

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    // Create/truncate sparse file to exact target size.
    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(output_path)
        .with_context(|| format!("failed to create ext4 image {}", output_path.display()))?;
    file.set_len(size_mib * 1024 * 1024)
        .with_context(|| format!("failed to size ext4 image to {size_mib} MiB"))?;
    drop(file);

    info!(
        "Formatting ext4 image {} ({size_mib} MiB, content ~{used_mib} MiB)...",
        output_path.display()
    );

    let output = Command::new("mkfs.ext4")
        .arg("-d")
        .arg(staging_dir)
        .arg("-F")
        .arg("-L")
        .arg("rootfs")
        .arg("-O")
        .arg("^metadata_csum_seed,^orphan_file")
        .arg(output_path)
        .output()
        .context("failed to execute mkfs.ext4 (is e2fsprogs installed?)")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!("mkfs.ext4 failed (status {}):\n{stdout}\n{stderr}", output.status);
    }

    Ok(size_mib)
}

/// Run read-only filesystem verification (`e2fsck -fn`) on an `ext4` image.
pub fn verify_ext4_image(image_path: &Path) -> Result<()> {
    let output = Command::new("e2fsck")
        .arg("-fn")
        .arg(image_path)
        .output()
        .context("failed to execute e2fsck")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "e2fsck -fn reported errors on {}:\n{stdout}\n{stderr}",
            image_path.display()
        );
    }
    Ok(())
}

fn dir_disk_usage(root: &Path) -> Result<u64> {
    let mut total: u64 = 0;
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() && !meta.file_type().is_symlink() {
                total += 4096;
                stack.push(path);
            } else {
                // Round up to 4 KiB ext4 block granularity.
                total += meta.len().div_ceil(4096).max(1) * 4096;
            }
        }
    }

    Ok(total)
}
