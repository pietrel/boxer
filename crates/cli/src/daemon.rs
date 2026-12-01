//! Background per-container daemon (`boxer __daemon`):
//! owns the `MicroVm`, optional `ManagedPasst`, `console.log`, and serves
//! `control.sock` for `boxer ps`, `boxer exec`, and `boxer stop`.

use crate::common::{
    DEFAULT_PASST_GUEST_GW, DEFAULT_PASST_GUEST_IP, ManagedPasst, NetArgs, PortMapping, hex_encode,
    resolve_kernel,
};
use crate::state::{
    ContainerMeta, ContainerStatus, DaemonLaunchSpec, DaemonRequest, DaemonResponse,
    console_log_path, control_sock_path, launch_spec_path, load_meta, save_meta,
};
use anyhow::{Context, Result, bail};
use boxer_protocol::{
    GUEST_INIT_PATH, GuestEvent, HostRequest, read_frame, write_frame,
};
use boxer_vmm::{MicroVm, VmConfig};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use vmm_sys_util::eventfd::EventFd;

pub fn run_daemon(id: &str) -> Result<()> {
    let spec_path = launch_spec_path(id);
    let spec_bytes = fs::read(&spec_path)
        .with_context(|| format!("failed to read launch spec {}", spec_path.display()))?;
    let spec: DaemonLaunchSpec = serde_json::from_slice(&spec_bytes)?;
    let _ = fs::remove_file(&spec_path);

    let mut meta = load_meta(id)?;
    meta.pid = std::process::id();
    save_meta(&meta)?;

    if let Err(err) = run_daemon_inner(&spec, &mut meta) {
        meta.status = ContainerStatus::Failed;
        meta.error = Some(format!("{err:#}"));
        let _ = save_meta(&meta);
        let _ = fs::remove_file(control_sock_path(&spec.id));
        return Err(err);
    }

    Ok(())
}

