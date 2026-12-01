//! Guest physical memory allocation, KVM memslot registration, identity page tables,
//! ELF `vmlinux` loading, kernel cmdline, and Linux `boot_params` / e820 setup.

use crate::layout::{
    CMDLINE_MAX_SIZE, CMDLINE_START, EBDA_START, HIMEM_START, MMIO_GAP_END, MMIO_GAP_START,
    PDE_START, PDPTE_START, PML4_START, ZERO_PAGE_START,
};
use anyhow::{Context, Result, bail};
use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::VmFd;
use linux_loader::bootparam::boot_params;
use linux_loader::cmdline::Cmdline;
use linux_loader::configurator::linux::LinuxBootConfigurator;
use linux_loader::configurator::{BootConfigurator, BootParams};
use linux_loader::loader::elf::Elf;
use linux_loader::loader::{KernelLoader, load_cmdline};
use std::fs::File;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use vm_memory::{Address, Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;

const BOOT_HDR_FLAG_MAGIC: u16 = 0xAA55;
const BOOT_HDR_SIGNATURE: u32 = 0x5372_6448; // "HdrS"
const KERNEL_TYPE_OF_LOADER: u8 = 0xFF;
const KERNEL_MIN_ALIGNMENT: u32 = 0x0100_0000; // 16 MiB

/// Allocate guest physical memory (`mem_mib` MiB), splitting around the 32-bit MMIO gap
/// if RAM exceeds `MMIO_GAP_START`, and register all memory regions with KVM.
pub fn create_guest_memory(vm_fd: &VmFd, mem_mib: usize) -> Result<GuestMemoryMmap> {
    if mem_mib < 64 {
        bail!("guest memory must be at least 64 MiB (got {mem_mib} MiB)");
    }

    let mem_bytes = (mem_mib as u64)
        .checked_mul(1024 * 1024)
        .context("guest memory size overflow")?;

    let regions: Vec<(GuestAddress, usize)> = if mem_bytes <= MMIO_GAP_START {
        vec![(GuestAddress(0), mem_bytes as usize)]
    } else {
        let low_size = MMIO_GAP_START as usize;
        let high_size = (mem_bytes - MMIO_GAP_START) as usize;
        vec![
            (GuestAddress(0), low_size),
            (GuestAddress(MMIO_GAP_END), high_size),
        ]
    };

    let guest_mem = GuestMemoryMmap::from_ranges(&regions)
        .context("failed to allocate GuestMemoryMmap regions")?;

    for (slot, region) in guest_mem.iter().enumerate() {
        let mem_region = kvm_userspace_memory_region {
            slot: slot as u32,
            flags: 0,
            guest_phys_addr: region.start_addr().raw_value(),
            memory_size: region.len(),
            userspace_addr: region.as_ptr() as u64,
        };
        // SAFETY: `guest_mem` lives for the entire lifetime of the VM and each region
        // is a valid, non-overlapping anonymous mmap allocation.
        unsafe {
            vm_fd
                .set_user_memory_region(mem_region)
                .with_context(|| format!("failed to register KVM memory slot {slot}"))?;
        }
    }

    Ok(guest_mem)
}

/// Set up 4-level x86_64 identity page tables covering the first 4 GiB using 2 MiB pages.
///
/// Layout:
/// - PML4 at `PML4_START` (0x9000): entry 0 -> `PDPTE_START`
/// - PDPT at `PDPTE_START` (0xA000): entries 0..4 -> `PDE_START + i * 0x1000`
/// - 4x PD at `PDE_START` (0xB000..0xF000): 512 entries each (2 MiB pages, PS=1)
pub fn setup_page_tables(mem: &GuestMemoryMmap) -> Result<()> {
    const PRESENT_RW: u64 = 0x03; // Present | Read/Write
    const PAGE_2M: u64 = 0x83; // Present | Read/Write | Page Size (2 MiB)

    // Zero the page table region (6 pages: PML4 + PDPT + 4 PDs).
    let zeros = [0u8; 4096];
    for page in 0..6u64 {
        mem.write_slice(&zeros, GuestAddress(PML4_START + page * 0x1000))
            .context("failed to zero initial page table")?;
    }

    // PML4[0] -> PDPT
    mem.write_obj(PDPTE_START | PRESENT_RW, GuestAddress(PML4_START))
        .context("failed to write PML4[0]")?;

    // PDPT[0..4] -> 4 Page Directories (covering 4 GiB)
    for pdpt_idx in 0..4u64 {
        let pd_addr = PDE_START + pdpt_idx * 0x1000;
        mem.write_obj(pd_addr | PRESENT_RW, GuestAddress(PDPTE_START + pdpt_idx * 8))
            .context("failed to write PDPT entry")?;

        for pde_idx in 0..512u64 {
            let phys_addr = (pdpt_idx << 30) | (pde_idx << 21);
            mem.write_obj(phys_addr | PAGE_2M, GuestAddress(pd_addr + pde_idx * 8))
                .context("failed to write PDE entry")?;
        }
    }

    Ok(())
}

/// Source of an uncompressed `x86_64` ELF `vmlinux` kernel image.
#[derive(Debug, Clone)]
pub enum KernelImage {
    /// Load `vmlinux` from a file path on disk.
    Path(PathBuf),
    /// Load `vmlinux` directly from in-memory bytes (e.g. embedded inside the `boxer` binary).
    Bytes(Vec<u8>),
}

/// Load an uncompressed ELF `vmlinux` kernel from disk into guest memory and return its entry RIP.
pub fn load_kernel_elf(mem: &GuestMemoryMmap, kernel_path: &Path) -> Result<u64> {
    let mut file = File::open(kernel_path)
        .with_context(|| format!("failed to open kernel image {}", kernel_path.display()))?;

    let load_result = Elf::load(mem, None, &mut file, None)
        .with_context(|| format!("failed to load ELF kernel {}", kernel_path.display()))?;

    Ok(load_result.kernel_load.raw_value())
}

/// Load an uncompressed ELF `vmlinux` kernel from in-memory bytes and return its entry RIP.
pub fn load_kernel_elf_bytes(mem: &GuestMemoryMmap, kernel_bytes: &[u8]) -> Result<u64> {
    let mut cursor = Cursor::new(kernel_bytes);
    let load_result = Elf::load(mem, None, &mut cursor, None)
        .context("failed to load embedded ELF kernel from memory")?;
    Ok(load_result.kernel_load.raw_value())
}

/// Load a `KernelImage` (file path or in-memory bytes) into guest memory and return its entry RIP.
pub fn load_kernel_image(mem: &GuestMemoryMmap, kernel: &KernelImage) -> Result<u64> {
    match kernel {
        KernelImage::Path(path) => load_kernel_elf(mem, path),
        KernelImage::Bytes(bytes) => load_kernel_elf_bytes(mem, bytes),
    }
}

/// Write kernel command line and Linux `boot_params` (including the e820 memory map).
pub fn configure_boot_params(mem: &GuestMemoryMmap, cmdline_str: &str) -> Result<()> {
    let mut cmdline = Cmdline::new(CMDLINE_MAX_SIZE)
        .context("failed to allocate kernel cmdline buffer")?;
    cmdline
        .insert_str(cmdline_str)
        .context("failed to populate kernel cmdline")?;

    load_cmdline(mem, GuestAddress(CMDLINE_START), &cmdline)
        .context("failed to write kernel cmdline to guest memory")?;

    let mut params = boot_params::default();
    params.hdr.type_of_loader = KERNEL_TYPE_OF_LOADER;
    params.hdr.boot_flag = BOOT_HDR_FLAG_MAGIC;
    params.hdr.header = BOOT_HDR_SIGNATURE;
    params.hdr.cmd_line_ptr = CMDLINE_START as u32;
    params.hdr.cmdline_size = (cmdline_str.len() + 1) as u32;
    params.hdr.kernel_alignment = KERNEL_MIN_ALIGNMENT;
    params.hdr.loadflags = 1; // LOADED_HIGH

    // Populate e820 memory map
    let mut e820_idx = 0usize;
    let mut add_e820 = |addr: u64, size: u64, entry_type: u32| {
        params.e820_table[e820_idx].addr = addr;
        params.e820_table[e820_idx].size = size;
        params.e820_table[e820_idx].r#type = entry_type;
        e820_idx += 1;
    };

    // 0 .. EBDA_START: usable low RAM
    add_e820(0, EBDA_START, E820_RAM);
    // EBDA_START .. HIMEM_START: reserved (MPTable / BIOS area)
    add_e820(EBDA_START, HIMEM_START - EBDA_START, E820_RESERVED);

    let last_addr = mem.last_addr().raw_value();
    if last_addr < MMIO_GAP_START {
        // Single low-memory region
        add_e820(HIMEM_START, (last_addr + 1) - HIMEM_START, E820_RAM);
    } else {
        // Low region up to MMIO gap + high region above 4 GiB
        add_e820(HIMEM_START, MMIO_GAP_START - HIMEM_START, E820_RAM);
        if last_addr >= MMIO_GAP_END {
            add_e820(MMIO_GAP_END, (last_addr + 1) - MMIO_GAP_END, E820_RAM);
        }
    }

    params.e820_entries = e820_idx as u8;

    let boot_params_wrapper = BootParams::new(&params, GuestAddress(ZERO_PAGE_START));
    LinuxBootConfigurator::write_bootparams(&boot_params_wrapper, mem)
        .context("failed to write Linux boot_params to guest memory")?;

    Ok(())
}
