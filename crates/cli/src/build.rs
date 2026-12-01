//! `boxer build`: parse Dockerfile, pull OCI base image, create initial `rootfs.ext4`,
//! boot custom KVM microVM, execute instructions over VirtIO-Console RPC, and persist disk.

use crate::common::{NetArgs, locate_guest_init, resolve_kernel};
use anyhow::{Context, Result, bail};
use boxer_dockerfile::{
    BuildStep, compile_build_plan, parse_dockerfile, resolve_base_image, resolve_guest_path,
};
use boxer_image::{
    build_ext4_image, default_cache_dir, prepare_staging_rootfs, pull_oci_image, unpack_layers,
    verify_ext4_image,
};
use boxer_protocol::{
    COPY_CHUNK_SIZE, GUEST_INIT_PATH, GuestEvent, HostRequest, read_frame, write_frame,
};
use boxer_vmm::{MicroVm, VmConfig};
use clap::Args;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;
use tracing::info;

#[derive(Debug, Args)]
pub struct BuildArgs {
    /// Build context directory containing the Dockerfile and files for COPY.
    #[arg(default_value = ".")]
    pub context: PathBuf,

    /// Path to Dockerfile (defaults to <CONTEXT>/Dockerfile).
    #[arg(short = 'f', long = "file")]
    pub dockerfile: Option<PathBuf>,

    /// Optional path to an external uncompressed x86_64 ELF Linux kernel (`vmlinux`).
    /// Uses the kernel embedded inside the `boxer` binary if omitted.
    #[arg(long)]
    pub kernel: Option<PathBuf>,

    /// Output path for the persisted `rootfs.ext4` image.
    #[arg(short = 'o', long = "output", default_value = "rootfs.ext4")]
    pub output: PathBuf,

    /// Guest RAM in MiB.
    #[arg(long, default_value_t = 512)]
    pub memory: usize,

    /// Optional explicit rootfs.ext4 size in MiB (auto-sized with headroom if omitted).
    #[arg(long)]
    pub disk_size: Option<u64>,

    /// Path to statically-linked `boxer-init` binary (auto-detected if omitted).
    #[arg(long)]
    pub guest_init: Option<PathBuf>,

    /// Local directory for caching pulled OCI blobs.
    #[arg(long)]
    pub cache_dir: Option<PathBuf>,

    /// Build-time ARG overrides (`KEY=VALUE`, repeatable).
    #[arg(long = "build-arg")]
    pub build_args: Vec<String>,

    /// Stream guest kernel serial console (`ttyS0`) output to host stderr.
    #[arg(short = 'v', long)]
    pub verbose: bool,

    #[command(flatten)]
    pub net: NetArgs,
}

