//! x86_64 vCPU initialization (CPUID, MSRs, GDT/IDT, 64-bit long mode sregs/regs)
//! and the main `KVM_RUN` execution loop.

use crate::layout::{
    BOOT_GDT_MAX, BOOT_GDT_OFFSET, BOOT_IDT_OFFSET, CF9_RESET_PORT, COM1_PORT_BASE, COM1_PORT_END,
    I8042_CMD_PORT, I8042_RESET_CMD, PML4_START, ZERO_PAGE_START,
};
use crate::serial::SerialConsole;
use crate::virtio::mmio::MmioBus;
use anyhow::{Context, Result, bail};
use kvm_bindings::{
    KVM_MAX_CPUID_ENTRIES, Msrs, kvm_msr_entry, kvm_regs, kvm_segment, kvm_sregs,
};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::{debug, trace, warn};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

// x86_64 CR0 / CR4 / EFER flags
const CR0_PE: u64 = 1 << 0;
const CR0_MP: u64 = 1 << 1;
const CR0_ET: u64 = 1 << 4;
const CR0_NE: u64 = 1 << 5;
const CR0_WP: u64 = 1 << 16;
const CR0_AM: u64 = 1 << 18;
const CR0_PG: u64 = 1 << 31;

const CR4_PAE: u64 = 1 << 5;
const CR4_OSFXSR: u64 = 1 << 9;
const CR4_OSXMMEXCPT: u64 = 1 << 10;

const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;

// Standard x86_64 MSR indices
const MSR_IA32_SYSENTER_CS: u32 = 0x174;
const MSR_IA32_SYSENTER_ESP: u32 = 0x175;
const MSR_IA32_SYSENTER_EIP: u32 = 0x176;
const MSR_IA32_MISC_ENABLE: u32 = 0x1A0;
const MSR_IA32_PAT: u32 = 0x277;
const MSR_STAR: u32 = 0xC000_0081;
const MSR_LSTAR: u32 = 0xC000_0082;
const MSR_CSTAR: u32 = 0xC000_0083;
const MSR_SYSCALL_MASK: u32 = 0xC000_0084;
const MSR_IA32_MISC_ENABLE_FAST_STRING: u64 = 1;

/// Reason the vCPU loop terminated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VcpuStopReason {
    GuestReset,
    GuestHalt,
    GuestShutdown,
    ExternalStop,
}

/// Create and fully configure vCPU 0 in 64-bit long mode ready to enter `entry_rip`.
pub fn create_and_configure_vcpu(
    kvm: &Kvm,
    vm_fd: &VmFd,
    mem: &GuestMemoryMmap,
    entry_rip: u64,
) -> Result<VcpuFd> {
    let vcpu = vm_fd
        .create_vcpu(0)
        .context("failed to create KVM vCPU 0")?;

    setup_cpuid(kvm, &vcpu)?;
    setup_msrs(&vcpu)?;
    setup_sregs(mem, &vcpu)?;
    setup_regs(&vcpu, entry_rip)?;

    Ok(vcpu)
}

fn setup_cpuid(kvm: &Kvm, vcpu: &VcpuFd) -> Result<()> {
    let mut cpuid = kvm
        .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
        .context("failed to get supported KVM CPUID")?;

    for entry in cpuid.as_mut_slice().iter_mut() {
        match entry.function {
            1 => {
                // Ensure hypervisor present bit (bit 31 of ECX) is set.
                entry.ecx |= 1 << 31;
                // APIC ID = 0 (bits 24..31 of EBX), 1 logical processor (bits 16..23 of EBX).
                entry.ebx = (entry.ebx & 0x0000_FFFF) | (1 << 16);
            }
            0x0B | 0x1F => {
                // Extended topology leaf: x2APIC ID = 0.
                entry.edx = 0;
            }
            _ => {}
        }
    }

    vcpu.set_cpuid2(&cpuid)
        .context("failed to set vCPU CPUID2")?;
    Ok(())
}

