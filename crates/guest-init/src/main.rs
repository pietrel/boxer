//! Statically-linked PID 1 guest agent (`boxer-init`) for Boxer microVMs.
//!
//! Runs in two modes controlled via `/proc/cmdline`:
//! - `boxer.mode=build`: Opens `/dev/hvc0` (VirtIO-Console) in raw mode and serves
//!   Host <-> Guest RPC frames (`RUN`, `COPY`, `MKDIR`, `WriteImageConfig`, `SyncAndShutdown`).
//! - `boxer.mode=run` (default): Loads `/etc/boxer-image.json` (plus optional `boxer.cmd=`
//!   override), executes the container workload attached to `/dev/ttyS0`, and concurrently
//!   serves `boxer exec` and graceful `boxer stop` over `/dev/hvc0`.

use boxer_protocol::{
    GUEST_IMAGE_CONFIG_PATH, GuestEvent, HostRequest, ImageConfig, read_frame, write_frame,
};
use std::collections::{BTreeMap, HashMap};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

fn main() {
    if let Err(err) = run_init() {
        eprintln!("[boxer-init] fatal error: {err}");
    }
    clean_shutdown();
}

fn run_init() -> io::Result<()> {
    mount_essential_filesystems();
    remount_root(false);

    let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let params = parse_cmdline(&cmdline);

    configure_loopback();
    if let Some(net_spec) = params.get("boxer.net") {
        if let Err(e) = configure_eth0(net_spec) {
            eprintln!("[boxer-init] warning: eth0 setup failed: {e}");
        }
    }
    if let Some(dns) = params.get("boxer.dns") {
        let _ = fs::create_dir_all("/etc");
        let _ = fs::write("/etc/resolv.conf", format!("nameserver {dns}\n"));
    }

    let mode = params
        .get("boxer.mode")
        .map(String::as_str)
        .unwrap_or("run");

    match mode {
        "build" => run_build_agent(),
        _ => run_workload(&params),
    }
}

fn mount_essential_filesystems() {
    let mounts: &[(&str, &str, &str)] = &[
        ("proc", "/proc", "proc"),
        ("sysfs", "/sys", "sysfs"),
        ("devtmpfs", "/dev", "devtmpfs"),
        ("tmpfs", "/tmp", "tmpfs"),
        ("tmpfs", "/run", "tmpfs"),
    ];

    for &(src, target, fstype) in mounts {
        let _ = fs::create_dir_all(target);
        let _ = sys_mount(Some(src), target, Some(fstype), 0);
    }

    let _ = fs::create_dir_all("/dev/pts");
    let _ = sys_mount(Some("devpts"), "/dev/pts", Some("devpts"), 0);
}

fn remount_root(read_only: bool) {
    let mut flags = libc::MS_REMOUNT;
    if read_only {
        flags |= libc::MS_RDONLY;
    }
    let _ = sys_mount(None, "/", None, flags);
}

fn sys_mount(
    source: Option<&str>,
    target: &str,
    fstype: Option<&str>,
    flags: libc::c_ulong,
) -> io::Result<()> {
    let c_src = source.map(|s| CString::new(s).unwrap());
    let c_target = CString::new(target).unwrap();
    let c_fstype = fstype.map(|s| CString::new(s).unwrap());

    let rc = unsafe {
        libc::mount(
            c_src.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            c_target.as_ptr(),
            c_fstype.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            flags,
            std::ptr::null(),
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EBUSY) {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

fn parse_cmdline(cmdline: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for tok in cmdline.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        } else {
            map.insert(tok.to_string(), String::new());
        }
    }
    map
}

// ---------------------------------------------------------------------------
// Minimal ioctl-based networking setup (no `ip` / `ifconfig` binary required)
// ---------------------------------------------------------------------------

fn configure_loopback() {
    let _ = set_iface_up("lo");
}

/// Configure `eth0` from `boxer.net=<ip>/<prefix>[:<gateway>]`.
fn configure_eth0(spec: &str) -> io::Result<()> {
    let (cidr, gateway) = match spec.split_once(':') {
        Some((c, g)) => (c, Some(g)),
        None => (spec, None),
    };
    let (ip_str, prefix_str) = cidr
        .split_once('/')
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected ip/prefix"))?;

    let ip: Ipv4Addr = ip_str
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("bad ip: {e}")))?;
    let prefix: u32 = prefix_str
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("bad prefix: {e}")))?;
    let mask_u32 = if prefix == 0 {
        0
    } else if prefix >= 32 {
        u32::MAX
    } else {
        !0u32 << (32 - prefix)
    };
    let netmask = Ipv4Addr::from(mask_u32);

    set_iface_ipv4("eth0", libc::SIOCSIFADDR, ip)?;
    set_iface_ipv4("eth0", libc::SIOCSIFNETMASK, netmask)?;
    set_iface_up("eth0")?;

    if let Some(gw_str) = gateway {
        if !gw_str.is_empty() {
            let gw: Ipv4Addr = gw_str.parse().map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("bad gateway: {e}"))
            })?;
            add_default_route("eth0", gw)?;
        }
    }
    Ok(())
}

