//! `boxer ps`, `boxer stop`, and `boxer exec` commands.

use crate::state::{
    ContainerStatus, DaemonRequest, DaemonResponse, control_sock_path, is_pid_alive,
    list_containers, resolve_container, save_meta,
};
use anyhow::{Context, Result, bail};
use boxer_protocol::{read_frame, write_frame};
use clap::Args;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Args)]
pub struct PsArgs {
    /// Show all containers (default shows only running containers).
    #[arg(short = 'a', long)]
    pub all: bool,
}

#[derive(Debug, Args)]
pub struct StopArgs {
    /// Container name, ID, or unique ID prefix.
    pub container: String,

    /// Force-kill the container daemon if graceful shutdown does not respond.
    #[arg(short = 'f', long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct ExecArgs {
    /// Keep STDIN open and forward host input to the guest command.
    #[arg(short = 'i', long)]
    pub interactive: bool,

    /// Put host STDIN into raw TTY mode while executing (use with -i).
    #[arg(short = 't', long)]
    pub tty: bool,

    /// Override working directory inside the container.
    #[arg(short = 'w', long)]
    pub workdir: Option<String>,

    /// Set environment variable(s) (`KEY=VALUE`, repeatable).
    #[arg(short = 'e', long = "env")]
    pub env: Vec<String>,

    /// Container name, ID, or unique ID prefix.
    pub container: String,

    /// Command and arguments to execute inside the running microVM.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
}

pub fn execute_ps(args: PsArgs) -> Result<()> {
    let mut containers = list_containers()?;
    if !args.all {
        containers.retain(|c| {
            matches!(c.status, ContainerStatus::Running | ContainerStatus::Starting)
        });
    }

    println!(
        "{:<12} {:<18} {:<10} {:<18} {}",
        "CONTAINER ID", "NAME", "STATUS", "PORTS", "ROOTFS"
    );
    for c in containers {
        let ports = if c.ports.is_empty() {
            "-".to_string()
        } else {
            c.ports.join(",")
        };
        println!(
            "{:<12} {:<18} {:<10} {:<18} {}",
            c.id,
            truncate(&c.name, 17),
            c.status,
            truncate(&ports, 17),
            c.rootfs
        );
    }
    Ok(())
}

pub fn execute_stop(args: StopArgs) -> Result<()> {
    let mut meta = resolve_container(&args.container, false)?;
    if !matches!(meta.status, ContainerStatus::Running | ContainerStatus::Starting) {
        println!("{}", meta.name);
        return Ok(());
    }

    let sock_path = control_sock_path(&meta.id);
    let mut stopped_cleanly = false;

    if !args.force {
        if let Ok(mut stream) = UnixStream::connect(&sock_path) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            if write_frame(&mut stream, &DaemonRequest::Stop, &[]).is_ok() {
                if let Ok((DaemonResponse::Stopped, _)) = read_frame(&mut stream) {
                    stopped_cleanly = true;
                }
            }
        }
    }

    if stopped_cleanly {
        // Wait briefly for daemon process to finish exiting and flushing ext4.
        let deadline = Instant::now() + Duration::from_secs(5);
        while is_pid_alive(meta.pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
    } else if is_pid_alive(meta.pid) {
        unsafe {
            libc::kill(meta.pid as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while is_pid_alive(meta.pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        if is_pid_alive(meta.pid) {
            unsafe {
                libc::kill(meta.pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }

    meta.status = ContainerStatus::Stopped;
    let _ = save_meta(&meta);
    let _ = fs::remove_file(&sock_path);

    println!("{}", meta.name);
    Ok(())
}

pub fn execute_exec(args: ExecArgs) -> Result<()> {
    let meta = resolve_container(&args.container, true)?;
    let sock_path = control_sock_path(&meta.id);

    let mut env = BTreeMap::new();
    for item in &args.env {
        let Some((k, v)) = item.split_once('=') else {
            bail!("invalid -e/--env '{item}' (expected KEY=VALUE)");
        };
        env.insert(k.to_string(), v.to_string());
    }

    let mut stream = UnixStream::connect(&sock_path).with_context(|| {
        format!(
            "failed to connect to container '{}' ({}) control socket",
            meta.name, meta.id
        )
    })?;

    let (cols, rows) = if args.tty {
        query_host_winsize(io::stdout().as_raw_fd())
            .or_else(|| query_host_winsize(io::stdin().as_raw_fd()))
            .unwrap_or((80, 24))
    } else {
        (0, 0)
    };

    write_frame(
        &mut stream,
        &DaemonRequest::Exec {
            argv: args.command.clone(),
            env,
            workdir: args.workdir.unwrap_or_default(),
            attach_stdin: args.interactive,
            tty: args.tty,
            cols,
            rows,
        },
        &[],
    )?;

    let _raw_guard = if args.tty {
        RawTermGuard::enter(io::stdin().as_raw_fd())
    } else {
        None
    };

    let done = Arc::new(AtomicBool::new(false));
    let stdin_handle = if args.interactive {
        let mut tx_stream = stream.try_clone()?;
        let done_clone = Arc::clone(&done);
        Some(thread::spawn(move || {
            let stdin_fd = io::stdin().as_raw_fd();
            let mut stdin = io::stdin();
            let mut buf = [0u8; 4096];
            while !done_clone.load(Ordering::Relaxed) {
                let mut pfd = libc::pollfd {
                    fd: stdin_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
                if rc <= 0 {
                    continue;
                }
                if (pfd.revents & libc::POLLIN) != 0 {
                    match stdin.read(&mut buf) {
                        Ok(0) => {
                            let _ = write_frame(&mut tx_stream, &DaemonRequest::ExecStdinEof, &[]);
                            break;
                        }
                        Ok(n) => {
                            if write_frame(&mut tx_stream, &DaemonRequest::ExecInput, &buf[..n])
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                } else if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                    let _ = write_frame(&mut tx_stream, &DaemonRequest::ExecStdinEof, &[]);
                    break;
                }
            }
        }))
    } else {
        None
    };

    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let mut exit_code = 0i32;

    loop {
        let (resp, data): (DaemonResponse, Vec<u8>) = match read_frame(&mut stream) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        };

        match resp {
            DaemonResponse::ExecOutput { is_stderr } => {
                if is_stderr {
                    let _ = stderr.write_all(&data);
                    let _ = stderr.flush();
                } else {
                    let _ = stdout.write_all(&data);
                    let _ = stdout.flush();
                }
            }
            DaemonResponse::ExecExit { exit_code: code } => {
                exit_code = code;
                break;
            }
            DaemonResponse::Error { message } => {
                done.store(true, Ordering::SeqCst);
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                drop(_raw_guard);
                bail!("exec failed: {message}");
            }
            _ => {}
        }
    }

    done.store(true, Ordering::SeqCst);
    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    drop(_raw_guard);

    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    Ok(())
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}…", &s[..max.saturating_sub(1)])
    }
}

fn query_host_winsize(fd: libc::c_int) -> Option<(u16, u16)> {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(fd, libc::TIOCGWINSZ as _, &mut ws) == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
            Some((ws.ws_col, ws.ws_row))
        } else {
            None
        }
    }
}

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
