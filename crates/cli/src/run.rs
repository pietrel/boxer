//! `boxer run`: boot a `rootfs.ext4` microVM container in the background by default
//! (manageable via `boxer ps`, `boxer exec`, `boxer stop`), or interactively with `--foreground`.

use crate::common::{
    DEFAULT_PASST_GUEST_GW, DEFAULT_PASST_GUEST_IP, ManagedPasst, NetArgs, PortMapping, hex_encode,
    resolve_kernel,
};
use crate::daemon::read_console_tail;
use crate::state::{
    ContainerMeta, ContainerStatus, DaemonLaunchSpec, container_dir, generate_id, is_pid_alive,
    launch_spec_path, load_meta, now_unix_secs, save_meta, validate_new_container,
};
use anyhow::{Context, Result, bail};
use boxer_protocol::GUEST_INIT_PATH;
use boxer_vmm::{MicroVm, SerialInputHandle, VmConfig};
use clap::Args;
use std::fs;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use vmm_sys_util::eventfd::EventFd;

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Optional container name (defaults to `boxer-<id>`).
    #[arg(long)]
    pub name: Option<String>,

    /// Optional path to an external uncompressed x86_64 ELF Linux kernel (`vmlinux`).
    /// Uses the kernel embedded inside the `boxer` binary if omitted.
    #[arg(long)]
    pub kernel: Option<PathBuf>,

    /// Path to `rootfs.ext4` disk image.
    #[arg(long, default_value = "rootfs.ext4")]
    pub rootfs: PathBuf,

    /// Guest RAM in MiB.
    #[arg(long, default_value_t = 512)]
    pub memory: usize,

    /// Show verbose guest kernel boot messages on the serial console.
    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// Run attached in the foreground with serial terminal I/O instead of detached in the background.
    #[arg(long)]
    pub foreground: bool,

    /// Do not place host stdin in raw TTY mode (only applies with `--foreground`).
    #[arg(long)]
    pub no_tty: bool,

    /// Publish guest port(s) to the host like Docker (e.g., `-p 8080:8080`, `-p 127.0.0.1:8080:80`, `-p 5353:53/udp`).
    /// Automatically configures VirtIO-Net, guest IP/gateway, and unprivileged port forwarding via `passt`.
    #[arg(
        short = 'p',
        long = "publish",
        value_name = "[IP:]HOST_PORT[:GUEST_PORT][/PROTO]",
        conflicts_with_all = ["net_tap", "net_sock", "net_dgram"]
    )]
    pub publish: Vec<String>,

    #[command(flatten)]
    pub net: NetArgs,

    /// Optional command override passed to `boxer-init` (overrides image CMD).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
}

pub fn execute_run(args: RunArgs) -> Result<()> {
    if args.foreground {
        return execute_run_foreground(args);
    }
    execute_run_detached(args)
}

fn execute_run_detached(args: RunArgs) -> Result<()> {
    let canonical_rootfs = fs::canonicalize(&args.rootfs)
        .with_context(|| format!("rootfs '{}' does not exist", args.rootfs.display()))?;

    // Validate port specs up front so syntax errors report immediately.
    for p in &args.publish {
        PortMapping::parse(p)?;
    }

    let id = generate_id();
    let name = args.name.clone().unwrap_or_else(|| format!("boxer-{id}"));
    validate_new_container(&name, &canonical_rootfs)?;

    let canonical_kernel = match &args.kernel {
        Some(k) => Some(
            fs::canonicalize(k)
                .with_context(|| format!("kernel '{}' does not exist", k.display()))?,
        ),
        None => None,
    };

    let dir = container_dir(&id);
    fs::create_dir_all(&dir)?;

    let meta = ContainerMeta {
        id: id.clone(),
        name: name.clone(),
        pid: 0,
        rootfs: canonical_rootfs.to_string_lossy().into_owned(),
        ports: args.publish.clone(),
        command: args.command.clone(),
        status: ContainerStatus::Starting,
        created_at: now_unix_secs(),
        error: None,
    };
    save_meta(&meta)?;

    let spec = DaemonLaunchSpec {
        id: id.clone(),
        name: name.clone(),
        kernel: canonical_kernel,
        rootfs: canonical_rootfs,
        memory: args.memory,
        verbose: args.verbose,
        publish: args.publish,
        net_tap: args.net.net_tap,
        net_sock: args.net.net_sock,
        net_dgram: args.net.net_dgram,
        guest_ip: args.net.guest_ip,
        guest_gw: args.net.guest_gw,
        dns: args.net.dns,
        mac: args.net.mac,
        command: args.command,
    };
    fs::write(launch_spec_path(&id), serde_json::to_vec_pretty(&spec)?)?;

    // Spawn detached background daemon (`boxer __daemon --id <id>`).
    let exe = std::env::current_exe().context("failed to locate current boxer executable")?;
    let mut cmd = Command::new(exe);
    cmd.arg("__daemon")
        .arg("--id")
        .arg(&id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    let child = cmd
        .spawn()
        .context("failed to spawn background boxer container daemon")?;
    let daemon_pid = child.id();

    // Wait for daemon to boot microVM and report Running (or Exited/Failed).
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(cur) = load_meta(&id) {
            match cur.status {
                ContainerStatus::Running | ContainerStatus::Exited => {
                    println!("{id}");
                    return Ok(());
                }
                ContainerStatus::Failed => {
                    let msg = cur.error.unwrap_or_else(|| "unknown error".into());
                    let log_tail = read_console_tail(&id, 30);
                    if !log_tail.is_empty() {
                        eprintln!("--- Guest console tail ---\n{log_tail}\n--------------------------");
                    }
                    bail!("container '{name}' ({id}) failed to start: {msg}");
                }
                ContainerStatus::Stopped => {
                    println!("{id}");
                    return Ok(());
                }
                ContainerStatus::Starting => {}
            }
        }

        if !is_pid_alive(daemon_pid) {
            if let Ok(cur) = load_meta(&id) {
                if let Some(err) = cur.error {
                    bail!("container '{name}' ({id}) failed to start: {err}");
                }
                if cur.status == ContainerStatus::Exited {
                    println!("{id}");
                    return Ok(());
                }
            }
            let log_tail = read_console_tail(&id, 30);
            if !log_tail.is_empty() {
                eprintln!("--- Guest console tail ---\n{log_tail}\n--------------------------");
            }
            bail!("container daemon exited unexpectedly during startup");
        }

        if Instant::now() >= deadline {
            bail!("timed out waiting for container '{name}' ({id}) to start");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// RAII guard that restores host stdin termios settings on drop.
struct RawTermGuard {
    fd: libc::c_int,
    orig: libc::termios,
}

impl RawTermGuard {
    fn enter(fd: libc::c_int) -> Option<Self> {
        unsafe {
            if libc::isatty(fd) != 1 {
                return None;
            }
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut orig) != 0 {
                return None;
            }
            let mut raw = orig;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(fd, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(Self { fd, orig })
        }
    }
}

impl Drop for RawTermGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
        }
    }
}

