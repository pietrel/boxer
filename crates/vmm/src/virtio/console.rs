//! VirtIO-Console device (`VIRTIO_ID_CONSOLE = 3`) in single-port mode (`/dev/hvc0`).
//!
//! Bridges the guest's `/dev/hvc0` stream to a host-side `UnixStream` returned by
//! `VirtioConsole::new()`, providing a reliable, full-duplex binary RPC pipe completely
//! separate from the COM1 kernel boot console (`ttyS0`).

use crate::virtio::{
    Epoll, VIRTIO_F_VERSION_1, VIRTIO_ID_CONSOLE, VirtioDevice, signal_used_queue,
};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::thread::{self, JoinHandle};
use tracing::{debug, error, warn};
use virtio_queue::{Queue, QueueT};
use vm_memory::{Bytes, GuestMemoryMmap};
use vmm_sys_util::eventfd::EventFd;

const QUEUE_SIZE: u16 = 256;

const TOKEN_RX_QUEUE: u64 = 1;
const TOKEN_TX_QUEUE: u64 = 2;
const TOKEN_STREAM: u64 = 3;
const TOKEN_KILL: u64 = 4;

struct WorkerHandle {
    kill_evt: EventFd,
    join: JoinHandle<()>,
}

/// VirtIO-Console device exposing `/dev/hvc0` inside the guest.
pub struct VirtioConsole {
    device_stream: Option<UnixStream>,
    worker: Option<WorkerHandle>,
}

impl VirtioConsole {
    /// Create a `VirtioConsole` and return `(device, host_stream)`.
    ///
    /// The caller reads and writes framed RPC messages on `host_stream`.
    pub fn new() -> Result<(Self, UnixStream)> {
        let (host_stream, device_stream) =
            UnixStream::pair().context("failed to create UnixStream pair for VirtIO-Console")?;
        device_stream
            .set_nonblocking(true)
            .context("failed to set VirtIO-Console stream non-blocking")?;
        Ok((
            Self {
                device_stream: Some(device_stream),
                worker: None,
            },
            host_stream,
        ))
    }
}

