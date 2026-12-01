//! In-kernel KVM IRQ chip (PIC + IOAPIC + LAPIC), PIT2, and irqfd helpers.

use crate::layout::{KVM_IDENTITY_MAP_ADDR, KVM_TSS_ADDRESS};
use anyhow::{Context, Result};
use kvm_bindings::{KVM_PIT_SPEAKER_DUMMY, kvm_pit_config};
use kvm_ioctls::VmFd;
use vmm_sys_util::eventfd::EventFd;

/// Initialize the in-kernel x86_64 IRQ chip (8259 PIC, IOAPIC, LAPIC) and PIT2 timer.
pub fn setup_irq_chip(vm_fd: &VmFd) -> Result<()> {
    vm_fd
        .set_tss_address(KVM_TSS_ADDRESS)
        .context("failed to set KVM TSS address")?;

    vm_fd
        .set_identity_map_address(KVM_IDENTITY_MAP_ADDR)
        .context("failed to set KVM identity map address")?;

    vm_fd
        .create_irq_chip()
        .context("failed to create in-kernel KVM IRQ chip")?;

    let pit_config = kvm_pit_config {
        flags: KVM_PIT_SPEAKER_DUMMY,
        ..Default::default()
    };
    vm_fd
        .create_pit2(pit_config)
        .context("failed to create in-kernel KVM PIT2")?;

    Ok(())
}

/// Allocate a non-blocking `EventFd` and register it with KVM as an `irqfd` for `gsi`.
pub fn register_irqfd(vm_fd: &VmFd, gsi: u32) -> Result<EventFd> {
    let evt = EventFd::new(libc::EFD_NONBLOCK).context("failed to create irq EventFd")?;
    vm_fd
        .register_irqfd(&evt, gsi)
        .with_context(|| format!("failed to register irqfd for GSI {gsi}"))?;
    Ok(evt)
}
