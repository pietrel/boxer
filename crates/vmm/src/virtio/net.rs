//! VirtIO-Net device (`VIRTIO_ID_NET = 1`) supporting both:
//! - Linux TAP interfaces (`/dev/net/tun` with `IFF_TAP | IFF_NO_PI`)
//! - Unix domain socket frame transport (4-byte big-endian length-prefixed Ethernet frames,
//!   compatible with `gvproxy` / `vfkit` / `passt` / QEMU socket backends, plus `SOCK_DGRAM`).

use crate::virtio::{Epoll, VIRTIO_F_VERSION_1, VIRTIO_ID_NET, VirtioDevice, signal_used_queue};
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::thread::{self, JoinHandle};
use tracing::{debug, error, warn};
use virtio_queue::{Queue, QueueT};
use vm_memory::{Bytes, GuestMemoryMmap};
use vmm_sys_util::eventfd::EventFd;

const QUEUE_SIZE: u16 = 256;
const VIRTIO_NET_HDR_SIZE: usize = 12;
const MAX_ETH_FRAME_SIZE: usize = 65536;

// VirtIO-Net features
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;
const VIRTIO_NET_S_LINK_UP: u16 = 1;

// Linux TUN/TAP ioctl constants
const TUNSETIFF: libc::c_ulong = 0x4004_54CA;
const IFF_TAP: libc::c_short = 0x0002;
const IFF_NO_PI: libc::c_short = 0x1000;

const TOKEN_RX_QUEUE: u64 = 1;
const TOKEN_TX_QUEUE: u64 = 2;
const TOKEN_BACKEND: u64 = 3;
const TOKEN_KILL: u64 = 4;

/// Configuration for the VirtIO-Net device backend.
#[derive(Debug, Clone)]
pub enum NetBackendConfig {
    /// Attach to an existing host TAP interface (e.g. `tap0`).
    Tap { ifname: String },
    /// Connect to a Unix `SOCK_STREAM` socket using 4-byte BE length-prefixed Ethernet frames
    /// (compatible with `gvproxy`, `passt`, QEMU `-netdev stream`).
    UnixStream { path: PathBuf },
    /// Connect to a Unix `SOCK_DGRAM` socket carrying raw Ethernet frames.
    UnixDatagram { path: PathBuf },
}

/// Full configuration for creating a `VirtioNet` device.
#[derive(Debug, Clone)]
pub struct VirtioNetConfig {
    pub mac: [u8; 6],
    pub backend: NetBackendConfig,
}

impl VirtioNetConfig {
    pub fn default_mac() -> [u8; 6] {
        [0x02, 0x42, 0xAC, 0x11, 0x00, 0x02]
    }
}

enum NetBackend {
    Tap(File),
    UnixStream {
        stream: UnixStream,
        rx_len_buf: [u8; 4],
        rx_len_filled: usize,
        rx_frame: Vec<u8>,
        rx_frame_filled: usize,
        tx_queue: VecDeque<u8>,
    },
    UnixDatagram(UnixDatagram),
}

impl NetBackend {
    fn open(cfg: &NetBackendConfig) -> Result<Self> {
        match cfg {
            NetBackendConfig::Tap { ifname } => {
                let file = open_tap(ifname)?;
                Ok(NetBackend::Tap(file))
            }
            NetBackendConfig::UnixStream { path } => {
                let stream = UnixStream::connect(path).with_context(|| {
                    format!("failed to connect to net unix stream {}", path.display())
                })?;
                stream.set_nonblocking(true)?;
                Ok(NetBackend::UnixStream {
                    stream,
                    rx_len_buf: [0u8; 4],
                    rx_len_filled: 0,
                    rx_frame: Vec::new(),
                    rx_frame_filled: 0,
                    tx_queue: VecDeque::new(),
                })
            }
            NetBackendConfig::UnixDatagram { path } => {
                let sock = UnixDatagram::unbound().context("failed to create unix datagram")?;
                sock.connect(path).with_context(|| {
                    format!("failed to connect to net unix dgram {}", path.display())
                })?;
                sock.set_nonblocking(true)?;
                Ok(NetBackend::UnixDatagram(sock))
            }
        }
    }