fn open_inet_sock() -> io::Result<libc::c_int> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn make_sockaddr_in(ip: Ipv4Addr) -> libc::sockaddr {
    let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sin.sin_family = libc::AF_INET as libc::sa_family_t;
    sin.sin_addr = libc::in_addr {
        s_addr: u32::from_ne_bytes(ip.octets()),
    };
    unsafe { std::mem::transmute(sin) }
}

fn set_iface_up(name: &str) -> io::Result<()> {
    let sock = open_inet_sock()?;
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    copy_ifname(&mut ifr.ifr_name, name);

    let res = unsafe {
        if libc::ioctl(sock, libc::SIOCGIFFLAGS as _, &mut ifr) < 0 {
            Err(io::Error::last_os_error())
        } else {
            ifr.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
            if libc::ioctl(sock, libc::SIOCSIFFLAGS as _, &mut ifr) < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    };
    unsafe { libc::close(sock) };
    res
}

fn set_iface_ipv4(name: &str, req: libc::c_ulong, ip: Ipv4Addr) -> io::Result<()> {
    let sock = open_inet_sock()?;
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    copy_ifname(&mut ifr.ifr_name, name);
    ifr.ifr_ifru.ifru_addr = make_sockaddr_in(ip);

    let rc = unsafe { libc::ioctl(sock, req as _, &mut ifr) };
    let err = if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    };
    unsafe { libc::close(sock) };
    err
}

fn add_default_route(dev: &str, gw: Ipv4Addr) -> io::Result<()> {
    let sock = open_inet_sock()?;
    let mut rt: libc::rtentry = unsafe { std::mem::zeroed() };
    rt.rt_dst = make_sockaddr_in(Ipv4Addr::UNSPECIFIED);
    rt.rt_genmask = make_sockaddr_in(Ipv4Addr::UNSPECIFIED);
    rt.rt_gateway = make_sockaddr_in(gw);
    rt.rt_flags = (libc::RTF_UP | libc::RTF_GATEWAY) as u16;
    let c_dev = CString::new(dev).unwrap();
    rt.rt_dev = c_dev.as_ptr() as *mut libc::c_char;

    let rc = unsafe { libc::ioctl(sock, libc::SIOCADDRT as _, &mut rt) };
    let err = if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    };
    unsafe { libc::close(sock) };
    err
}

fn copy_ifname(dst: &mut [libc::c_char; libc::IFNAMSIZ], name: &str) {
    for (i, b) in name.bytes().take(libc::IFNAMSIZ - 1).enumerate() {
        dst[i] = b as libc::c_char;
    }
}

// ---------------------------------------------------------------------------
// Shared VirtIO-Console (/dev/hvc0) Helpers
// ---------------------------------------------------------------------------