pub async fn execute_build(args: BuildArgs) -> Result<()> {
    let context_dir = fs::canonicalize(&args.context).with_context(|| {
        format!(
            "build context '{}' does not exist",
            args.context.display()
        )
    })?;

    let dockerfile_path = args
        .dockerfile
        .clone()
        .unwrap_or_else(|| context_dir.join("Dockerfile"));

    let dockerfile_text = fs::read_to_string(&dockerfile_path)
        .with_context(|| format!("failed to read Dockerfile '{}'", dockerfile_path.display()))?;

    let dockerfile = parse_dockerfile(&dockerfile_text)
        .with_context(|| format!("failed to parse '{}'", dockerfile_path.display()))?;

    let cli_build_args = parse_build_args(&args.build_args)?;
    let base_image = resolve_base_image(&dockerfile, &cli_build_args)?;

    let guest_init_path = locate_guest_init(args.guest_init.as_deref())?;
    let cache_dir = args.cache_dir.clone().unwrap_or_else(default_cache_dir);

    eprintln!("==> [1/4] Pulling base image {base_image}");
    let pulled = pull_oci_image(&base_image, &cache_dir).await?;
    let plan = compile_build_plan(&dockerfile, pulled.config.clone(), &cli_build_args)?;

    eprintln!(
        "==> [2/4] Materializing initial rootfs.ext4 from {} layer(s)",
        pulled.layer_paths.len()
    );
    let staging = TempDir::new().context("failed to create staging tempdir")?;
    unpack_layers(&pulled.layer_paths, staging.path())?;
    prepare_staging_rootfs(staging.path(), &guest_init_path, &pulled.config)?;
    let size_mib = build_ext4_image(staging.path(), &args.output, args.disk_size)?;
    drop(staging);
    eprintln!(
        "    Created {} ({size_mib} MiB)",
        args.output.display()
    );

    eprintln!(
        "==> [3/4] Booting custom KVM microVM ({} MiB RAM) to execute {} build step(s)",
        args.memory,
        plan.steps.len()
    );

    let kernel = resolve_kernel(args.kernel.as_deref())?;
    let mut vm_cfg = VmConfig::with_kernel(kernel);
    vm_cfg.rootfs_path = Some(args.output.clone());
    vm_cfg.memory_mib = args.memory;
    vm_cfg.enable_console_rpc = true;
    vm_cfg.net = args.net.to_virtio_net_config()?;
    vm_cfg.extra_cmdline = vec![
        format!("init={GUEST_INIT_PATH}"),
        "boxer.mode=build".to_string(),
    ];
    vm_cfg.extra_cmdline.extend(args.net.guest_cmdline_args());
    if args.verbose {
        vm_cfg.serial_out = Some(Box::new(io::stderr()));
    }

    let (vm, rpc_opt) = MicroVm::build(vm_cfg)?;
    let mut rpc = rpc_opt.context("VirtIO-Console RPC stream missing")?;
    rpc.set_read_timeout(Some(Duration::from_secs(60)))?;
    rpc.set_write_timeout(Some(Duration::from_secs(60)))?;

    let stop_handle = vm.stop_handle();
    let vm_thread = std::thread::Builder::new()
        .name("boxer-vm".into())
        .spawn(move || vm.run())
        .context("failed to spawn VM execution thread")?;

    let build_result = drive_build_rpc(&mut rpc, &context_dir, &plan);

    // If RPC failed before clean shutdown, ask VM to stop.
    if build_result.is_err() {
        stop_handle.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    drop(rpc);

    let vm_exit = vm_thread
        .join()
        .map_err(|_| anyhow::anyhow!("VM thread panicked"))??;

    if let Err(err) = build_result {
        let serial_tail = tail_lines(&vm_exit.serial_output, 40);
        if !args.verbose && !serial_tail.is_empty() {
            eprintln!("--- Guest serial console tail ---\n{serial_tail}\n---------------------------------");
        }
        return Err(err);
    }

    info!("MicroVM exited cleanly: {:?}", vm_exit.reason);

    eprintln!("==> [4/4] Verifying and persisting {}", args.output.display());
    verify_ext4_image(&args.output)?;

    // Write host-side metadata summary alongside rootfs.ext4
    let meta_path = args.output.with_extension("json");
    let meta_json = serde_json::to_vec_pretty(&plan.final_config)?;
    fs::write(&meta_path, meta_json)
        .with_context(|| format!("failed to write metadata {}", meta_path.display()))?;

    eprintln!(
        "Build complete! Rootfs: {} | Metadata: {}",
        args.output.display(),
        meta_path.display()
    );
    Ok(())
}

fn drive_build_rpc(
    rpc: &mut UnixStream,
    context_dir: &Path,
    plan: &boxer_dockerfile::BuildPlan,
) -> Result<()> {
    // Wait for GuestEvent::Ready from PID 1 inside the microVM.
    let (ready_ev, _): (GuestEvent, Vec<u8>) = read_frame(rpc)
        .context("timed out or disconnected waiting for boxer-init Ready over /dev/hvc0")?;

    match ready_ev {
        GuestEvent::Ready {
            pid,
            kernel_release,
        } => {
            eprintln!("    Guest agent online (PID {pid}, Linux {kernel_release})");
        }
        other => bail!("expected GuestEvent::Ready, got {other:?}"),
    }

    // Remove tight read timeout for potentially long-running `RUN` commands.
    rpc.set_read_timeout(None)?;

    let total = plan.steps.len();
    for (idx, step) in plan.steps.iter().enumerate() {
        let step_num = idx + 1;
        match step {
            BuildStep::EnsureWorkdir { line, path } => {
                eprintln!("  [{step_num}/{total}] WORKDIR {path} (line {line})");
                write_frame(
                    rpc,
                    &HostRequest::Mkdir {
                        path: path.clone(),
                        mode: 0o755,
                    },
                    &[],
                )?;
                expect_ok(rpc, "WORKDIR mkdir")?;
            }
            BuildStep::Copy {
                line,
                sources,
                dest,
                workdir,
            } => {
                eprintln!(
                    "  [{step_num}/{total}] COPY {} -> {dest} (line {line})",
                    sources.join(" ")
                );
                execute_copy_rpc(rpc, context_dir, sources, dest, workdir)?;
            }
            BuildStep::Run {
                line,
                argv,
                env,
                workdir,
                display,
            } => {
                eprintln!("  [{step_num}/{total}] RUN {display} (line {line})");
                write_frame(
                    rpc,
                    &HostRequest::Run {
                        argv: argv.clone(),
                        env: env.clone(),
                        workdir: workdir.clone(),
                        attach_stdin: false,
                        tty: false,
                        cols: 0,
                        rows: 0,
                    },
                    &[],
                )?;

                let mut stdout = io::stdout();
                let mut stderr = io::stderr();
                loop {
                    let (ev, data): (GuestEvent, Vec<u8>) = read_frame(rpc)?;
                    match ev {
                        GuestEvent::RunOutput { is_stderr } => {
                            if is_stderr {
                                let _ = stderr.write_all(&data);
                                let _ = stderr.flush();
                            } else {
                                let _ = stdout.write_all(&data);
                                let _ = stdout.flush();
                            }
                        }
                        GuestEvent::RunExit { exit_code } => {
                            if exit_code != 0 {
                                bail!(
                                    "RUN (line {line}) exited with non-zero status {exit_code}: {display}"
                                );
                            }
                            break;
                        }
                        GuestEvent::Error { message } => {
                            bail!("RUN (line {line}) failed in guest: {message}");
                        }
                        other => bail!("unexpected guest event during RUN: {other:?}"),
                    }
                }
            }
        }
    }

    // Persist final ImageConfig inside /etc/boxer-image.json and trigger clean shutdown.
    write_frame(
        rpc,
        &HostRequest::WriteImageConfig {
            config: plan.final_config.clone(),
        },
        &[],
    )?;
    expect_ok(rpc, "WriteImageConfig")?;

    rpc.set_read_timeout(Some(Duration::from_secs(30)))?;
    write_frame(rpc, &HostRequest::SyncAndShutdown, &[])?;
    let (ev, _): (GuestEvent, Vec<u8>) = read_frame(rpc)
        .context("failed waiting for GuestEvent::ShutdownAck")?;
    match ev {
        GuestEvent::ShutdownAck => Ok(()),
        other => bail!("expected ShutdownAck, got {other:?}"),
    }
}

fn expect_ok(rpc: &mut UnixStream, op: &str) -> Result<()> {
    let (ev, _): (GuestEvent, Vec<u8>) = read_frame(rpc)?;
    match ev {
        GuestEvent::Ok => Ok(()),
        GuestEvent::Error { message } => bail!("{op} failed in guest: {message}"),
        other => bail!("{op} received unexpected event: {other:?}"),
    }
}

fn execute_copy_rpc(
    rpc: &mut UnixStream,
    context_dir: &Path,
    sources: &[String],
    dest: &str,
    workdir: &str,
) -> Result<()> {
    let dest_is_dir_hint =
        dest.ends_with('/') || dest == "." || dest == "./" || dest == ".." || sources.len() > 1;
    let resolved_dest = resolve_guest_path(workdir, dest);

    let mut matched_paths: Vec<PathBuf> = Vec::new();
    for src in sources {
        let rel = src.trim_start_matches('/');
        let pattern = context_dir.join(rel);
        let pattern_str = pattern.to_string_lossy().into_owned();
        let mut found = false;

        for entry in glob::glob(&pattern_str)
            .with_context(|| format!("invalid COPY glob pattern '{src}'"))?
        {
            let p = entry?;
            ensure_within_context(context_dir, &p)?;
            matched_paths.push(p);
            found = true;
        }

        if !found {
            bail!("COPY source '{src}' matched no files in {}", context_dir.display());
        }
    }

    let multiple = matched_paths.len() > 1;
    for src_path in matched_paths {
        let meta = fs::symlink_metadata(&src_path)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            // Docker COPY semantics: copying a directory copies its contents into `dest`.
            stream_directory_contents(rpc, &src_path, &resolved_dest)?;
        } else {
            let file_dest = if dest_is_dir_hint || multiple {
                let name = src_path
                    .file_name()
                    .ok_or_else(|| anyhow::anyhow!("COPY source has no filename"))?
                    .to_string_lossy();
                if resolved_dest == "/" {
                    format!("/{name}")
                } else {
                    format!("{resolved_dest}/{name}")
                }
            } else {
                resolved_dest.clone()
            };
            stream_single_entry(rpc, &src_path, &file_dest)?;
        }
    }

    Ok(())
}