    fn raw_fd(&self) -> libc::c_int {
        match self {
            NetBackend::Tap(f) => f.as_raw_fd(),
            NetBackend::UnixStream { stream, .. } => stream.as_raw_fd(),
            NetBackend::UnixDatagram(s) => s.as_raw_fd(),
        }
    }

    /// Try to read one complete raw Ethernet frame without blocking.
    fn try_read_frame(&mut self) -> io::Result<Option<Vec<u8>>> {
        match self {
            NetBackend::Tap(file) => {
                let mut buf = vec![0u8; MAX_ETH_FRAME_SIZE];
                match file.read(&mut buf) {
                    Ok(0) => Ok(None),
                    Ok(n) => {
                        buf.truncate(n);
                        Ok(Some(buf))
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                    Err(e) => Err(e),
                }
            }
            NetBackend::UnixDatagram(sock) => {
                let mut buf = vec![0u8; MAX_ETH_FRAME_SIZE];
                match sock.recv(&mut buf) {
                    Ok(0) => Ok(None),
                    Ok(n) => {
                        buf.truncate(n);
                        Ok(Some(buf))
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                    Err(e) => Err(e),
                }
            }
            NetBackend::UnixStream {
                stream,
                rx_len_buf,
                rx_len_filled,
                rx_frame,
                rx_frame_filled,
                ..
            } => {
                if *rx_len_filled < 4 {
                    match stream.read(&mut rx_len_buf[*rx_len_filled..]) {
                        Ok(0) => return Ok(None),
                        Ok(n) => *rx_len_filled += n,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                        Err(e) => return Err(e),
                    }
                    if *rx_len_filled < 4 {
                        return Ok(None);
                    }
                    let frame_len = u32::from_be_bytes(*rx_len_buf) as usize;
                    if frame_len == 0 || frame_len > MAX_ETH_FRAME_SIZE {
                        *rx_len_filled = 0;
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid ethernet frame length: {frame_len}"),
                        ));
                    }
                    rx_frame.resize(frame_len, 0);
                    *rx_frame_filled = 0;
                }

                while *rx_frame_filled < rx_frame.len() {
                    match stream.read(&mut rx_frame[*rx_frame_filled..]) {
                        Ok(0) => return Ok(None),
                        Ok(n) => *rx_frame_filled += n,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                        Err(e) => return Err(e),
                    }
                }

                *rx_len_filled = 0;
                *rx_frame_filled = 0;
                Ok(Some(std::mem::take(rx_frame)))
            }
        }
    }

    /// Queue/send one complete raw Ethernet frame to the host backend.
    fn write_frame(&mut self, frame: &[u8]) {
        match self {
            NetBackend::Tap(file) => {
                let _ = file.write_all(frame);
            }
            NetBackend::UnixDatagram(sock) => {
                let _ = sock.send(frame);
            }
            NetBackend::UnixStream {
                stream, tx_queue, ..
            } => {
                let len = frame.len() as u32;
                tx_queue.extend(len.to_be_bytes());
                tx_queue.extend(frame);
                flush_stream_tx(stream, tx_queue);
            }
        }
    }

    fn flush_tx(&mut self) {
        if let NetBackend::UnixStream {
            stream, tx_queue, ..
        } = self
        {
            flush_stream_tx(stream, tx_queue);
        }
    }

    fn has_pending_tx(&self) -> bool {
        match self {
            NetBackend::UnixStream { tx_queue, .. } => !tx_queue.is_empty(),
            _ => false,
        }
    }
}

