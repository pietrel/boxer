//! Top-level `MicroVm` builder and lifecycle orchestrator.

use crate::cpu::{VcpuStopReason, create_and_configure_vcpu, run_vcpu_loop};
use crate::irq::{register_irqfd, setup_irq_chip};
use crate::layout::{COM1_IRQ, VIRTIO_IRQ_BASE, VIRTIO_MMIO_SIZE, VIRTIO_MMIO_START};
use crate::mem::{
    KernelImage, configure_boot_params, create_guest_memory, load_kernel_image, setup_page_tables,
};
use crate::mptable::setup_mptable;
use crate::serial::{SerialConsole, SerialInputHandle};
use crate::virtio::blk::VirtioBlock;
use crate::virtio::console::VirtioConsole;
use crate::virtio::mmio::MmioBus;
use crate::virtio::net::{VirtioNet, VirtioNetConfig};
use anyhow::{Context, Result};
use kvm_ioctls::{Kvm, VcpuFd, VmFd};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::info;
use vm_memory::GuestMemoryMmap;

/// Configuration for booting a Boxer microVM.
pub struct VmConfig {
    /// Uncompressed ELF `vmlinux` kernel image (file path or embedded in-memory bytes).
    pub kernel: KernelImage,
    /// Optional path to the ext4 rootfs image (attached as VirtIO-Block `/dev/vda`).
    pub rootfs_path: Option<PathBuf>,
    /// Guest RAM in MiB (default: 512).
    pub memory_mib: usize,
    /// Extra kernel command-line arguments appended after the base console/root/virtio args.
    pub extra_cmdline: Vec<String>,
    /// Whether to attach a VirtIO-Console (`/dev/hvc0`) RPC channel.
    pub enable_console_rpc: bool,
    /// Optional VirtIO-Net configuration.
    pub net: Option<VirtioNetConfig>,
    /// Optional live output sink for COM1 (`ttyS0`).
    pub serial_out: Option<Box<dyn Write + Send>>,
    /// If true, omit default Linux root=/dev/vda & init= args (useful for bare-metal KVM tests).
    pub raw_cmdline_only: bool,
}

impl VmConfig {
    pub fn new(kernel_path: PathBuf) -> Self {
        Self::with_kernel(KernelImage::Path(kernel_path))
    }

    pub fn from_kernel_bytes(kernel_bytes: Vec<u8>) -> Self {
        Self::with_kernel(KernelImage::Bytes(kernel_bytes))
    }

    pub fn with_kernel(kernel: KernelImage) -> Self {
        Self {
            kernel,
            rootfs_path: None,
            memory_mib: 512,
            extra_cmdline: Vec::new(),
            enable_console_rpc: false,
            net: None,
            serial_out: None,
            raw_cmdline_only: false,
        }
    }
}

/// Summary returned when a `MicroVm` exits.
#[derive(Debug, Clone)]
pub struct VmExitInfo {
    pub reason: VcpuStopReason,
    pub serial_output: String,
}

/// Live Boxer KVM MicroVM instance.
pub struct MicroVm {
    _kvm: Kvm,
    _vm_fd: VmFd,
    _mem: Arc<GuestMemoryMmap>,
    vcpu: VcpuFd,
    serial: Arc<SerialConsole>,
    mmio_bus: MmioBus,
    stop_flag: Arc<AtomicBool>,
}

