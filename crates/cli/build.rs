//! Build script for `boxer` CLI:
//! Ensures an uncompressed `x86_64` Linux `vmlinux` kernel exists (reusing an existing one
//! or building it via `scripts/build-kernel.sh`), then gzip-compresses it into
//! `$OUT_DIR/vmlinux.gz` so the `boxer` binary embeds it via `include_bytes!`.

use flate2::Compression;
use flate2::write::GzEncoder;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("crates/cli must live under <workspace>/crates/cli")
        .to_path_buf();

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let kernel_config = workspace_root.join("kernel/microvm-x86_64.config");
    let build_script = workspace_root.join("scripts/build-kernel.sh");

    println!("cargo:rerun-if-env-changed=BOXER_VMLINUX");
    println!("cargo:rerun-if-env-changed=KERNEL_VERSION");
    println!("cargo:rerun-if-changed={}", kernel_config.display());
    println!("cargo:rerun-if-changed={}", build_script.display());

    let vmlinux_path = resolve_or_build_vmlinux(&workspace_root, &build_script);
    println!("cargo:rerun-if-changed={}", vmlinux_path.display());

    compress_if_needed(&vmlinux_path, &out_dir);
}

fn resolve_or_build_vmlinux(workspace_root: &Path, build_script: &Path) -> PathBuf {
    // 1. Explicit override via BOXER_VMLINUX env var.
    if let Ok(explicit) = env::var("BOXER_VMLINUX") {
        if !explicit.is_empty() {
            let p = PathBuf::from(&explicit);
            if p.is_file() {
                return p;
            }
            panic!(
                "BOXER_VMLINUX is set to '{}' but that file does not exist",
                p.display()
            );
        }
    }

    // 2. Existing vmlinux at workspace root or target/vmlinux.
    let root_vmlinux = workspace_root.join("vmlinux");
    if root_vmlinux.is_file() {
        return root_vmlinux;
    }

    let target_vmlinux = workspace_root.join("target/vmlinux");
    if target_vmlinux.is_file() {
        return target_vmlinux;
    }

    // 3. Not found: build minimal uncompressed vmlinux automatically via scripts/build-kernel.sh.
    println!(
        "cargo:warning=vmlinux not found; building minimal Linux kernel into {} via {}",
        target_vmlinux.display(),
        build_script.display()
    );

    let output = Command::new("bash")
        .arg(build_script)
        .arg(&target_vmlinux)
        .output()
        .unwrap_or_else(|e| {
            panic!(
                "failed to launch kernel build script '{}': {e}",
                build_script.display()
            )
        });

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!(
            "scripts/build-kernel.sh failed with status {}:\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
            output.status
        );
    }

    if !target_vmlinux.is_file() {
        panic!(
            "scripts/build-kernel.sh exited successfully but '{}' was not created",
            target_vmlinux.display()
        );
    }

    target_vmlinux
}

fn compress_if_needed(vmlinux_path: &Path, out_dir: &Path) {
    let meta = fs::metadata(vmlinux_path)
        .unwrap_or_else(|e| panic!("failed to stat '{}': {e}", vmlinux_path.display()));

    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| format!("{}.{}", d.as_secs(), d.subsec_nanos()))
        .unwrap_or_else(|| "0".to_string());
    let stamp = format!("{}|{}|{}", vmlinux_path.display(), meta.len(), mtime);

    let gz_path = out_dir.join("vmlinux.gz");
    let stamp_path = out_dir.join("vmlinux.stamp");

    if gz_path.is_file() {
        if let Ok(existing) = fs::read_to_string(&stamp_path) {
            if existing == stamp {
                return;
            }
        }
    }

    let tmp_path = out_dir.join("vmlinux.gz.tmp");
    {
        let src = File::open(vmlinux_path)
            .unwrap_or_else(|e| panic!("failed to open '{}': {e}", vmlinux_path.display()));
        let dst = File::create(&tmp_path)
            .unwrap_or_else(|e| panic!("failed to create '{}': {e}", tmp_path.display()));
        let mut reader = BufReader::new(src);
        let mut encoder = GzEncoder::new(BufWriter::new(dst), Compression::default());
        io::copy(&mut reader, &mut encoder).expect("failed to gzip-compress vmlinux");
        encoder.finish().expect("failed to finalize vmlinux.gz");
    }

    fs::rename(&tmp_path, &gz_path).expect("failed to move vmlinux.gz into OUT_DIR");
    fs::write(&stamp_path, stamp).expect("failed to write vmlinux.stamp");
}