fn flush_stream_tx(stream: &mut UnixStream, tx_queue: &mut VecDeque<u8>) {
    while !tx_queue.is_empty() {
        let (front, _) = tx_queue.as_slices();
        if front.is_empty() {
            tx_queue.make_contiguous();
            continue;
        }
        match stream.write(front) {
            Ok(0) => break,
            Ok(n) => {
                tx_queue.drain(..n);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => {
                tx_queue.clear();
                break;
            }
        }
    }
}

#[repr(C)]
struct IfReq {
    ifr_name: [libc::c_char; libc::IFNAMSIZ],
    ifr_flags: libc::c_short,
    _pad: [u8; 22],
}

fn open_tap(ifname: &str) -> Result<File> {
    if ifname.len() >= libc::IFNAMSIZ {
        bail!("TAP interface name '{ifname}' exceeds IFNAMSIZ");
    }

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(Path::new("/dev/net/tun"))
        .context("failed to open /dev/net/tun")?;

    let mut ifr = IfReq {
        ifr_name: [0; libc::IFNAMSIZ],
        ifr_flags: IFF_TAP | IFF_NO_PI,
        _pad: [0; 22],
    };
    for (i, b) in ifname.bytes().enumerate() {
        ifr.ifr_name[i] = b as libc::c_char;
    }

    let rc = unsafe { libc::ioctl(file.as_raw_fd(), TUNSETIFF as _, &mut ifr) };
    if rc < 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("TUNSETIFF ioctl failed for TAP '{ifname}'"));
    }

    Ok(file)
}

struct WorkerHandle {
    kill_evt: EventFd,
    join: JoinHandle<()>,
}

/// VirtIO-Net device.
pub struct VirtioNet {
    mac: [u8; 6],
    backend: Option<NetBackend>,
    worker: Option<WorkerHandle>,
}

impl VirtioNet {
    pub fn new(config: &VirtioNetConfig) -> Result<Self> {
        let backend = NetBackend::open(&config.backend)?;
        Ok(Self {
            mac: config.mac,
            backend: Some(backend),
            worker: None,
        })
    }

    /// Construct a `VirtioNet` directly from an already-connected `UnixStream` (useful in tests).
    pub fn from_unix_stream(mac: [u8; 6], stream: UnixStream) -> Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            mac,
            backend: Some(NetBackend::UnixStream {
                stream,
                rx_len_buf: [0u8; 4],
                rx_len_filled: 0,
                rx_frame: Vec::new(),
                rx_frame_filled: 0,
                tx_queue: VecDeque::new(),
            }),
            worker: None,
        })
    }
}