fn setup_msrs(vcpu: &VcpuFd) -> Result<()> {
    let entries = [
        kvm_msr_entry {
            index: MSR_IA32_SYSENTER_CS,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_IA32_SYSENTER_ESP,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_IA32_SYSENTER_EIP,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_STAR,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_CSTAR,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_LSTAR,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_SYSCALL_MASK,
            data: 0,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_IA32_MISC_ENABLE,
            data: MSR_IA32_MISC_ENABLE_FAST_STRING,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_IA32_PAT,
            // Default x86_64 PAT value: WB, WT, UC-, UC, WB, WT, UC-, UC
            data: 0x0007_0406_0007_0406,
            ..Default::default()
        },
    ];

    let msrs = Msrs::from_entries(&entries).context("failed to allocate KVM MSRs struct")?;
    let written = vcpu.set_msrs(&msrs).context("failed to set vCPU MSRs")?;
    if written != entries.len() {
        warn!(
            "KVM set_msrs wrote {} of {} entries",
            written,
            entries.len()
        );
    }
    Ok(())
}

/// Encode an x86_64 GDT descriptor entry.
fn gdt_entry(flags: u16, base: u32, limit: u32) -> u64 {
    ((u64::from(base) & 0xFF00_0000) << 32)
        | ((u64::from(flags) & 0xF0FF) << 40)
        | ((u64::from(limit) & 0x000F_0000) << 32)
        | ((u64::from(base) & 0x00FF_FFFF) << 16)
        | (u64::from(limit) & 0x0000_FFFF)
}

fn segment_from_gdt(entry: u64, table_index: u8) -> kvm_segment {
    kvm_segment {
        base: ((entry & 0xFF00_0000_0000_0000) >> 32)
            | ((entry & 0x0000_00FF_0000_0000) >> 16)
            | ((entry & 0x0000_0000_FFFF_0000) >> 16),
        limit: ((((entry & 0x000F_0000_0000_0000) >> 32) | (entry & 0x0000_0000_0000_FFFF))
            as u32)
            << 12
            | 0xFFF,
        selector: u16::from(table_index) * 8,
        type_: ((entry & 0x0000_0F00_0000_0000) >> 40) as u8,
        present: ((entry & 0x0000_8000_0000_0000) >> 47) as u8,
        dpl: ((entry & 0x0000_6000_0000_0000) >> 45) as u8,
        db: ((entry & 0x0040_0000_0000_0000) >> 54) as u8,
        s: ((entry & 0x0000_1000_0000_0000) >> 44) as u8,
        l: ((entry & 0x0020_0000_0000_0000) >> 53) as u8,
        g: ((entry & 0x0080_0000_0000_0000) >> 55) as u8,
        avl: ((entry & 0x0010_0000_0000_0000) >> 52) as u8,
        unusable: 0,
        padding: 0,
    }
}

fn setup_sregs(mem: &GuestMemoryMmap, vcpu: &VcpuFd) -> Result<()> {
    let mut sregs: kvm_sregs = vcpu.get_sregs().context("failed to get vCPU sregs")?;

    // Write minimal 64-bit GDT into guest memory.
    let gdt_table: [u64; BOOT_GDT_MAX] = [
        gdt_entry(0, 0, 0),            // 0: Null
        gdt_entry(0xA09B, 0, 0xFFFFF), // 1: 64-bit Code (L=1, G=1, P=1, S=1, exec/read)
        gdt_entry(0xC093, 0, 0xFFFFF), // 2: Data (G=1, D/B=1, P=1, S=1, read/write)
        gdt_entry(0x808B, 0, 0xFFFFF), // 3: Busy TSS
    ];

    for (idx, &entry) in gdt_table.iter().enumerate() {
        let addr = GuestAddress(BOOT_GDT_OFFSET + (idx as u64) * 8);
        mem.write_obj(entry, addr)
            .context("failed to write GDT entry to guest memory")?;
    }

    let code_seg = segment_from_gdt(gdt_table[1], 1);
    let data_seg = segment_from_gdt(gdt_table[2], 2);
    let mut tss_seg = segment_from_gdt(gdt_table[3], 3);
    tss_seg.limit = 0xFFFF; // TSS is byte-granular in segment_from_gdt fixup
    tss_seg.g = 0;

    sregs.gdt.base = BOOT_GDT_OFFSET;
    sregs.gdt.limit = (std::mem::size_of_val(&gdt_table) - 1) as u16;
    sregs.idt.base = BOOT_IDT_OFFSET;
    sregs.idt.limit = 0;

    sregs.cs = code_seg;
    sregs.ds = data_seg;
    sregs.es = data_seg;
    sregs.fs = data_seg;
    sregs.gs = data_seg;
    sregs.ss = data_seg;
    sregs.tr = tss_seg;

    // Enable 64-bit paging / long mode.
    sregs.cr3 = PML4_START;
    sregs.cr4 = CR4_PAE | CR4_OSFXSR | CR4_OSXMMEXCPT;
    sregs.cr0 = CR0_PE | CR0_MP | CR0_ET | CR0_NE | CR0_WP | CR0_AM | CR0_PG;
    sregs.efer = EFER_LME | EFER_LMA;

    vcpu.set_sregs(&sregs)
        .context("failed to set vCPU sregs")?;
    Ok(())
}

