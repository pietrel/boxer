//! VirtIO-MMIO v2 (modern) register transport and address-space bus.

use crate::virtio::{
    STATUS_DRIVER_OK, STATUS_FAILED, STATUS_FEATURES_OK, VirtioDevice,
};
use anyhow::{Context, Result};
use kvm_ioctls::{IoEventAddress, VmFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tracing::{debug, error, warn};
use virtio_queue::{Queue, QueueT};
use vm_memory::GuestMemoryMmap;
use vmm_sys_util::eventfd::EventFd;

// VirtIO-MMIO v2 register offsets (VirtIO Spec §4.2.2)
const MAGIC_VALUE_REG: u64 = 0x000;
const VERSION_REG: u64 = 0x004;
const DEVICE_ID_REG: u64 = 0x008;
const VENDOR_ID_REG: u64 = 0x00C;
const DEVICE_FEATURES_REG: u64 = 0x010;
const DEVICE_FEATURES_SEL_REG: u64 = 0x014;
const DRIVER_FEATURES_REG: u64 = 0x020;
const DRIVER_FEATURES_SEL_REG: u64 = 0x024;
const QUEUE_SEL_REG: u64 = 0x030;
const QUEUE_NUM_MAX_REG: u64 = 0x034;
const QUEUE_NUM_REG: u64 = 0x038;
const QUEUE_READY_REG: u64 = 0x044;
const QUEUE_NOTIFY_REG: u64 = 0x050;
const INTERRUPT_STATUS_REG: u64 = 0x060;
const INTERRUPT_ACK_REG: u64 = 0x064;
const STATUS_REG: u64 = 0x070;
const QUEUE_DESC_LOW_REG: u64 = 0x080;
const QUEUE_DESC_HIGH_REG: u64 = 0x084;
const QUEUE_DRIVER_LOW_REG: u64 = 0x090;
const QUEUE_DRIVER_HIGH_REG: u64 = 0x094;
const QUEUE_DEVICE_LOW_REG: u64 = 0x0A0;
const QUEUE_DEVICE_HIGH_REG: u64 = 0x0A4;
const CONFIG_GENERATION_REG: u64 = 0x0FC;
const CONFIG_SPACE_START: u64 = 0x100;

pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
pub const VIRTIO_MMIO_VERSION: u32 = 2;
pub const BOXER_VENDOR_ID: u32 = 0x424F_5852; // "BOXR"

/// VirtIO-MMIO v2 transport wrapping a single `VirtioDevice`.
pub struct MmioTransport {
    device: Box<dyn VirtioDevice>,
    mem: Arc<GuestMemoryMmap>,
    irq_evt: EventFd,
    queue_evts: Vec<EventFd>,
    queues: Vec<Queue>,
    interrupt_status: Arc<AtomicU32>,
    device_features_sel: u32,
    driver_features_sel: u32,
    acked_features: u64,
    queue_sel: u32,
    device_status: u32,
    config_generation: u32,
    activated: bool,
}

impl MmioTransport {
    pub fn new(
        device: Box<dyn VirtioDevice>,
        mem: Arc<GuestMemoryMmap>,
        irq_evt: EventFd,
        queue_evts: Vec<EventFd>,
    ) -> Result<Self> {
        let queues = device
            .queue_max_sizes()
            .iter()
            .map(|&max_size| Queue::new(max_size).context("invalid virtqueue max size"))
            .collect::<Result<Vec<_>>>()?;

        Ok(Self {
            device,
            mem,
            irq_evt,
            queue_evts,
            queues,
            interrupt_status: Arc::new(AtomicU32::new(0)),
            device_features_sel: 0,
            driver_features_sel: 0,
            acked_features: 0,
            queue_sel: 0,
            device_status: 0,
            config_generation: 0,
            activated: false,
        })
    }

    fn current_queue(&self) -> Option<&Queue> {
        self.queues.get(self.queue_sel as usize)
    }

    fn current_queue_mut(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    /// Handle an MMIO read at `offset` within this device's 4 KiB window.
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        if offset >= CONFIG_SPACE_START {
            self.device.read_config(offset - CONFIG_SPACE_START, data);
            return;
        }

        if data.len() != 4 {
            warn!("VirtIO-MMIO read of unexpected len {} at offset 0x{offset:x}", data.len());
            data.fill(0);
            return;
        }

        let val: u32 = match offset {
            MAGIC_VALUE_REG => VIRTIO_MMIO_MAGIC,
            VERSION_REG => VIRTIO_MMIO_VERSION,
            DEVICE_ID_REG => self.device.device_type(),
            VENDOR_ID_REG => BOXER_VENDOR_ID,
            DEVICE_FEATURES_REG => {
                let feats = self.device.features();
                match self.device_features_sel {
                    0 => feats as u32,
                    1 => (feats >> 32) as u32,
                    _ => 0,
                }
            }
            QUEUE_NUM_MAX_REG => self
                .current_queue()
                .map(|q| u32::from(q.max_size()))
                .unwrap_or(0),
            QUEUE_READY_REG => self
                .current_queue()
                .map(|q| u32::from(q.ready()))
                .unwrap_or(0),
            INTERRUPT_STATUS_REG => self.interrupt_status.load(Ordering::SeqCst),
            STATUS_REG => self.device_status,
            CONFIG_GENERATION_REG => self.config_generation,
            _ => {
                warn!("VirtIO-MMIO read from write-only/unknown reg 0x{offset:x}");
                0
            }
        };

        data.copy_from_slice(&val.to_le_bytes());
    }

    /// Handle an MMIO write at `offset` within this device's 4 KiB window.
    pub fn write(&mut self, offset: u64, data: &[u8]) {
        if offset >= CONFIG_SPACE_START {
            self.device.write_config(offset - CONFIG_SPACE_START, data);
            return;
        }

        if data.len() != 4 {
            warn!("VirtIO-MMIO write of unexpected len {} at offset 0x{offset:x}", data.len());
            return;
        }

        let val = u32::from_le_bytes(data.try_into().unwrap());

        match offset {
            DEVICE_FEATURES_SEL_REG => self.device_features_sel = val,
            DRIVER_FEATURES_REG => {
                let mask = self.device.features();
                match self.driver_features_sel {
                    0 => {
                        self.acked_features = (self.acked_features & 0xFFFF_FFFF_0000_0000)
                            | (u64::from(val) & mask & 0xFFFF_FFFF);
                    }
                    1 => {
                        self.acked_features = (self.acked_features & 0x0000_0000_FFFF_FFFF)
                            | ((u64::from(val) << 32) & mask);
                    }
                    _ => {}
                }
            }
            DRIVER_FEATURES_SEL_REG => self.driver_features_sel = val,
            QUEUE_SEL_REG => self.queue_sel = val,
            QUEUE_NUM_REG => {
                if let Some(q) = self.current_queue_mut() {
                    q.set_size(val as u16);
                }
            }
            QUEUE_READY_REG => {
                if let Some(q) = self.current_queue_mut() {
                    q.set_ready(val == 1);
                }
            }
            QUEUE_NOTIFY_REG => {
                if let Some(evt) = self.queue_evts.get(val as usize) {
                    let _ = evt.write(1);
                }
            }
            INTERRUPT_ACK_REG => {
                self.interrupt_status.fetch_and(!val, Ordering::SeqCst);
            }
            STATUS_REG => self.update_status(val),
            QUEUE_DESC_LOW_REG => {
                if let Some(q) = self.current_queue_mut() {
                    q.set_desc_table_address(Some(val), None);
                }
            }
            QUEUE_DESC_HIGH_REG => {
                if let Some(q) = self.current_queue_mut() {
                    q.set_desc_table_address(None, Some(val));
                }
            }
            QUEUE_DRIVER_LOW_REG => {
                if let Some(q) = self.current_queue_mut() {
                    q.set_avail_ring_address(Some(val), None);
                }
            }
            QUEUE_DRIVER_HIGH_REG => {
                if let Some(q) = self.current_queue_mut() {
                    q.set_avail_ring_address(None, Some(val));
                }
            }
            QUEUE_DEVICE_LOW_REG => {
                if let Some(q) = self.current_queue_mut() {
                    q.set_used_ring_address(Some(val), None);
                }
            }
            QUEUE_DEVICE_HIGH_REG => {
                if let Some(q) = self.current_queue_mut() {
                    q.set_used_ring_address(None, Some(val));
                }
            }
            _ => {
                warn!("VirtIO-MMIO write to read-only/unknown reg 0x{offset:x} val=0x{val:x}");
            }
        }
    }

    fn update_status(&mut self, val: u32) {
        if val == 0 {
            self.reset();
            return;
        }

        self.device_status = val;

        if !self.activated && (val & STATUS_DRIVER_OK) != 0 {
            if (val & STATUS_FEATURES_OK) == 0 {
                warn!("VirtIO driver set DRIVER_OK without FEATURES_OK");
                self.device_status |= STATUS_FAILED;
                return;
            }
            if let Err(err) = self.activate() {
                error!(
                    "failed to activate VirtIO device type={}: {err:#}",
                    self.device.device_type()
                );
                self.device_status |= STATUS_FAILED;
            }
        }
    }

    fn activate(&mut self) -> Result<()> {
        for (idx, q) in self.queues.iter().enumerate() {
            if !q.is_valid(self.mem.as_ref()) {
                anyhow::bail!("virtqueue {idx} is not valid on activation");
            }
        }

        let active_queues = std::mem::take(&mut self.queues);
        let mut active_evts = Vec::with_capacity(self.queue_evts.len());
        for evt in &self.queue_evts {
            active_evts.push(evt.try_clone().context("failed to clone queue EventFd")?);
        }

        let irq_clone = self.irq_evt.try_clone().context("failed to clone irq EventFd")?;

        debug!(
            "activating VirtIO device type={} with {} queue(s), features=0x{:x}",
            self.device.device_type(),
            active_queues.len(),
            self.acked_features
        );

        self.device.activate(
            Arc::clone(&self.mem),
            Arc::clone(&self.interrupt_status),
            irq_clone,
            active_queues,
            active_evts,
            self.acked_features,
        )?;
        self.activated = true;
        Ok(())
    }

    pub fn reset(&mut self) {
        if self.activated {
            if let Err(err) = self.device.reset() {
                warn!("error resetting VirtIO device: {err:#}");
            }
            self.activated = false;
        }
        self.device_status = 0;
        self.acked_features = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.queue_sel = 0;
        self.interrupt_status.store(0, Ordering::SeqCst);
        self.queues = self
            .device
            .queue_max_sizes()
            .iter()
            .filter_map(|&max_size| Queue::new(max_size).ok())
            .collect();
    }
}

impl Drop for MmioTransport {
    fn drop(&mut self) {
        self.reset();
    }
}

struct MmioSlot {
    base: u64,
    size: u64,
    irq: u32,
    transport: Mutex<MmioTransport>,
}

/// Bus managing all registered VirtIO-MMIO devices in guest physical address space.
pub struct MmioBus {
    slots: Vec<MmioSlot>,
}

impl MmioBus {
    pub fn new() -> Self {
        Self { slots: Vec::new() }
    }

    /// Register a `VirtioDevice` at `[base, base + size)` wired to `irq` via KVM `irqfd`
    /// and per-queue `ioeventfd`s for fast queue notifications.
    pub fn register_device(
        &mut self,
        vm_fd: &VmFd,
        mem: Arc<GuestMemoryMmap>,
        base: u64,
        size: u64,
        irq: u32,
        device: Box<dyn VirtioDevice>,
    ) -> Result<()> {
        let irq_evt = crate::irq::register_irqfd(vm_fd, irq)?;

        let num_queues = device.queue_max_sizes().len();
        let mut queue_evts = Vec::with_capacity(num_queues);
        for q_idx in 0..num_queues {
            let evt = EventFd::new(libc::EFD_NONBLOCK)
                .context("failed to create virtqueue notify EventFd")?;
            vm_fd
                .register_ioevent(
                    &evt,
                    &IoEventAddress::Mmio(base + QUEUE_NOTIFY_REG),
                    q_idx as u32,
                )
                .with_context(|| {
                    format!(
                        "failed to register ioeventfd for MMIO 0x{:x} queue {q_idx}",
                        base + QUEUE_NOTIFY_REG
                    )
                })?;
            queue_evts.push(evt);
        }

        let transport = MmioTransport::new(device, mem, irq_evt, queue_evts)?;
        self.slots.push(MmioSlot {
            base,
            size,
            irq,
            transport: Mutex::new(transport),
        });
        Ok(())
    }

    /// Generate `virtio_mmio.device=4K@0x...:irq` kernel command line fragments.
    pub fn kernel_cmdline_args(&self) -> Vec<String> {
        self.slots
            .iter()
            .map(|s| format!("virtio_mmio.device={}K@0x{:x}:{}", s.size / 1024, s.base, s.irq))
            .collect()
    }

    pub fn read(&self, addr: u64, data: &mut [u8]) -> bool {
        for slot in &self.slots {
            if addr >= slot.base && addr + (data.len() as u64) <= slot.base + slot.size {
                if let Ok(t) = slot.transport.lock() {
                    t.read(addr - slot.base, data);
                }
                return true;
            }
        }
        false
    }

    pub fn write(&self, addr: u64, data: &[u8]) -> bool {
        for slot in &self.slots {
            if addr >= slot.base && addr + (data.len() as u64) <= slot.base + slot.size {
                if let Ok(mut t) = slot.transport.lock() {
                    t.write(addr - slot.base, data);
                }
                return true;
            }
        }
        false
    }

    /// Reset and tear down all attached VirtIO devices (flushing block storage, stopping workers).
    pub fn reset_all(&self) {
        for slot in &self.slots {
            if let Ok(mut t) = slot.transport.lock() {
                t.reset();
            }
        }
    }
}

impl Default for MmioBus {
    fn default() -> Self {
        Self::new()
    }
}