fn open_raw_hvc0() -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/hvc0")?;

    // Put /dev/hvc0 into raw 8-bit clean mode (no ECHO, ICANON, ONLCR, signals).
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(file.as_raw_fd(), &mut tio) == 0 {
            libc::cfmakeraw(&mut tio);
            let _ = libc::tcsetattr(file.as_raw_fd(), libc::TCSANOW, &tio);
        }
    }
    Ok(file)
}

fn kernel_release() -> String {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_else(|_| "unknown".into())
        .trim()
        .to_string()
}

fn write_event_locked(
    chan_tx: &Mutex<File>,
    ev: &GuestEvent,
    bin: &[u8],
) -> io::Result<()> {
    let mut guard = chan_tx.lock().unwrap();
    write_frame(&mut *guard, ev, bin)
}

// ---------------------------------------------------------------------------
// Build Mode: VirtIO-Console (/dev/hvc0) RPC Server
// ---------------------------------------------------------------------------

struct ActiveCopy {
    dest: PathBuf,
    mode: u32,
    file: File,
}

fn run_build_agent() -> io::Result<()> {
    let mut chan = open_raw_hvc0()?;

    write_frame(
        &mut chan,
        &GuestEvent::Ready {
            pid: std::process::id(),
            kernel_release: kernel_release(),
        },
        &[],
    )?;

    let mut active_copy: Option<ActiveCopy> = None;

    loop {
        let (req, bin_payload): (HostRequest, Vec<u8>) = match read_frame(&mut chan) {
            Ok(frame) => frame,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Ok(());
            }
            Err(e) => return Err(e),
        };

        match req {
            HostRequest::Ping => {
                write_frame(&mut chan, &GuestEvent::Pong, &[])?;
            }
            HostRequest::Mkdir { path, mode } => {
                let res = fs::create_dir_all(&path).and_then(|()| {
                    fs::set_permissions(&path, fs::Permissions::from_mode(mode & 0o7777))
                });
                send_unit_result(&mut chan, res)?;
            }
            HostRequest::CopyBegin {
                dest,
                mode,
                is_dir,
                symlink_target,
                size: _,
            } => {
                active_copy = None;
                let dest_path = PathBuf::from(&dest);
                let res = (|| -> io::Result<()> {
                    if let Some(parent) = dest_path.parent() {
                        if !parent.as_os_str().is_empty() {
                            fs::create_dir_all(parent)?;
                        }
                    }
                    if is_dir {
                        fs::create_dir_all(&dest_path)?;
                        let _ = fs::set_permissions(
                            &dest_path,
                            fs::Permissions::from_mode(mode & 0o7777),
                        );
                    } else if let Some(target) = symlink_target {
                        remove_existing(&dest_path)?;
                        symlink(target, &dest_path)?;
                    } else {
                        remove_existing(&dest_path)?;
                        let file = File::create(&dest_path)?;
                        active_copy = Some(ActiveCopy {
                            dest: dest_path,
                            mode,
                            file,
                        });
                    }
                    Ok(())
                })();
                send_unit_result(&mut chan, res)?;
            }
            HostRequest::CopyChunk => {
                let res = match active_copy.as_mut() {
                    Some(cp) => cp.file.write_all(&bin_payload),
                    None => Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "CopyChunk without active CopyBegin",
                    )),
                };
                send_unit_result(&mut chan, res)?;
            }
            HostRequest::CopyEnd => {
                let res = if let Some(cp) = active_copy.take() {
                    cp.file.sync_data().and_then(|()| {
                        fs::set_permissions(&cp.dest, fs::Permissions::from_mode(cp.mode & 0o7777))
                    })
                } else {
                    Ok(())
                };
                send_unit_result(&mut chan, res)?;
            }
            HostRequest::Run {
                argv,
                env,
                workdir,
                attach_stdin: _,
                tty: _,
                cols: _,
                rows: _,
            } => {
                handle_build_run(&mut chan, &argv, &env, &workdir)?;
                reap_zombies();
            }
            HostRequest::RunInput | HostRequest::RunStdinEof | HostRequest::RunResize { .. } => {
                // Unused during Dockerfile build mode.
            }
            HostRequest::WriteImageConfig { config } => {
                let res = (|| -> io::Result<()> {
                    let cfg_path = Path::new(GUEST_IMAGE_CONFIG_PATH);
                    if let Some(parent) = cfg_path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    let bytes = serde_json::to_vec_pretty(&config)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    let mut f = File::create(cfg_path)?;
                    f.write_all(&bytes)?;
                    f.sync_all()?;
                    Ok(())
                })();
                send_unit_result(&mut chan, res)?;
            }
            HostRequest::SyncAndShutdown => {
                unsafe { libc::sync() };
                write_frame(&mut chan, &GuestEvent::ShutdownAck, &[])?;
                let _ = chan.flush();
                unsafe {
                    libc::tcdrain(chan.as_raw_fd());
                }
                thread::sleep(Duration::from_millis(25));
                return Ok(());
            }
        }
    }
}