fn execute_run_foreground(args: RunArgs) -> Result<()> {
    let kernel = resolve_kernel(args.kernel.as_deref())?;
    let mut vm_cfg = VmConfig::with_kernel(kernel);
    vm_cfg.rootfs_path = Some(args.rootfs.clone());
    vm_cfg.memory_mib = args.memory;
    vm_cfg.enable_console_rpc = false;
    vm_cfg.serial_out = Some(Box::new(io::stdout()));

    let mut net_args = args.net.clone();
    let _managed_passt = if !args.publish.is_empty() {
        let mappings: Vec<PortMapping> = args
            .publish
            .iter()
            .map(|s| PortMapping::parse(s))
            .collect::<Result<Vec<_>>>()?;

        let guest_ip = net_args
            .guest_ip
            .get_or_insert_with(|| DEFAULT_PASST_GUEST_IP.to_string())
            .clone();
        let guest_gw = net_args
            .guest_gw
            .get_or_insert_with(|| DEFAULT_PASST_GUEST_GW.to_string())
            .clone();
        let dns = net_args
            .dns
            .get_or_insert_with(|| guest_gw.clone())
            .clone();

        let passt = ManagedPasst::spawn(&mappings, &guest_ip, &guest_gw, Some(&dns))?;
        net_args.net_sock = Some(passt.sock_path().to_path_buf());
        vm_cfg.net = net_args.to_virtio_net_config()?;
        Some(passt)
    } else {
        vm_cfg.net = net_args.to_virtio_net_config()?;
        None
    };

    let mut extra = vec![
        format!("init={GUEST_INIT_PATH}"),
        "boxer.mode=run".to_string(),
    ];
    if !args.verbose {
        extra.push("quiet loglevel=3".to_string());
    }
    if !args.command.is_empty() {
        let json = serde_json::to_vec(&args.command)?;
        extra.push(format!("boxer.cmd={}", hex_encode(&json)));
    }
    extra.extend(net_args.guest_cmdline_args());
    vm_cfg.extra_cmdline = extra;

    let (vm, _) = MicroVm::build(vm_cfg)?;
    let serial_in = vm.serial_input_handle();
    let stop_flag = vm.stop_handle();

    let _raw_guard = if !args.no_tty {
        RawTermGuard::enter(io::stdin().as_raw_fd())
    } else {
        None
    };

    let kill_evt = EventFd::new(libc::EFD_NONBLOCK).context("failed to create stdin kill_evt")?;
    let kill_evt_thread = kill_evt.try_clone()?;
    let stdin_thread = spawn_stdin_forwarder(serial_in, stop_flag, kill_evt_thread)?;

    let exit_info = vm.run();

    let _ = kill_evt.write(1);
    let _ = stdin_thread.join();
    drop(_raw_guard);

    exit_info?;
    Ok(())
}

fn spawn_stdin_forwarder(
    serial_in: SerialInputHandle,
    stop_flag: Arc<AtomicBool>,
    kill_evt: EventFd,
) -> Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("boxer-stdin".into())
        .spawn(move || {
            let stdin_fd = io::stdin().as_raw_fd();
            let kill_fd = kill_evt.as_raw_fd();
            let mut stdin = io::stdin();
            let mut buf = [0u8; 256];
            let mut ctrl_a_pending = false;

            loop {
                let mut fds = [
                    libc::pollfd {
                        fd: stdin_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: kill_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];

                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    break;
                }

                if (fds[1].revents & libc::POLLIN) != 0 {
                    break;
                }

                if (fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                    && (fds[0].revents & libc::POLLIN) == 0
                {
                    break;
                }

                if (fds[0].revents & libc::POLLIN) != 0 {
                    match stdin.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut to_send = Vec::with_capacity(n);
                            for &b in &buf[..n] {
                                if ctrl_a_pending {
                                    ctrl_a_pending = false;
                                    if b == b'x' {
                                        stop_flag.store(true, Ordering::SeqCst);
                                        return;
                                    }
                                    if b != 0x01 {
                                        to_send.push(0x01);
                                    }
                                    to_send.push(b);
                                } else if b == 0x01 {
                                    ctrl_a_pending = true;
                                } else {
                                    to_send.push(b);
                                }
                            }
                            if !to_send.is_empty() {
                                serial_in.enqueue(&to_send);
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        })
        .context("failed to spawn stdin forwarder thread")
}