fn run_daemon_inner(spec: &DaemonLaunchSpec, meta: &mut ContainerMeta) -> Result<()> {
    let kernel = resolve_kernel(spec.kernel.as_deref())?;
    let console_file = File::create(console_log_path(&spec.id))
        .context("failed to create container console.log")?;

    let mut net_args = NetArgs {
        net_tap: spec.net_tap.clone(),
        net_sock: spec.net_sock.clone(),
        net_dgram: spec.net_dgram.clone(),
        guest_ip: spec.guest_ip.clone(),
        guest_gw: spec.guest_gw.clone(),
        dns: spec.dns.clone(),
        mac: spec.mac.clone(),
    };

    let _managed_passt = if !spec.publish.is_empty() {
        let mappings: Vec<PortMapping> = spec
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
        Some(passt)
    } else {
        None
    };

    let mut vm_cfg = VmConfig::with_kernel(kernel);
    vm_cfg.rootfs_path = Some(spec.rootfs.clone());
    vm_cfg.memory_mib = spec.memory;
    vm_cfg.enable_console_rpc = true;
    vm_cfg.net = net_args.to_virtio_net_config()?;
    vm_cfg.serial_out = Some(Box::new(console_file));

    let mut extra = vec![
        format!("init={GUEST_INIT_PATH}"),
        "boxer.mode=run".to_string(),
        "boxer.detached=1".to_string(),
    ];
    if !spec.verbose {
        extra.push("quiet loglevel=3".to_string());
    }
    if !spec.command.is_empty() {
        let json = serde_json::to_vec(&spec.command)?;
        extra.push(format!("boxer.cmd={}", hex_encode(&json)));
    }
    extra.extend(net_args.guest_cmdline_args());
    vm_cfg.extra_cmdline = extra;

    let (vm, rpc_opt) = MicroVm::build(vm_cfg)?;
    let mut rpc = rpc_opt.context("VirtIO-Console RPC channel missing in daemon")?;
    rpc.set_read_timeout(Some(Duration::from_secs(30)))?;
    rpc.set_write_timeout(Some(Duration::from_secs(30)))?;

    let stop_handle = vm.stop_handle();
    let vm_done_evt = EventFd::new(libc::EFD_NONBLOCK).context("failed to create vm_done_evt")?;
    let vm_done_signal = vm_done_evt.try_clone()?;

    let vm_thread = thread::Builder::new()
        .name(format!("vm-{}", spec.id))
        .spawn(move || {
            let res = vm.run();
            let _ = vm_done_signal.write(1);
            res
        })
        .context("failed to spawn VM thread in daemon")?;

    // Wait for guest `boxer-init` to come online on /dev/hvc0.
    let ready_res: io::Result<(GuestEvent, Vec<u8>)> = read_frame(&mut rpc);
    match ready_res {
        Ok((GuestEvent::Ready { .. }, _)) => {}
        Ok((other, _)) => {
            stop_handle.store(true, Ordering::SeqCst);
            let _ = vm_thread.join();
            bail!("unexpected initial guest event: {other:?}");
        }
        Err(e) => {
            stop_handle.store(true, Ordering::SeqCst);
            let _ = vm_thread.join();
            bail!("guest failed to reach Ready over /dev/hvc0: {e}");
        }
    }

    rpc.set_read_timeout(None)?;
    rpc.set_write_timeout(None)?;

    let sock_path = control_sock_path(&spec.id);
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("failed to bind control socket {}", sock_path.display()))?;
    listener.set_nonblocking(true)?;

    meta.status = ContainerStatus::Running;
    meta.error = None;
    save_meta(meta)?;

    let rpc_rx = rpc;
    let rpc_tx = Arc::new(Mutex::new(rpc_rx.try_clone()?));
    let mut rpc_rx_opt = Some(rpc_rx);
    let mut stopped_by_user = false;

    // Event loop: accept control.sock clients or wake immediately when the VM exits on its own.
    loop {
        let mut fds = [
            libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: vm_done_evt.as_raw_fd(),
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
            // Guest workload exited on its own.
            break;
        }

        if (fds[0].revents & libc::POLLIN) != 0 {
            match listener.accept() {
                Ok((mut client, _)) => {
                    let _ = client.set_nonblocking(false);
                    if let Some(ref mut rx) = rpc_rx_opt {
                        let should_stop = handle_control_client(
                            &mut client,
                            rx,
                            &rpc_tx,
                            &stop_handle,
                            &vm_done_evt,
                        );
                        if should_stop {
                            stopped_by_user = true;
                            break;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
        }
    }

    // Tear down control socket, wait for VM thread (which fsyncs rootfs.ext4), update metadata.
    drop(listener);
    let _ = fs::remove_file(&sock_path);
    drop(rpc_rx_opt);

    let _ = vm_thread.join();

    meta.status = if stopped_by_user {
        ContainerStatus::Stopped
    } else {
        ContainerStatus::Exited
    };
    let _ = save_meta(meta);

    Ok(())
}

/// Handle a single `control.sock` client connection. Returns `true` if `Stop` was requested.
fn handle_control_client(
    client: &mut UnixStream,
    rpc_rx: &mut UnixStream,
    rpc_tx: &Arc<Mutex<UnixStream>>,
    stop_handle: &Arc<AtomicBool>,
    vm_done_evt: &EventFd,
) -> bool {
    let (req, _): (DaemonRequest, Vec<u8>) = match read_frame(client) {
        Ok(f) => f,
        Err(_) => return false,
    };

    match req {
        DaemonRequest::Ping => {
            let _ = write_frame(client, &DaemonResponse::Pong, &[]);
            false
        }
        DaemonRequest::Exec {
            argv,
            env,
            workdir,
            attach_stdin,
            tty,
            cols,
            rows,
        } => {
            // Send Run request to guest.
            {
                let mut tx = rpc_tx.lock().unwrap();
                if let Err(e) = write_frame(
                    &mut *tx,
                    &HostRequest::Run {
                        argv,
                        env,
                        workdir,
                        attach_stdin,
                        tty,
                        cols,
                        rows,
                    },
                    &[],
                ) {
                    let _ = write_frame(
                        client,
                        &DaemonResponse::Error {
                            message: format!("failed to send exec to guest: {e}"),
                        },
                        &[],
                    );
                    return false;
                }
            }

            // If client attached stdin or tty, relay ExecInput/ExecStdinEof/ExecResize on a helper thread.
            let exec_done = Arc::new(AtomicBool::new(false));
            let stdin_relay = if attach_stdin || tty {
                if let Ok(mut client_in) = client.try_clone() {
                    let tx_clone = Arc::clone(rpc_tx);
                    let done_clone = Arc::clone(&exec_done);
                    Some(thread::spawn(move || {
                        let fd = client_in.as_raw_fd();
                        while !done_clone.load(Ordering::Relaxed) {
                            let mut pfd = libc::pollfd {
                                fd,
                                events: libc::POLLIN,
                                revents: 0,
                            };
                            let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
                            if rc <= 0 {
                                continue;
                            }
                            if (pfd.revents & libc::POLLIN) == 0 {
                                let mut tx = tx_clone.lock().unwrap();
                                let _ = write_frame(&mut *tx, &HostRequest::RunStdinEof, &[]);
                                break;
                            }
                            match read_frame::<_, DaemonRequest>(&mut client_in) {
                                Ok((DaemonRequest::ExecInput, data)) => {
                                    let mut tx = tx_clone.lock().unwrap();
                                    if write_frame(&mut *tx, &HostRequest::RunInput, &data).is_err()
                                    {
                                        break;
                                    }
                                }
                                Ok((DaemonRequest::ExecResize { cols, rows }, _)) => {
                                    let mut tx = tx_clone.lock().unwrap();
                                    let _ = write_frame(
                                        &mut *tx,
                                        &HostRequest::RunResize { cols, rows },
                                        &[],
                                    );
                                }
                                Ok((DaemonRequest::ExecStdinEof, _)) => {
                                    let mut tx = tx_clone.lock().unwrap();
                                    let _ = write_frame(&mut *tx, &HostRequest::RunStdinEof, &[]);
                                    break;
                                }
                                _ => {
                                    let mut tx = tx_clone.lock().unwrap();
                                    let _ = write_frame(&mut *tx, &HostRequest::RunStdinEof, &[]);
                                    break;
                                }
                            }
                        }
                    }))
                } else {
                    None
                }
            } else {
                None
            };

            // Stream GuestEvent::RunOutput / RunExit / Error back to the client.
            loop {
                match read_frame::<_, GuestEvent>(rpc_rx) {
                    Ok((GuestEvent::RunOutput { is_stderr }, data)) => {
                        if write_frame(client, &DaemonResponse::ExecOutput { is_stderr }, &data)
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok((GuestEvent::RunExit { exit_code }, _)) => {
                        let _ = write_frame(client, &DaemonResponse::ExecExit { exit_code }, &[]);
                        break;
                    }
                    Ok((GuestEvent::Error { message }, _)) => {
                        let _ = write_frame(client, &DaemonResponse::Error { message }, &[]);
                        break;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let _ = write_frame(
                            client,
                            &DaemonResponse::Error {
                                message: format!("guest RPC disconnected: {e}"),
                            },
                            &[],
                        );
                        break;
                    }
                }
            }

            exec_done.store(true, Ordering::SeqCst);
            if let Some(handle) = stdin_relay {
                let _ = handle.join();
            }
            false
        }
        DaemonRequest::Stop => {
            // Request graceful guest shutdown (SIGTERM workload -> sync -> ro remount -> reboot=k).
            {
                let mut tx = rpc_tx.lock().unwrap();
                let _ = write_frame(&mut *tx, &HostRequest::SyncAndShutdown, &[]);
            }
            let _ = rpc_rx.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = read_frame::<_, GuestEvent>(rpc_rx);

            // Wait up to 3s for VM thread to exit; force-stop if still alive.
            let mut fds = [libc::pollfd {
                fd: vm_done_evt.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, 3000) };
            if rc <= 0 {
                stop_handle.store(true, Ordering::SeqCst);
            }

            let _ = write_frame(client, &DaemonResponse::Stopped, &[]);
            true
        }
        DaemonRequest::ExecInput | DaemonRequest::ExecStdinEof | DaemonRequest::ExecResize { .. } => false,
    }
}

/// Read the last `max_lines` of a container's `console.log` for startup diagnostics.
pub fn read_console_tail(id: &str, max_lines: usize) -> String {
    let mut text = String::new();
    if let Ok(mut f) = File::open(console_log_path(id)) {
        let _ = f.read_to_string(&mut text);
    }
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}