fn send_unit_result(chan: &mut File, res: io::Result<()>) -> io::Result<()> {
    match res {
        Ok(()) => write_frame(chan, &GuestEvent::Ok, &[]),
        Err(e) => write_frame(
            chan,
            &GuestEvent::Error {
                message: e.to_string(),
            },
            &[],
        ),
    }
}

fn remove_existing(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(path)
            } else {
                fs::remove_file(path)
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn handle_build_run(
    chan: &mut File,
    argv: &[String],
    env: &BTreeMap<String, String>,
    workdir: &str,
) -> io::Result<()> {
    if argv.is_empty() {
        return write_frame(
            chan,
            &GuestEvent::Error {
                message: "RUN argv cannot be empty".into(),
            },
            &[],
        );
    }

    let wd = if workdir.is_empty() { "/" } else { workdir };
    if let Err(e) = fs::create_dir_all(wd) {
        return write_frame(
            chan,
            &GuestEvent::Error {
                message: format!("failed to ensure workdir '{wd}': {e}"),
            },
            &[],
        );
    }

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(wd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return write_frame(
                chan,
                &GuestEvent::Error {
                    message: format!("failed to spawn '{}': {e}", argv[0]),
                },
                &[],
            );
        }
    };

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut buf = [0u8; 8192];

    while stdout.is_some() || stderr.is_some() {
        let mut fds = [
            libc::pollfd {
                fd: stdout.as_ref().map_or(-1, |f| f.as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stderr.as_ref().map_or(-1, |f| f.as_raw_fd()),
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
            return Err(err);
        }

        if fds[0].revents != 0 {
            if let Some(ref mut out) = stdout {
                match out.read(&mut buf) {
                    Ok(0) => stdout = None,
                    Ok(n) => {
                        write_frame(
                            chan,
                            &GuestEvent::RunOutput { is_stderr: false },
                            &buf[..n],
                        )?;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => stdout = None,
                }
            }
        }

        if fds[1].revents != 0 {
            if let Some(ref mut err_pipe) = stderr {
                match err_pipe.read(&mut buf) {
                    Ok(0) => stderr = None,
                    Ok(n) => {
                        write_frame(
                            chan,
                            &GuestEvent::RunOutput { is_stderr: true },
                            &buf[..n],
                        )?;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => stderr = None,
                }
            }
        }
    }

    let status = child.wait()?;
    let exit_code = status
        .code()
        .unwrap_or_else(|| status.signal().map(|s| 128 + s).unwrap_or(1));

    write_frame(chan, &GuestEvent::RunExit { exit_code }, &[])
}

// ---------------------------------------------------------------------------
// Run Mode: Execute image ENTRYPOINT + CMD & serve `exec`/`stop` over /dev/hvc0
// ---------------------------------------------------------------------------

/// Coordinates PID 1 `waitpid(-1)` reaping with concurrent `boxer exec` workers so exit
/// codes are never stolen or lost.
#[derive(Default)]
struct ReaperState {
    waiters: HashMap<libc::pid_t, mpsc::Sender<i32>>,
    exited: HashMap<libc::pid_t, i32>,
}

impl ReaperState {
    fn record_exit(&mut self, pid: libc::pid_t, exit_code: i32) {
        if let Some(tx) = self.waiters.remove(&pid) {
            let _ = tx.send(exit_code);
        } else {
            if self.exited.len() > 64 {
                self.exited.clear();
            }
            self.exited.insert(pid, exit_code);
        }
    }

    fn wait_channel(&mut self, pid: libc::pid_t) -> Result<i32, mpsc::Receiver<i32>> {
        if let Some(code) = self.exited.remove(&pid) {
            return Ok(code);
        }
        let (tx, rx) = mpsc::channel();
        self.waiters.insert(pid, tx);
        Err(rx)
    }
}

fn decode_wait_status(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

fn run_workload(params: &BTreeMap<String, String>) -> io::Result<()> {
    let mut config: ImageConfig = fs::read(GUEST_IMAGE_CONFIG_PATH)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(ImageConfig::new);

    let cmd_override: Option<Vec<String>> = params.get("boxer.cmd").and_then(|hex| {
        let decoded = hex_decode(hex)?;
        serde_json::from_slice(&decoded).ok()
    });

    let detached = params.get("boxer.detached").map(String::as_str) == Some("1");

    let argv = config.resolve_argv(cmd_override.as_deref());
    if argv.is_empty() {
        eprintln!("[boxer-init] no command configured to run");
        return Ok(());
    }

    config.env.entry("PATH".into()).or_insert_with(|| {
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()
    });
    config
        .env
        .entry("TERM".into())
        .or_insert_with(|| "xterm-256color".into());

    let wd = if config.workdir.is_empty() {
        "/"
    } else {
        &config.workdir
    };
    let _ = fs::create_dir_all(wd);

    let reaper = Arc::new(Mutex::new(ReaperState::default()));
    let workload_pid = Arc::new(AtomicI32::new(0));
    let shutting_down = Arc::new(AtomicBool::new(false));

    // Spawn the primary workload process.
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(wd)
        .env_clear()
        .envs(&config.env);

    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            let tty = CString::new("/dev/ttyS0").unwrap();
            let fd = libc::open(tty.as_ptr(), libc::O_RDWR);
            if fd >= 0 {
                if !detached {
                    let _ = libc::ioctl(fd, libc::TIOCSCTTY as _, 0);
                    libc::dup2(fd, 0);
                } else {
                    let devnull = CString::new("/dev/null").unwrap();
                    let nfd = libc::open(devnull.as_ptr(), libc::O_RDONLY);
                    if nfd >= 0 {
                        libc::dup2(nfd, 0);
                        if nfd > 2 {
                            libc::close(nfd);
                        }
                    }
                }
                libc::dup2(fd, 1);
                libc::dup2(fd, 2);
                if fd > 2 {
                    libc::close(fd);
                }
            }
            Ok(())
        });
    }

    let child = cmd.spawn().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("failed to spawn workload '{}': {e}", argv[0]),
        )
    })?;
    let target_pid = child.id() as libc::pid_t;
    workload_pid.store(target_pid, Ordering::SeqCst);

    // If VirtIO-Console (/dev/hvc0) is attached, start the background control/exec RPC agent.
    if let Ok(hvc) = open_raw_hvc0() {
        if let Ok(hvc_rx) = hvc.try_clone() {
            let chan_tx = Arc::new(Mutex::new(hvc));
            let _ = write_event_locked(
                &chan_tx,
                &GuestEvent::Ready {
                    pid: std::process::id(),
                    kernel_release: kernel_release(),
                },
                &[],
            );

            let rpc_cfg = config.clone();
            let rpc_reaper = Arc::clone(&reaper);
            let rpc_wl_pid = Arc::clone(&workload_pid);
            let rpc_shutdown = Arc::clone(&shutting_down);
            thread::spawn(move || {
                run_control_rpc_loop(hvc_rx, chan_tx, rpc_cfg, rpc_reaper, rpc_wl_pid, rpc_shutdown);
            });
        }
    }

    // PID 1 zombie-reaping loop until our primary child exits.
    loop {
        let mut status: libc::c_int = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
        if pid == target_pid {
            workload_pid.store(0, Ordering::SeqCst);
            // If `boxer stop` initiated shutdown, let the RPC handler finish sending ShutdownAck.
            if shutting_down.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_secs(5));
            }
            break;
        }
        if pid > 0 {
            let code = decode_wait_status(status);
            reaper.lock().unwrap().record_exit(pid, code);
            continue;
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }

    Ok(())
}

