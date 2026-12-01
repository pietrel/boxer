//! VirtIO-Block device (`VIRTIO_ID_BLOCK = 2`) backed by `rootfs.ext4`.

use crate::virtio::{Epoll, VIRTIO_F_VERSION_1, VIRTIO_ID_BLOCK, VirtioDevice, signal_used_queue};
use anyhow::{Context, Result};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::thread::{self, JoinHandle};
use tracing::{debug, error, warn};
use virtio_queue::{Queue, QueueT};
use vm_memory::{Bytes, GuestMemoryMmap};
use vmm_sys_util::eventfd::EventFd;

const QUEUE_SIZE: u16 = 256;
const SECTOR_SIZE: u64 = 512;

// VirtIO-Block feature bits
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

// VirtIO-Block request types
const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;

// VirtIO-Block response status codes
const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

const TOKEN_QUEUE: u64 = 1;
const TOKEN_KILL: u64 = 2;

const DISK_ID: &[u8] = b"boxer-rootfs\0\0\0\0\0\0\0\0";

struct WorkerHandle {
    kill_evt: EventFd,
    join: JoinHandle<()>,
}

/// VirtIO-Block device backed by a host file (`rootfs.ext4`).
pub struct VirtioBlock {
    file: Arc<File>,
    capacity_sectors: u64,
    worker: Option<WorkerHandle>,
}

impl VirtioBlock {
    pub fn new(file: File) -> Result<Self> {
        let len = file
            .metadata()
            .context("failed to stat block backing file")?
            .len();
        let capacity_sectors = len / SECTOR_SIZE;
        Ok(Self {
            file: Arc::new(file),
            capacity_sectors,
            worker: None,
        })
    }

    /// Explicitly flush all dirty buffers to host storage.
    pub fn sync_all(&self) -> Result<()> {
        self.file
            .sync_all()
            .context("failed to fsync VirtIO-Block backing file")
    }
}

impl VirtioDevice for VirtioBlock {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_BLOCK
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE]
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH | VIRTIO_BLK_F_BLK_SIZE
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // virtio_blk_config:
        //   0..8:   capacity (u64 LE, in 512-byte sectors)
        //   8..12:  size_max (u32)
        //   12..16: seg_max (u32)
        //   16..20: geometry (4 bytes)
        //   20..24: blk_size (u32 LE, 512)
        let mut config = [0u8; 24];
        config[0..8].copy_from_slice(&self.capacity_sectors.to_le_bytes());
        config[20..24].copy_from_slice(&(SECTOR_SIZE as u32).to_le_bytes());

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
        let queue = queues.remove(0);
        let queue_evt = queue_evts.remove(0);
        let kill_evt = EventFd::new(libc::EFD_NONBLOCK).context("failed to create blk kill_evt")?;
        let kill_evt_thread = kill_evt.try_clone()?;
        let file = Arc::clone(&self.file);
        let capacity_bytes = self.capacity_sectors * SECTOR_SIZE;

        let join = thread::Builder::new()
            .name("virtio-blk".into())
            .spawn(move || {
                if let Err(err) = run_blk_worker(
                    file,
                    capacity_bytes,
                    mem,
                    interrupt_status,
                    irq_evt,
                    queue,
                    queue_evt,
                    kill_evt_thread,
                ) {
                    error!("virtio-blk worker exited with error: {err:#}");
                }
            })
            .context("failed to spawn virtio-blk worker thread")?;

        self.worker = Some(WorkerHandle { kill_evt, join });
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            let _ = worker.kill_evt.write(1);
            let _ = worker.join.join();
        }
        self.sync_all()?;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn run_blk_worker(
    file: Arc<File>,
    capacity_bytes: u64,
    mem: Arc<GuestMemoryMmap>,
    interrupt_status: Arc<AtomicU32>,
    irq_evt: EventFd,
    mut queue: Queue,
    queue_evt: EventFd,
    kill_evt: EventFd,
) -> Result<()> {
    let epoll = Epoll::new()?;
    epoll.add(queue_evt.as_raw_fd(), libc::EPOLLIN as u32, TOKEN_QUEUE)?;
    epoll.add(kill_evt.as_raw_fd(), libc::EPOLLIN as u32, TOKEN_KILL)?;

    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 8];
    let mut io_buf = Vec::new();

    loop {
        let n = epoll.wait(&mut events, -1)?;
        for ev in &events[..n] {
            match ev.u64 {
                TOKEN_KILL => {
                    debug!("virtio-blk worker received kill signal");
                    let _ = file.sync_all();
                    return Ok(());
                }
                TOKEN_QUEUE => {
                    let _ = queue_evt.read();
                    let mut used_any = false;

                    while let Some(mut chain) = queue.pop_descriptor_chain(Arc::clone(&mem)) {
                        let head = chain.head_index();
                        let written = process_blk_request(
                            &file,
                            capacity_bytes,
                            &mem,
                            &mut chain,
                            &mut io_buf,
                        );
                        if let Err(err) = queue.add_used(mem.as_ref(), head, written) {
                            warn!("virtio-blk add_used error: {err:?}");
                        }
                        used_any = true;
                    }

                    if used_any {
                        signal_used_queue(&interrupt_status, &irq_evt);
                    }
                }
                _ => {}
            }
        }
    }
}