fn setup_regs(vcpu: &VcpuFd, entry_rip: u64) -> Result<()> {
    let regs = kvm_regs {
        rflags: 0x0000_0000_0000_0002, // Reserved bit 1 must be set
        rip: entry_rip,
        // Linux 64-bit boot protocol: RSI holds the physical address of boot_params.
        rsi: ZERO_PAGE_START,
        ..Default::default()
    };
    vcpu.set_regs(&regs).context("failed to set vCPU regs")?;
    Ok(())
}

/// Run the vCPU loop until the guest halts/resets or `stop_flag` is raised.
pub fn run_vcpu_loop(
    vcpu: &mut VcpuFd,
    serial: &SerialConsole,
    mmio_bus: &MmioBus,
    stop_flag: Arc<AtomicBool>,
) -> Result<VcpuStopReason> {
    loop {
        if stop_flag.load(Ordering::Relaxed) {
            debug!("vCPU loop observed external stop flag");
            return Ok(VcpuStopReason::ExternalStop);
        }

        match vcpu.run() {
            Ok(exit) => match exit {
                VcpuExit::IoIn(port, data) => {
                    if (COM1_PORT_BASE..=COM1_PORT_END).contains(&port) {
                        serial.pio_read((port - COM1_PORT_BASE) as u8, data);
                    } else if port == I8042_CMD_PORT {
                        // Report i8042 input buffer empty so `reboot=k` immediately writes 0xFE.
                        data.fill(0x00);
                    } else {
                        trace!("unhandled PIO IN port=0x{port:x} len={}", data.len());
                        data.fill(0xFF);
                    }
                }
                VcpuExit::IoOut(port, data) => {
                    if (COM1_PORT_BASE..=COM1_PORT_END).contains(&port) {
                        serial.pio_write((port - COM1_PORT_BASE) as u8, data);
                    } else if port == I8042_CMD_PORT && data.first() == Some(&I8042_RESET_CMD) {
                        debug!("guest triggered i8042 keyboard reset (reboot=k)");
                        return Ok(VcpuStopReason::GuestReset);
                    } else if port == CF9_RESET_PORT
                        && data.first().is_some_and(|&v| (v & 0x04) != 0)
                    {
                        debug!("guest triggered 0xCF9 chipset reset");
                        return Ok(VcpuStopReason::GuestReset);
                    } else {
                        trace!(
                            "unhandled PIO OUT port=0x{port:x} data={:02x?}",
                            data
                        );
                    }
                }
                VcpuExit::MmioRead(addr, data) => {
                    if !mmio_bus.read(addr, data) {
                        trace!("unhandled MMIO read addr=0x{addr:x} len={}", data.len());
                        data.fill(0);
                    }
                }
                VcpuExit::MmioWrite(addr, data) => {
                    if !mmio_bus.write(addr, data) {
                        trace!("unhandled MMIO write addr=0x{addr:x} data={:02x?}", data);
                    }
                }
                VcpuExit::Hlt => {
                    debug!("guest executed HLT");
                    return Ok(VcpuStopReason::GuestHalt);
                }
                VcpuExit::Shutdown => {
                    debug!("guest triggered KVM shutdown (triple fault / reset)");
                    return Ok(VcpuStopReason::GuestShutdown);
                }
                VcpuExit::SystemEvent(ev_type, _) => {
                    debug!("guest triggered KVM system event type={ev_type}");
                    return Ok(VcpuStopReason::GuestShutdown);
                }
                VcpuExit::InternalError => {
                    bail!("KVM internal error during vCPU execution");
                }
                VcpuExit::FailEntry(reason, cpu) => {
                    bail!("KVM vCPU fail entry: hardware_entry_failure_reason=0x{reason:x} cpu={cpu}");
                }
                other => {
                    trace!("ignoring KVM exit: {other:?}");
                }
            },
            Err(e) if e.errno() == libc::EINTR => {
                if stop_flag.load(Ordering::Relaxed) {
                    return Ok(VcpuStopReason::ExternalStop);
                }
                continue;
            }
            Err(e) => {
                return Err(anyhow::anyhow!("KVM_RUN failed: {e}"));
            }
        }
    }
}
