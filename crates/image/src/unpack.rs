//! OCI tar/gzip layer unpacker with `.wh.*` whiteout and `.wh..wh..opq` opaque directory support.

use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use tar::{Archive, EntryType};
use tracing::debug;

const WHITEOUT_PREFIX: &str = ".wh.";
const OPAQUE_WHITEOUT: &str = ".wh..wh..opq";

/// Unpack an ordered list of OCI layer archives (gzip-compressed or raw tar) into `dest_root`.
pub fn unpack_layers(layer_paths: &[PathBuf], dest_root: &Path) -> Result<()> {
    fs::create_dir_all(dest_root)
        .with_context(|| format!("failed to create staging root {}", dest_root.display()))?;

    for (idx, layer_path) in layer_paths.iter().enumerate() {
        debug!("Unpacking layer {idx}: {}", layer_path.display());
        unpack_single_layer(layer_path, dest_root)
            .with_context(|| format!("failed to unpack layer {}", layer_path.display()))?;
    }

    Ok(())
}

/// Unpack a single tar or tar.gz layer into `dest_root`.
pub fn unpack_single_layer(layer_path: &Path, dest_root: &Path) -> Result<()> {
    let mut file = File::open(layer_path)
        .with_context(|| format!("failed to open layer {}", layer_path.display()))?;

    let mut magic = [0u8; 2];
    let n = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;

    let is_gzip = n == 2 && magic == [0x1f, 0x8b];

    if is_gzip {
        let decoder = GzDecoder::new(BufReader::new(file));
        let mut archive = Archive::new(decoder);
        extract_archive(&mut archive, dest_root)
    } else {
        let mut archive = Archive::new(BufReader::new(file));
        extract_archive(&mut archive, dest_root)
    }
}

fn extract_archive<R: Read>(archive: &mut Archive<R>, dest_root: &Path) -> Result<()> {
    // Store deferred directory permissions so read-only directories don't block extracting children.
    let mut deferred_dir_modes: Vec<(PathBuf, u32)> = Vec::new();

    for entry_res in archive.entries().context("failed to read tar entries")? {
        let mut entry = entry_res.context("failed to read tar entry")?;
        let raw_path = entry.path().context("failed to read tar entry path")?.into_owned();
        let Some(rel_path) = sanitize_relative_path(&raw_path) else {
            continue;
        };

        // Handle OCI whiteouts before creating entries.
        if let Some(file_name) = rel_path.file_name().and_then(|s| s.to_str()) {
            let parent_rel = rel_path.parent().unwrap_or_else(|| Path::new(""));
            let parent_abs = dest_root.join(parent_rel);

            if file_name == OPAQUE_WHITEOUT {
                clear_directory(&parent_abs)?;
                continue;
            }
            if let Some(target_name) = file_name.strip_prefix(WHITEOUT_PREFIX) {
                let target_path = parent_abs.join(target_name);
                remove_path_if_exists(&target_path)?;
                continue;
            }
        }

        let target_path = dest_root.join(&rel_path);
        let entry_type = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o644) & 0o7777;

        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }

        match entry_type {
            EntryType::Directory => {
                if target_path.symlink_metadata().is_ok() && !target_path.is_dir() {
                    remove_path_if_exists(&target_path)?;
                }
                fs::create_dir_all(&target_path)?;
                // Ensure owner rwx while unpacking; restore real mode after extraction.
                let _ = fs::set_permissions(&target_path, fs::Permissions::from_mode(0o755));
                deferred_dir_modes.push((target_path, mode));
            }
            EntryType::Regular | EntryType::Continuous => {
                remove_path_if_exists(&target_path)?;
                let mut out = File::create(&target_path).with_context(|| {
                    format!("failed to create regular file {}", target_path.display())
                })?;
                std::io::copy(&mut entry, &mut out)?;
                // Strip setuid/setgid only if needed? Keep standard perms; mkfs.ext4 -d preserves them.
                let _ = fs::set_permissions(&target_path, fs::Permissions::from_mode(mode));
            }
            EntryType::Symlink => {
                if let Some(link_name) = entry.link_name()? {
                    remove_path_if_exists(&target_path)?;
                    symlink(link_name.as_ref(), &target_path).with_context(|| {
                        format!(
                            "failed to create symlink {} -> {}",
                            target_path.display(),
                            link_name.display()
                        )
                    })?;
                }
            }
            EntryType::Link => {
                if let Some(link_name) = entry.link_name()? {
                    if let Some(rel_link) = sanitize_relative_path(link_name.as_ref()) {
                        let link_target = dest_root.join(rel_link);
                        remove_path_if_exists(&target_path)?;
                        if link_target.exists() {
                            fs::hard_link(&link_target, &target_path).with_context(|| {
                                format!(
                                    "failed to hardlink {} -> {}",
                                    target_path.display(),
                                    link_target.display()
                                )
                            })?;
                        }
                    }
                }
            }
            // Device nodes / FIFOs cannot be created unprivileged on host tmpfs/ext4;
            // devtmpfs inside the guest microVM populates /dev automatically at boot.
            EntryType::Char | EntryType::Block | EntryType::Fifo => {
                debug!("Skipping special entry {:?}: {}", entry_type, rel_path.display());
            }
            _ => {}
        }
    }

    // Apply directory modes deepest-first.
    for (dir_path, mode) in deferred_dir_modes.into_iter().rev() {
        let _ = fs::set_permissions(&dir_path, fs::Permissions::from_mode(mode));
    }

    Ok(())
}

/// Sanitize a tar entry path so it is strictly relative and cannot escape `dest_root`.
fn sanitize_relative_path(path: &Path) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::ParentDir => {
                clean.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn clear_directory(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        remove_path_if_exists(&entry.path())?;
    }
    Ok(())
}

fn remove_path_if_exists(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