impl VirtioDevice for VirtioConsole {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_CONSOLE
    }

    fn queue_max_sizes(&self) -> &[u16] {
        // Queue 0: receiveq (Host -> Guest), Queue 1: transmitq (Guest -> Host)
        &[QUEUE_SIZE, QUEUE_SIZE]
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // virtio_console_config:
        //   0..2: cols (80)
        //   2..4: rows (24)
        //   4..8: max_nr_ports (1)
        //   8..12: emerg_wr (0)
        let mut config = [0u8; 12];
        config[0..2].copy_from_slice(&80u16.to_le_bytes());
        config[2..4].copy_from_slice(&24u16.to_le_bytes());
        config[4..8].copy_from_slice(&1u32.to_le_bytes());

        let start = offset as usize;
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = config.get(start + i).copied().unwrap_or(0);
        }
    }

    fn activate(
        &mut self,
        mem: Arc<GuestMemoryMmap>,
        interrupt_status: Arc<AtomicU32>,
        irq_evt: EventFd,
        mut queues: Vec<Queue>,
        mut queue_evts: Vec<EventFd>,
        _acked_features: u64,
    ) -> Result<()> {
        let rx_queue = queues.remove(0);
        let tx_queue = queues.remove(0);
        let rx_evt = queue_evts.remove(0);
        let tx_evt = queue_evts.remove(0);

        let stream = self
            .device_stream
            .take()
            .context("VirtioConsole stream already consumed")?;

        let kill_evt =
            EventFd::new(libc::EFD_NONBLOCK).context("failed to create console kill_evt")?;
        let kill_evt_thread = kill_evt.try_clone()?;

        let join = thread::Builder::new()
            .name("virtio-console".into())
            .spawn(move || {
                if let Err(err) = run_console_worker(
                    stream,
                    mem,
                    interrupt_status,
                    irq_evt,
                    rx_queue,
                    tx_queue,
                    rx_evt,
                    tx_evt,
                    kill_evt_thread,
                ) {
                    error!("virtio-console worker exited with error: {err:#}");
                }
            })
            .context("failed to spawn virtio-console worker thread")?;

        self.worker = Some(WorkerHandle { kill_evt, join });
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            let _ = worker.kill_evt.write(1);
            let _ = worker.join.join();
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn run_console_worker(
    mut stream: UnixStream,
    mem: Arc<GuestMemoryMmap>,
    interrupt_status: Arc<AtomicU32>,
    irq_evt: EventFd,
    mut rx_queue: Queue,
    mut tx_queue: Queue,
    rx_evt: EventFd,
    tx_evt: EventFd,
    kill_evt: EventFd,
) -> Result<()> {
    let epoll = Epoll::new()?;
    epoll.add(rx_evt.as_raw_fd(), libc::EPOLLIN as u32, TOKEN_RX_QUEUE)?;
    epoll.add(tx_evt.as_raw_fd(), libc::EPOLLIN as u32, TOKEN_TX_QUEUE)?;
    epoll.add(kill_evt.as_raw_fd(), libc::EPOLLIN as u32, TOKEN_KILL)?;
    epoll.add(stream.as_raw_fd(), libc::EPOLLIN as u32, TOKEN_STREAM)?;

    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
    let mut to_host_buf: VecDeque<u8> = VecDeque::with_capacity(64 * 1024);
    let mut stream_in_armed = true;
    let mut stream_out_armed = false;
    let mut scratch = vec![0u8; 64 * 1024];

    let update_stream_interest =
        |epoll: &Epoll, fd: i32, want_in: bool, want_out: bool, cur_in: &mut bool, cur_out: &mut bool| {
            if want_in == *cur_in && want_out == *cur_out {
                return;
            }
            let mut flags = 0u32;
            if want_in {
                flags |= libc::EPOLLIN as u32;
            }
            if want_out {
                flags |= libc::EPOLLOUT as u32;
            }
            let _ = epoll.modify(fd, flags, TOKEN_STREAM);
            *cur_in = want_in;
            *cur_out = want_out;
        };

    loop {
        let n = epoll.wait(&mut events, -1)?;
        for ev in &events[..n] {
            match ev.u64 {
                TOKEN_KILL => {
                    debug!("virtio-console worker received kill signal");
                    return Ok(());
                }
                TOKEN_TX_QUEUE => {
                    let _ = tx_evt.read();
                    let mut used_any = false;
                    while let Some(chain) = tx_queue.pop_descriptor_chain(Arc::clone(&mem)) {
                        let head = chain.head_index();
                        for desc in chain {
                            let len = desc.len() as usize;
                            if len == 0 {
                                continue;
                            }
                            if scratch.len() < len {
                                scratch.resize(len, 0);
                            }
                            if mem.read_slice(&mut scratch[..len], desc.addr()).is_ok() {
                                to_host_buf.extend(&scratch[..len]);
                            }
                        }
                        if let Err(err) = tx_queue.add_used(mem.as_ref(), head, 0) {
                            warn!("virtio-console tx add_used error: {err:?}");
                        }
                        used_any = true;
                    }
                    if used_any {
                        signal_used_queue(&interrupt_status, &irq_evt);
                    }
                    flush_to_host(&mut stream, &mut to_host_buf);
                }
                TOKEN_RX_QUEUE => {
                    let _ = rx_evt.read();
                    // Guest posted new RX buffers: re-enable EPOLLIN and pump immediately.
                    if !stream_in_armed {
                        update_stream_interest(
                            &epoll,
                            stream.as_raw_fd(),
                            true,
                            stream_out_armed,
                            &mut stream_in_armed,
                            &mut stream_out_armed,
                        );
                    }
                    let exhausted_rx = pump_host_to_guest(
                        &mut stream,
                        &mem,
                        &mut rx_queue,
                        &interrupt_status,
                        &irq_evt,
                        &mut scratch,
                    );
                    if exhausted_rx {
                        update_stream_interest(
                            &epoll,
                            stream.as_raw_fd(),
                            false,
                            stream_out_armed,
                            &mut stream_in_armed,
                            &mut stream_out_armed,
                        );
                    }
                }
                TOKEN_STREAM => {
                    let ev_flags = ev.events;
                    if (ev_flags & (libc::EPOLLOUT as u32)) != 0 {
                        flush_to_host(&mut stream, &mut to_host_buf);
                    }
                    if (ev_flags & ((libc::EPOLLIN | libc::EPOLLHUP) as u32)) != 0 {
                        let exhausted_rx = pump_host_to_guest(
                            &mut stream,
                            &mem,
                            &mut rx_queue,
                            &interrupt_status,
                            &irq_evt,
                            &mut scratch,
                        );
                        if exhausted_rx {
                            // Pause EPOLLIN until guest posts more RX buffers so we don't spin.
                            update_stream_interest(
                                &epoll,
                                stream.as_raw_fd(),
                                false,
                                !to_host_buf.is_empty(),
                                &mut stream_in_armed,
                                &mut stream_out_armed,
                            );
                        }
                    }
                }
                _ => {}
            }
        }

        update_stream_interest(
            &epoll,
            stream.as_raw_fd(),
            stream_in_armed,
            !to_host_buf.is_empty(),
            &mut stream_in_armed,
            &mut stream_out_armed,
        );
    }
}

fn flush_to_host(stream: &mut UnixStream, buf: &mut VecDeque<u8>) {
    while !buf.is_empty() {
        let (front, _) = buf.as_slices();
        if front.is_empty() {
            buf.make_contiguous();
            continue;
        }
        match stream.write(front) {
            Ok(0) => break,
            Ok(n) => {
                buf.drain(..n);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                buf.clear();
                break;
            }
        }
    }
}

/// Read available host bytes into guest RX descriptor chains.
/// Returns `true` if host still has data (or might) but the guest RX queue ran out of buffers.
fn pump_host_to_guest(
    stream: &mut UnixStream,
    mem: &Arc<GuestMemoryMmap>,
    rx_queue: &mut Queue,
    interrupt_status: &AtomicU32,
    irq_evt: &EventFd,
    scratch: &mut Vec<u8>,
) -> bool {
    let mut used_any = false;
    let mut out_of_rx_buffers = false;

    loop {
        // Peek first so we don't pop a guest RX descriptor unless the host actually sent data.
        let mut peek = [0u8; 1];
        let rc = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                peek.as_mut_ptr().cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if rc == 0 {
            break; // EOF
        } else if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            // WouldBlock or other error
            break;
        }

        let Some(chain) = rx_queue.pop_descriptor_chain(Arc::clone(mem)) else {
            out_of_rx_buffers = true;
            break;
        };

        let head = chain.head_index();
        let mut total_written: u32 = 0;

        for desc in chain {
            if !desc.is_write_only() {
                continue;
            }
            let cap = desc.len() as usize;
            if cap == 0 {
                continue;
            }
            if scratch.len() < cap {
                scratch.resize(cap, 0);
            }
            match stream.read(&mut scratch[..cap]) {
                Ok(0) => break,
                Ok(n) => {
                    if mem.write_slice(&scratch[..n], desc.addr()).is_ok() {
                        total_written = total_written.saturating_add(n as u32);
                    }
                    if n < cap {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        if let Err(err) = rx_queue.add_used(mem.as_ref(), head, total_written) {
            warn!("virtio-console rx add_used error: {err:?}");
        }
        used_any = true;
    }

    if used_any {
        signal_used_queue(interrupt_status, irq_evt);
    }

    out_of_rx_buffers
}