fn process_blk_request(
    file: &File,
    capacity_bytes: u64,
    mem: &GuestMemoryMmap,
    chain: &mut virtio_queue::DescriptorChain<Arc<GuestMemoryMmap>>,
    io_buf: &mut Vec<u8>,
) -> u32 {
    // Descriptor 0: 16-byte virtio_blk_outhdr { type_: u32, reserved: u32, sector: u64 }
    let Some(hdr_desc) = chain.next() else {
        return 0;
    };
    if hdr_desc.len() < 16 {
        return 0;
    }

    let mut hdr = [0u8; 16];
    if mem.read_slice(&mut hdr, hdr_desc.addr()).is_err() {
        return 0;
    }

    let req_type = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
    let sector = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
    let mut offset = sector.saturating_mul(SECTOR_SIZE);

    // Collect remaining descriptors; the last one is the 1-byte status descriptor.
    let remaining: Vec<_> = chain.collect();
    if remaining.is_empty() {
        return 0;
    }
    let (data_descs, status_desc) = (&remaining[..remaining.len() - 1], remaining[remaining.len() - 1]);

    let mut bytes_written_to_guest: u32 = 0;
    let status: u8 = match req_type {
        VIRTIO_BLK_T_IN => {
            let mut st = VIRTIO_BLK_S_OK;
            for desc in data_descs {
                let len = desc.len() as usize;
                if offset.saturating_add(len as u64) > capacity_bytes {
                    st = VIRTIO_BLK_S_IOERR;
                    break;
                }
                io_buf.resize(len, 0);
                if file.read_exact_at(io_buf, offset).is_err()
                    || mem.write_slice(io_buf, desc.addr()).is_err()
                {
                    st = VIRTIO_BLK_S_IOERR;
                    break;
                }
                offset += len as u64;
                bytes_written_to_guest = bytes_written_to_guest.saturating_add(desc.len());
            }
            st
        }
        VIRTIO_BLK_T_OUT => {
            let mut st = VIRTIO_BLK_S_OK;
            for desc in data_descs {
                let len = desc.len() as usize;
                if offset.saturating_add(len as u64) > capacity_bytes {
                    st = VIRTIO_BLK_S_IOERR;
                    break;
                }
                io_buf.resize(len, 0);
                if mem.read_slice(io_buf, desc.addr()).is_err()
                    || file.write_all_at(io_buf, offset).is_err()
                {
                    st = VIRTIO_BLK_S_IOERR;
                    break;
                }
                offset += len as u64;
            }
            st
        }
        VIRTIO_BLK_T_FLUSH => match file.sync_all() {
            Ok(()) => VIRTIO_BLK_S_OK,
            Err(_) => VIRTIO_BLK_S_IOERR,
        },
        VIRTIO_BLK_T_GET_ID => {
            if let Some(desc) = data_descs.first() {
                let n = DISK_ID.len().min(desc.len() as usize);
                if mem.write_slice(&DISK_ID[..n], desc.addr()).is_ok() {
                    bytes_written_to_guest = n as u32;
                    VIRTIO_BLK_S_OK
                } else {
                    VIRTIO_BLK_S_IOERR
                }
            } else {
                VIRTIO_BLK_S_IOERR
            }
        }
        _ => VIRTIO_BLK_S_UNSUPP,
    };

    if mem.write_slice(&[status], status_desc.addr()).is_ok() {
        bytes_written_to_guest = bytes_written_to_guest.saturating_add(1);
    }

    bytes_written_to_guest
}