fn run_control_rpc_loop(
    mut chan_rx: File,
    chan_tx: Arc<Mutex<File>>,
    base_config: ImageConfig,
    reaper: Arc<Mutex<ReaperState>>,
    workload_pid: Arc<AtomicI32>,
    shutting_down: Arc<AtomicBool>,
) {
    let active_stdin: Arc<Mutex<Option<mpsc::Sender<Option<Vec<u8>>>>>> =
        Arc::new(Mutex::new(None));
    let active_pty_fd = Arc::new(AtomicI32::new(-1));

    loop {
        let (req, bin_payload): (HostRequest, Vec<u8>) = match read_frame(&mut chan_rx) {
            Ok(f) => f,
            Err(_) => return,
        };

        match req {
            HostRequest::Ping => {
                let _ = write_event_locked(&chan_tx, &GuestEvent::Pong, &[]);
            }
            HostRequest::Run {
                argv,
                env,
                workdir,
                attach_stdin,
                tty,
                cols,
                rows,
            } => {
                let mut merged_env = base_config.env.clone();
                for (k, v) in env {
                    merged_env.insert(k, v);
                }
                let effective_wd = if workdir.is_empty() {
                    if base_config.workdir.is_empty() {
                        "/".to_string()
                    } else {
                        base_config.workdir.clone()
                    }
                } else {
                    workdir
                };

                let stdin_rx = if attach_stdin || tty {
                    let (tx, rx) = mpsc::channel();
                    *active_stdin.lock().unwrap() = Some(tx);
                    Some(rx)
                } else {
                    *active_stdin.lock().unwrap() = None;
                    None
                };

                let tx_clone = Arc::clone(&chan_tx);
                let reaper_clone = Arc::clone(&reaper);
                let active_stdin_clone = Arc::clone(&active_stdin);
                let active_pty_clone = Arc::clone(&active_pty_fd);
                thread::spawn(move || {
                    if tty {
                        execute_rpc_command_pty(
                            &tx_clone,
                            &reaper_clone,
                            &active_pty_clone,
                            &argv,
                            &merged_env,
                            &effective_wd,
                            cols,
                            rows,
                            stdin_rx,
                        );
                    } else {
                        execute_rpc_command(
                            &tx_clone,
                            &reaper_clone,
                            &argv,
                            &merged_env,
                            &effective_wd,
                            stdin_rx,
                        );
                    }
                    active_pty_clone.store(-1, Ordering::SeqCst);
                    *active_stdin_clone.lock().unwrap() = None;
                });
            }
            HostRequest::RunInput => {
                if let Some(ref tx) = *active_stdin.lock().unwrap() {
                    let _ = tx.send(Some(bin_payload));
                }
            }
            HostRequest::RunStdinEof => {
                if let Some(tx) = active_stdin.lock().unwrap().take() {
                    let _ = tx.send(None);
                }
            }
            HostRequest::RunResize { cols, rows } => {
                let fd = active_pty_fd.load(Ordering::SeqCst);
                if fd >= 0 && cols > 0 && rows > 0 {
                    set_pty_winsize(fd, cols, rows);
                }
            }
            HostRequest::SyncAndShutdown => {
                shutting_down.store(true, Ordering::SeqCst);

                // Gracefully terminate the primary workload process group (SIGTERM -> SIGKILL).
                let wl_pid = workload_pid.load(Ordering::SeqCst);
                if wl_pid > 0 {
                    unsafe {
                        libc::kill(-wl_pid, libc::SIGTERM);
                    }
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while workload_pid.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(20));
                    }
                    if workload_pid.load(Ordering::SeqCst) > 0 {
                        unsafe {
                            libc::kill(-wl_pid, libc::SIGKILL);
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }

                unsafe { libc::sync() };
                {
                    let mut guard = chan_tx.lock().unwrap();
                    let _ = write_frame(&mut *guard, &GuestEvent::ShutdownAck, &[]);
                    let _ = guard.flush();
                    unsafe {
                        libc::tcdrain(guard.as_raw_fd());
                    }
                }
                thread::sleep(Duration::from_millis(25));
                clean_shutdown();
            }
            _ => {
                let _ = write_event_locked(
                    &chan_tx,
                    &GuestEvent::Error {
                        message: "unsupported request in run mode".into(),
                    },
                    &[],
                );
            }
        }
    }
}

