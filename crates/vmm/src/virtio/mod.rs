//! VirtIO 1.1+ MMIO transport and device implementations (Block, Console, Net).

pub mod blk;
pub mod console;
pub mod mmio;
pub mod net;

use anyhow::Result;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use virtio_queue::Queue;
use vm_memory::GuestMemoryMmap;
use vmm_sys_util::eventfd::EventFd;

/// VirtIO device IDs (VirtIO Spec §5).
pub const VIRTIO_ID_NET: u32 = 1;
pub const VIRTIO_ID_BLOCK: u32 = 2;
pub const VIRTIO_ID_CONSOLE: u32 = 3;

/// Common VirtIO feature bits.
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

/// Interrupt status bit: device has used a buffer in at least one active virtqueue.
pub const VIRTIO_MMIO_INT_VRING: u32 = 1 << 0;
/// Interrupt status bit: device configuration space has changed.
pub const VIRTIO_MMIO_INT_CONFIG: u32 = 1 << 1;

/// Device status bits (VirtIO Spec §2.1).
pub const STATUS_ACKNOWLEDGE: u32 = 1;
pub const STATUS_DRIVER: u32 = 2;
pub const STATUS_DRIVER_OK: u32 = 4;
pub const STATUS_FEATURES_OK: u32 = 8;
pub const STATUS_FAILED: u32 = 128;

/// Trait implemented by all Boxer VirtIO devices attached to the MMIO transport.
pub trait VirtioDevice: Send {
    /// VirtIO device type ID (e.g. `VIRTIO_ID_BLOCK`).
    fn device_type(&self) -> u32;

    /// Maximum queue size for each virtqueue exposed by this device.
    fn queue_max_sizes(&self) -> &[u16];

    /// 64-bit feature bitmap offered by this device.
    fn features(&self) -> u64;

    /// Read from device-specific configuration space (offset relative to 0x100).
    fn read_config(&self, offset: u64, data: &mut [u8]);

    /// Write to device-specific configuration space (offset relative to 0x100).
    fn write_config(&self, _offset: u64, _data: &[u8]) {}

    /// Activate the device once the guest driver sets `DRIVER_OK`.
    fn activate(
        &mut self,
        mem: Arc<GuestMemoryMmap>,
        interrupt_status: Arc<AtomicU32>,
        irq_evt: EventFd,
        queues: Vec<Queue>,
        queue_evts: Vec<EventFd>,
        acked_features: u64,
    ) -> Result<()>;

    /// Stop background workers and reset device state (called on guest reset or VM teardown).
    fn reset(&mut self) -> Result<()>;
}

/// Helper to signal a VirtIO queue interrupt to the guest.
pub(crate) fn signal_used_queue(interrupt_status: &AtomicU32, irq_evt: &EventFd) {
    interrupt_status.fetch_or(VIRTIO_MMIO_INT_VRING, std::sync::atomic::Ordering::SeqCst);
    let _ = irq_evt.write(1);
}

/// Thin wrapper around Linux `epoll` syscalls for device worker threads.
pub(crate) struct Epoll {
    fd: libc::c_int,
}

impl Epoll {
    pub fn new() -> std::io::Result<Self> {
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    pub fn add(&self, raw_fd: libc::c_int, events: u32, token: u64) -> std::io::Result<()> {
        let mut ev = libc::epoll_event {
            events,
            u64: token,
        };
        let rc = unsafe { libc::epoll_ctl(self.fd, libc::EPOLL_CTL_ADD, raw_fd, &mut ev) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn modify(&self, raw_fd: libc::c_int, events: u32, token: u64) -> std::io::Result<()> {
        let mut ev = libc::epoll_event {
            events,
            u64: token,
        };
        let rc = unsafe { libc::epoll_ctl(self.fd, libc::EPOLL_CTL_MOD, raw_fd, &mut ev) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn wait(&self, events: &mut [libc::epoll_event], timeout_ms: i32) -> std::io::Result<usize> {
        loop {
            let n = unsafe {
                libc::epoll_wait(self.fd, events.as_mut_ptr(), events.len() as i32, timeout_ms)
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err);
            }
            return Ok(n as usize);
        }
    }
}

impl Drop for Epoll {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}
