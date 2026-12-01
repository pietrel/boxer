//! x86_64 guest physical memory map, IRQ assignments, and MMIO layout.

/// Boot GDT guest physical address.
pub const BOOT_GDT_OFFSET: u64 = 0x0500;
/// Boot IDT guest physical address.
pub const BOOT_IDT_OFFSET: u64 = 0x0520;
/// Maximum number of GDT entries (null, code64, data64, TSS).
pub const BOOT_GDT_MAX: usize = 4;

/// Linux x86 boot_params ("zero page") guest physical address.
pub const ZERO_PAGE_START: u64 = 0x7000;

/// Initial 64-bit identity page tables:
/// - PML4 at 0x9000
/// - PDPT at 0xA000
/// - 4x PD tables at 0xB000..0xF000 (mapping 0..4 GiB with 2 MiB pages)
pub const PML4_START: u64 = 0x9000;
pub const PDPTE_START: u64 = 0xA000;
pub const PDE_START: u64 = 0xB000;

/// Kernel command line guest physical address.
pub const CMDLINE_START: u64 = 0x2_0000;
/// Maximum kernel command line size in bytes.
pub const CMDLINE_MAX_SIZE: usize = 0x1000;

/// Extended BIOS Data Area / MPTable start address.
pub const EBDA_START: u64 = 0x9_FC00;

/// Start of high memory (1 MiB).
pub const HIMEM_START: u64 = 0x10_0000;

/// Start of the 32-bit MMIO gap (3.25 GiB).
pub const MMIO_GAP_START: u64 = 0xD000_0000;
/// End of the 32-bit MMIO gap (4 GiB).
pub const MMIO_GAP_END: u64 = 0x1_0000_0000;

/// Start address for VirtIO-MMIO devices.
pub const VIRTIO_MMIO_START: u64 = MMIO_GAP_START;
/// Size of each VirtIO-MMIO register window (4 KiB).
pub const VIRTIO_MMIO_SIZE: u64 = 0x1000;

/// KVM TSS and identity map addresses (below 4 GiB, above APIC).
pub const KVM_IDENTITY_MAP_ADDR: u64 = 0xFFFB_C000;
pub const KVM_TSS_ADDRESS: usize = 0xFFFB_D000;

/// Legacy COM1 serial console PIO base and IRQ.
pub const COM1_PORT_BASE: u16 = 0x3F8;
pub const COM1_PORT_END: u16 = 0x3FF;
pub const COM1_IRQ: u32 = 4;

/// First IRQ assigned to VirtIO-MMIO devices.
pub const VIRTIO_IRQ_BASE: u32 = 5;

/// i8042 keyboard controller command port (used for `reboot=k` reset via 0xFE).
pub const I8042_CMD_PORT: u16 = 0x64;
pub const I8042_RESET_CMD: u8 = 0xFE;

/// PCI / chipset reset control register (used by some kernels on reboot/poweroff).
pub const CF9_RESET_PORT: u16 = 0xCF9;