fn open_pty(cols: u16, rows: u16) -> io::Result<(File, File)> {
    let ptmx = CString::new("/dev/ptmx").unwrap();
    let master_fd = unsafe { libc::open(ptmx.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if master_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let master = unsafe { File::from_raw_fd(master_fd) };

    let unlock: libc::c_int = 0;
    if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSPTLCK as _, &unlock) } < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut ptn: libc::c_uint = 0;
    if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCGPTN as _, &mut ptn) } < 0 {
        return Err(io::Error::last_os_error());
    }

    set_pty_winsize(
        master.as_raw_fd(),
        if cols > 0 { cols } else { 80 },
        if rows > 0 { rows } else { 24 },
    );

    let slave_path = CString::new(format!("/dev/pts/{ptn}")).unwrap();
    let slave_fd = unsafe {
        libc::open(
            slave_path.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let slave = unsafe { File::from_raw_fd(slave_fd) };

    Ok((master, slave))
}

fn set_pty_winsize(fd: libc::c_int, cols: u16, rows: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        let _ = libc::ioctl(fd, libc::TIOCSWINSZ as _, &ws);
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_rpc_command_pty(
    chan_tx: &Mutex<File>,
    reaper: &Mutex<ReaperState>,
    active_pty_fd: &AtomicI32,
    argv: &[String],
    env: &BTreeMap<String, String>,
    workdir: &str,
    cols: u16,
    rows: u16,
    stdin_rx: Option<mpsc::Receiver<Option<Vec<u8>>>>,
) {
    if argv.is_empty() {
        let _ = write_event_locked(
            chan_tx,
            &GuestEvent::Error {
                message: "exec argv cannot be empty".into(),
            },
            &[],
        );
        return;
    }

    let (mut master_rx, slave) = match open_pty(cols, rows) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = write_event_locked(
                chan_tx,
                &GuestEvent::Error {
                    message: format!("failed to allocate guest PTY (/dev/ptmx): {e}"),
                },
                &[],
            );
            return;
        }
    };

    let slave_fd = slave.as_raw_fd();
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(workdir)
        .env_clear()
        .envs(env);

    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            let _ = libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0);
            libc::dup2(slave_fd, 0);
            libc::dup2(slave_fd, 1);
            libc::dup2(slave_fd, 2);
            Ok(())
        });
    }

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = write_event_locked(
                chan_tx,
                &GuestEvent::Error {
                    message: format!("failed to spawn '{}': {e}", argv[0]),
                },
                &[],
            );
            return;
        }
    };

    // Close slave fd in parent so EOF/EIO is delivered on master once child closes its TTY.
    drop(slave);

    let child_pid = child.id() as libc::pid_t;
    let exit_wait = reaper.lock().unwrap().wait_channel(child_pid);
    active_pty_fd.store(master_rx.as_raw_fd(), Ordering::SeqCst);

    if let (Ok(mut master_tx), Some(rx)) = (master_rx.try_clone(), stdin_rx) {
        thread::spawn(move || {
            while let Ok(Some(bytes)) = rx.recv() {
                if master_tx.write_all(&bytes).is_err() {
                    break;
                }
            }
        });
    }

    let mut buf = [0u8; 8192];
    loop {
        match master_rx.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if write_event_locked(
                    chan_tx,
                    &GuestEvent::RunOutput { is_stderr: false },
                    &buf[..n],
                )
                .is_err()
                {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // Linux returns EIO on PTY master read once all slave descriptors are closed.
            Err(_) => break,
        }
    }

    active_pty_fd.store(-1, Ordering::SeqCst);

    let exit_code = match exit_wait {
        Ok(code) => code,
        Err(rx) => rx.recv().unwrap_or(1),
    };

    let _ = write_event_locked(chan_tx, &GuestEvent::RunExit { exit_code }, &[]);
}

