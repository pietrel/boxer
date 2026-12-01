//! `boxer`: custom KVM microVM hypervisor & Dockerfile builder CLI.

mod build;
mod common;
mod containers;
mod daemon;
mod run;
mod state;

use anyhow::{Context, Result};
use boxer_image::{
    build_ext4_image, default_cache_dir, prepare_staging_rootfs, pull_oci_image, unpack_layers,
    verify_ext4_image,
};
use clap::{Args, Parser, Subcommand};
use common::locate_guest_init;
use std::fs;
use std::io;
use std::path::PathBuf;
use tempfile::TempDir;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "boxer",
    version,
    about = "Custom Linux /dev/kvm microVM hypervisor and live Dockerfile builder"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Parse a Dockerfile and execute build instructions inside a live custom KVM microVM.
    Build(build::BuildArgs),
    /// Start a microVM container from `rootfs.ext4` in the background (use `--foreground` to attach).
    Run(run::RunArgs),
    /// List running microVM containers (`-a` to include stopped/exited).
    Ps(containers::PsArgs),
    /// Gracefully stop a running microVM container.
    Stop(containers::StopArgs),
    /// Execute a command inside a running microVM container.
    Exec(containers::ExecArgs),
    /// Pull an OCI image directly from a registry and materialize a bootable `rootfs.ext4`.
    Pull(PullArgs),
    /// Internal background container supervisor (invoked automatically by `boxer run`).
    #[command(name = "__daemon", hide = true)]
    Daemon(DaemonArgs),
}

#[derive(Debug, Args)]
struct DaemonArgs {
    #[arg(long)]
    id: String,
}

#[derive(Debug, Args)]
struct PullArgs {
    /// OCI image reference (e.g., alpine:3.20, ubuntu:24.04).
    image: String,

    /// Output `rootfs.ext4` path.
    #[arg(short = 'o', long = "output", default_value = "rootfs.ext4")]
    output: PathBuf,

    /// Optional explicit rootfs.ext4 size in MiB.
    #[arg(long)]
    disk_size: Option<u64>,

    /// Path to statically-linked `boxer-init` binary (auto-detected if omitted).
    #[arg(long)]
    guest_init: Option<PathBuf>,

    /// Local directory for caching pulled OCI blobs.
    #[arg(long)]
    cache_dir: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Build(args) => build::execute_build(args).await,
        Commands::Run(args) => run::execute_run(args),
        Commands::Ps(args) => containers::execute_ps(args),
        Commands::Stop(args) => containers::execute_stop(args),
        Commands::Exec(args) => containers::execute_exec(args),
        Commands::Pull(args) => execute_pull(args).await,
        Commands::Daemon(args) => daemon::run_daemon(&args.id),
    }
}

async fn execute_pull(args: PullArgs) -> Result<()> {
    let guest_init_path = locate_guest_init(args.guest_init.as_deref())?;
    let cache_dir = args.cache_dir.unwrap_or_else(default_cache_dir);

    eprintln!("==> Pulling OCI image {}", args.image);
    let pulled = pull_oci_image(&args.image, &cache_dir).await?;

    let staging = TempDir::new().context("failed to create staging tempdir")?;
    unpack_layers(&pulled.layer_paths, staging.path())?;
    prepare_staging_rootfs(staging.path(), &guest_init_path, &pulled.config)?;
    let size_mib = build_ext4_image(staging.path(), &args.output, args.disk_size)?;
    verify_ext4_image(&args.output)?;

    let meta_path = args.output.with_extension("json");
    fs::write(&meta_path, serde_json::to_vec_pretty(&pulled.config)?)?;

    eprintln!(
        "Pulled {} -> {} ({size_mib} MiB, metadata: {})",
        args.image,
        args.output.display(),
        meta_path.display()
    );
    Ok(())
}