fn ensure_within_context(context_dir: &Path, candidate: &Path) -> Result<()> {
    let canon = fs::canonicalize(candidate)
        .with_context(|| format!("cannot resolve COPY path {}", candidate.display()))?;
    if !canon.starts_with(context_dir) {
        bail!(
            "COPY path '{}' escapes build context '{}'",
            candidate.display(),
            context_dir.display()
        );
    }
    Ok(())
}

fn stream_directory_contents(rpc: &mut UnixStream, src_dir: &Path, guest_dir: &str) -> Result<()> {
    write_frame(
        rpc,
        &HostRequest::CopyBegin {
            dest: guest_dir.to_string(),
            mode: fs::metadata(src_dir)?.permissions().mode() & 0o7777,
            is_dir: true,
            symlink_target: None,
            size: 0,
        },
        &[],
    )?;
    expect_ok(rpc, "CopyBegin(dir)")?;

    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let child_guest = if guest_dir == "/" {
            format!("/{name}")
        } else {
            format!("{guest_dir}/{name}")
        };
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            stream_directory_contents(rpc, &path, &child_guest)?;
        } else {
            stream_single_entry(rpc, &path, &child_guest)?;
        }
    }

    Ok(())
}

fn stream_single_entry(rpc: &mut UnixStream, host_path: &Path, guest_dest: &str) -> Result<()> {
    let meta = fs::symlink_metadata(host_path)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(host_path)?.to_string_lossy().into_owned();
        write_frame(
            rpc,
            &HostRequest::CopyBegin {
                dest: guest_dest.to_string(),
                mode: 0o777,
                is_dir: false,
                symlink_target: Some(target),
                size: 0,
            },
            &[],
        )?;
        expect_ok(rpc, "CopyBegin(symlink)")?;
        return Ok(());
    }

    let mode = meta.permissions().mode() & 0o7777;
    let size = meta.len();
    write_frame(
        rpc,
        &HostRequest::CopyBegin {
            dest: guest_dest.to_string(),
            mode,
            is_dir: false,
            symlink_target: None,
            size,
        },
        &[],
    )?;
    expect_ok(rpc, "CopyBegin(file)")?;

    let mut file = File::open(host_path)?;
    let mut buf = vec![0u8; COPY_CHUNK_SIZE];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        write_frame(rpc, &HostRequest::CopyChunk, &buf[..n])?;
        expect_ok(rpc, "CopyChunk")?;
    }

    write_frame(rpc, &HostRequest::CopyEnd, &[])?;
    expect_ok(rpc, "CopyEnd")?;
    Ok(())
}

fn parse_build_args(raw: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in raw {
        if let Some((k, v)) = item.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        } else if let Ok(v) = std::env::var(item) {
            map.insert(item.clone(), v);
        } else {
            bail!("invalid --build-arg '{item}' (expected KEY=VALUE)");
        }
    }
    Ok(map)
}

fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}