fn execute_rpc_command(
    chan_tx: &Mutex<File>,
    reaper: &Mutex<ReaperState>,
    argv: &[String],
    env: &BTreeMap<String, String>,
    workdir: &str,
    stdin_rx: Option<mpsc::Receiver<Option<Vec<u8>>>>,
) {
    if argv.is_empty() {
        let _ = write_event_locked(
            chan_tx,
            &GuestEvent::Error {
                message: "exec argv cannot be empty".into(),
            },
            &[],
        );
        return;
    }

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(workdir)
        .env_clear()
        .envs(env)
        .stdin(if stdin_rx.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = write_event_locked(
                chan_tx,
                &GuestEvent::Error {
                    message: format!("failed to spawn '{}': {e}", argv[0]),
                },
                &[],
            );
            return;
        }
    };

    let child_pid = child.id() as libc::pid_t;
    let exit_wait = reaper.lock().unwrap().wait_channel(child_pid);

    if let (Some(mut child_stdin), Some(rx)) = (child.stdin.take(), stdin_rx) {
        thread::spawn(move || {
            while let Ok(Some(bytes)) = rx.recv() {
                if child_stdin.write_all(&bytes).is_err() {
                    break;
                }
                let _ = child_stdin.flush();
            }
            // Drop closes stdin pipe (EOF to child).
        });
    }

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut buf = [0u8; 8192];

    while stdout.is_some() || stderr.is_some() {
        let mut fds = [
            libc::pollfd {
                fd: stdout.as_ref().map_or(-1, |f| f.as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stderr.as_ref().map_or(-1, |f| f.as_raw_fd()),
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

        if fds[0].revents != 0 {
            if let Some(ref mut out) = stdout {
                match out.read(&mut buf) {
                    Ok(0) => stdout = None,
                    Ok(n) => {
                        let _ = write_event_locked(
                            chan_tx,
                            &GuestEvent::RunOutput { is_stderr: false },
                            &buf[..n],
                        );
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => stdout = None,
                }
            }
        }

        if fds[1].revents != 0 {
            if let Some(ref mut err_pipe) = stderr {
                match err_pipe.read(&mut buf) {
                    Ok(0) => stderr = None,
                    Ok(n) => {
                        let _ = write_event_locked(
                            chan_tx,
                            &GuestEvent::RunOutput { is_stderr: true },
                            &buf[..n],
                        );
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => stderr = None,
                }
            }
        }
    }

    let exit_code = match exit_wait {
        Ok(code) => code,
        Err(rx) => rx.recv().unwrap_or(1),
    };

    let _ = write_event_locked(chan_tx, &GuestEvent::RunExit { exit_code }, &[]);
}

fn reap_zombies() {
    loop {
        let mut status: libc::c_int = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            break;
        }
    }
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

fn drain_tty() {
    let tty = CString::new("/dev/ttyS0").unwrap();
    unsafe {
        let fd = libc::open(tty.as_ptr(), libc::O_WRONLY | libc::O_NOCTTY);
        if fd >= 0 {
            let _ = libc::tcdrain(fd);
            libc::close(fd);
        }
    }
}

fn clean_shutdown() -> ! {
    drain_tty();
    unsafe {
        libc::sync();
    }
    remount_root(true);
    unsafe {
        libc::sync();
        // Triggers i8042 reset (reboot=k on kernel cmdline), cleanly exiting the KVM vCPU loop.
        libc::reboot(libc::LINUX_REBOOT_CMD_RESTART);
        libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF);
    }
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}