impl VirtioDevice for VirtioNet {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_NET
    }

    fn queue_max_sizes(&self) -> &[u16] {
        // Queue 0: rx (Host -> Guest), Queue 1: tx (Guest -> Host)
        &[QUEUE_SIZE, QUEUE_SIZE]
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // virtio_net_config:
        //   0..6: mac
        //   6..8: status (VIRTIO_NET_S_LINK_UP = 1)
        let mut config = [0u8; 8];
        config[0..6].copy_from_slice(&self.mac);
        config[6..8].copy_from_slice(&VIRTIO_NET_S_LINK_UP.to_le_bytes());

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

        let backend = self
            .backend
            .take()
            .context("VirtioNet backend already consumed")?;

        let kill_evt = EventFd::new(libc::EFD_NONBLOCK).context("failed to create net kill_evt")?;
        let kill_evt_thread = kill_evt.try_clone()?;

        let join = thread::Builder::new()
            .name("virtio-net".into())
            .spawn(move || {
                if let Err(err) = run_net_worker(
                    backend,
                    mem,
                    interrupt_status,
                    irq_evt,
                    rx_queue,
                    tx_queue,
                    rx_evt,
                    tx_evt,
                    kill_evt_thread,
                ) {
                    error!("virtio-net worker exited with error: {err:#}");
                }
            })
            .context("failed to spawn virtio-net worker thread")?;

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
fn run_net_worker(
    mut backend: NetBackend,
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
    epoll.add(backend.raw_fd(), libc::EPOLLIN as u32, TOKEN_BACKEND)?;

    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
    let mut tx_frame = Vec::with_capacity(2048);
    let mut pending_rx: VecDeque<Vec<u8>> = VecDeque::new();
    let mut out_armed = false;

    loop {
        let n = epoll.wait(&mut events, -1)?;
        for ev in &events[..n] {
            match ev.u64 {
                TOKEN_KILL => {
                    debug!("virtio-net worker received kill signal");
                    return Ok(());
                }
                TOKEN_TX_QUEUE => {
                    let _ = tx_evt.read();
                    let mut used_any = false;
                    while let Some(chain) = tx_queue.pop_descriptor_chain(Arc::clone(&mem)) {
                        let head = chain.head_index();
                        tx_frame.clear();
                        for desc in chain {
                            let len = desc.len() as usize;
                            let start = tx_frame.len();
                            tx_frame.resize(start + len, 0);
                            if mem.read_slice(&mut tx_frame[start..], desc.addr()).is_err() {
                                tx_frame.truncate(start);
                                break;
                            }
                        }
                        if tx_frame.len() > VIRTIO_NET_HDR_SIZE {
                            backend.write_frame(&tx_frame[VIRTIO_NET_HDR_SIZE..]);
                        }
                        if let Err(err) = tx_queue.add_used(mem.as_ref(), head, 0) {
                            warn!("virtio-net tx add_used error: {err:?}");
                        }
                        used_any = true;
                    }
                    if used_any {
                        signal_used_queue(&interrupt_status, &irq_evt);
                    }
                }
                TOKEN_RX_QUEUE => {
                    let _ = rx_evt.read();
                    deliver_pending_rx(
                        &mut pending_rx,
                        &mem,
                        &mut rx_queue,
                        &interrupt_status,
                        &irq_evt,
                    );
                }
                TOKEN_BACKEND => {
                    if (ev.events & (libc::EPOLLOUT as u32)) != 0 {
                        backend.flush_tx();
                    }
                    if (ev.events & (libc::EPOLLIN as u32)) != 0 {
                        while let Ok(Some(frame)) = backend.try_read_frame() {
                            if pending_rx.len() < 128 {
                                pending_rx.push_back(frame);
                            }
                        }
                        deliver_pending_rx(
                            &mut pending_rx,
                            &mem,
                            &mut rx_queue,
                            &interrupt_status,
                            &irq_evt,
                        );
                    }
                }
                _ => {}
            }
        }

        let want_out = backend.has_pending_tx();
        if want_out != out_armed {
            let flags = (libc::EPOLLIN as u32) | if want_out { libc::EPOLLOUT as u32 } else { 0 };
            let _ = epoll.modify(backend.raw_fd(), flags, TOKEN_BACKEND);
            out_armed = want_out;
        }
    }
}

fn deliver_pending_rx(
    pending_rx: &mut VecDeque<Vec<u8>>,
    mem: &Arc<GuestMemoryMmap>,
    rx_queue: &mut Queue,
    interrupt_status: &AtomicU32,
    irq_evt: &EventFd,
) {
    let mut used_any = false;
    while let Some(frame) = pending_rx.front() {
        let Some(chain) = rx_queue.pop_descriptor_chain(Arc::clone(mem)) else {
            break;
        };
        let head = chain.head_index();

        // Build 12-byte zeroed virtio_net_hdr_v1 (num_buffers = 1) + raw Ethernet frame.
        let mut packet = Vec::with_capacity(VIRTIO_NET_HDR_SIZE + frame.len());
        let mut hdr = [0u8; VIRTIO_NET_HDR_SIZE];
        hdr[10..12].copy_from_slice(&1u16.to_le_bytes()); // num_buffers = 1
        packet.extend_from_slice(&hdr);
        packet.extend_from_slice(frame);

        let mut offset = 0usize;
        for desc in chain {
            if !desc.is_write_only() || offset >= packet.len() {
                continue;
            }
            let take = (desc.len() as usize).min(packet.len() - offset);
            if mem
                .write_slice(&packet[offset..offset + take], desc.addr())
                .is_err()
            {
                break;
            }
            offset += take;
        }

        if let Err(err) = rx_queue.add_used(mem.as_ref(), head, offset as u32) {
            warn!("virtio-net rx add_used error: {err:?}");
        }
        pending_rx.pop_front();
        used_any = true;
    }

    if used_any {
        signal_used_queue(interrupt_status, irq_evt);
    }
}