impl MicroVm {
    /// Construct and prepare a `MicroVm` ready to run.
    ///
    /// If `config.enable_console_rpc` is true, returns the host-side `UnixStream` connected
    /// to the guest's `/dev/hvc0` VirtIO-Console device.
    pub fn build(config: VmConfig) -> Result<(Self, Option<UnixStream>)> {
        let kvm = Kvm::new().context("failed to open /dev/kvm")?;
        let vm_fd = kvm.create_vm().context("failed to create KVM VM")?;

        setup_irq_chip(&vm_fd)?;
        let mem = Arc::new(create_guest_memory(&vm_fd, config.memory_mib)?);
        setup_page_tables(&mem)?;
        setup_mptable(&mem, 1)?;

        // COM1 serial console on IRQ 4
        let com1_irq = register_irqfd(&vm_fd, COM1_IRQ)?;
        let serial = Arc::new(SerialConsole::new(com1_irq, config.serial_out));

        // VirtIO-MMIO devices
        let mut mmio_bus = MmioBus::new();
        let mut next_mmio = VIRTIO_MMIO_START;
        let mut next_irq = VIRTIO_IRQ_BASE;

        if let Some(ref rootfs_path) = config.rootfs_path {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(rootfs_path)
                .with_context(|| format!("failed to open rootfs {}", rootfs_path.display()))?;
            let blk = VirtioBlock::new(file)?;
            mmio_bus.register_device(
                &vm_fd,
                Arc::clone(&mem),
                next_mmio,
                VIRTIO_MMIO_SIZE,
                next_irq,
                Box::new(blk),
            )?;
            next_mmio += VIRTIO_MMIO_SIZE;
            next_irq += 1;
        }

        let rpc_stream = if config.enable_console_rpc {
            let (console_dev, host_stream) = VirtioConsole::new()?;
            mmio_bus.register_device(
                &vm_fd,
                Arc::clone(&mem),
                next_mmio,
                VIRTIO_MMIO_SIZE,
                next_irq,
                Box::new(console_dev),
            )?;
            next_mmio += VIRTIO_MMIO_SIZE;
            next_irq += 1;
            Some(host_stream)
        } else {
            None
        };

        if let Some(ref net_cfg) = config.net {
            let net_dev = VirtioNet::new(net_cfg)?;
            mmio_bus.register_device(
                &vm_fd,
                Arc::clone(&mem),
                next_mmio,
                VIRTIO_MMIO_SIZE,
                next_irq,
                Box::new(net_dev),
            )?;
        }

        // Compose kernel command line
        let mut cmdline_parts = Vec::new();
        if !config.raw_cmdline_only {
            cmdline_parts.push(
                "console=ttyS0 reboot=k panic=1 pci=off nomodules i8042.noaux i8042.nomux i8042.nopnp i8042.dumbkbd".to_string(),
            );
            if config.rootfs_path.is_some() {
                cmdline_parts.push("root=/dev/vda rw".to_string());
            }
            cmdline_parts.extend(mmio_bus.kernel_cmdline_args());
        }
        cmdline_parts.extend(config.extra_cmdline);
        let full_cmdline = cmdline_parts.join(" ");

        info!("kernel cmdline: {full_cmdline}");

        let entry_rip = load_kernel_image(&mem, &config.kernel)?;
        configure_boot_params(&mem, &full_cmdline)?;

        let vcpu = create_and_configure_vcpu(&kvm, &vm_fd, &mem, entry_rip)?;

        Ok((
            Self {
                _kvm: kvm,
                _vm_fd: vm_fd,
                _mem: mem,
                vcpu,
                serial,
                mmio_bus,
                stop_flag: Arc::new(AtomicBool::new(false)),
            },
            rpc_stream,
        ))
    }

    /// Return a handle for feeding host stdin bytes into COM1 (`ttyS0`).
    pub fn serial_input_handle(&self) -> SerialInputHandle {
        self.serial.input_handle()
    }

    /// Return a shared stop flag that can be set to request vCPU termination.
    pub fn stop_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop_flag)
    }

    /// Request the VM to stop.
    pub fn request_stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }

    /// Run the VM synchronously until it shuts down, halts, resets, or is stopped.
    pub fn run(mut self) -> Result<VmExitInfo> {
        let reason = run_vcpu_loop(
            &mut self.vcpu,
            &self.serial,
            &self.mmio_bus,
            Arc::clone(&self.stop_flag),
        )?;

        // Explicitly tear down all VirtIO workers (including fsyncing rootfs.ext4).
        self.mmio_bus.reset_all();

        Ok(VmExitInfo {
            reason,
            serial_output: self.serial.captured_output(),
        })
    }
}
