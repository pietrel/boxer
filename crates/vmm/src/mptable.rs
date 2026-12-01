//! Minimal Intel MultiProcessor Specification v1.4 table generator.
//!
//! Written into EBDA (`0x9FC00`) so Linux (`CONFIG_X86_MPPARSE=y`) discovers the
//! Local APIC, I/O APIC, ISA bus, and edge-triggered GSI routing for COM1 (IRQ 4)
//! and VirtIO-MMIO devices (IRQ 5..15) without needing full ACPI tables.

use crate::layout::EBDA_START;
use anyhow::{Context, Result};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const MP_FLOATING_PTR_SIG: &[u8; 4] = b"_MP_";
const MP_CONFIG_HDR_SIG: &[u8; 4] = b"PCMP";

const LAPIC_BASE_ADDR: u32 = 0xFEE0_0000;
const IOAPIC_BASE_ADDR: u32 = 0xFEC0_0000;

const MP_ENTRY_CPU: u8 = 0;
const MP_ENTRY_BUS: u8 = 1;
const MP_ENTRY_IOAPIC: u8 = 2;
const MP_ENTRY_IO_INTR: u8 = 3;
const MP_ENTRY_LOCAL_INTR: u8 = 4;

const CPU_FLAG_ENABLED: u8 = 0x01;
const CPU_FLAG_BP: u8 = 0x02;

const IOAPIC_FLAG_ENABLED: u8 = 0x01;

const INTR_TYPE_INT: u8 = 0;
const INTR_TYPE_NMI: u8 = 1;
const INTR_TYPE_EXTINT: u8 = 3;

const MP_IRQ_POLARITY_DEFAULT: u16 = 0;
const MP_IRQ_TRIGGER_DEFAULT: u16 = 0;

/// Compute the 8-bit two's-complement checksum byte so the sum of all bytes is 0 mod 256.
fn compute_checksum(data: &[u8]) -> u8 {
    let sum = data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

/// Write an Intel MPTable for `num_cpus` vCPUs and ISA IRQs 0..15 into guest memory at `EBDA_START`.
pub fn setup_mptable(mem: &GuestMemoryMmap, num_cpus: u8) -> Result<()> {
    let base_addr = EBDA_START as u32;
    let mp_float_size = 16usize;
    let mp_config_addr = base_addr + mp_float_size as u32;

    // Build MP Configuration Table body first so we know its length and entry count.
    let mut entries = Vec::with_capacity(512);
    let mut entry_count: u16 = 0;

    // 1. Processor entries (20 bytes each)
    for cpu_id in 0..num_cpus {
        let mut entry = [0u8; 20];
        entry[0] = MP_ENTRY_CPU;
        entry[1] = cpu_id; // Local APIC ID
        entry[2] = 0x14; // Local APIC version (integrated APIC)
        entry[3] = CPU_FLAG_ENABLED | if cpu_id == 0 { CPU_FLAG_BP } else { 0 };
        // CPU signature (stepping/model/family): generic x86_64
        entry[4..8].copy_from_slice(&0x0000_0600u32.to_le_bytes());
        // Feature flags: FPU + APIC
        entry[8..12].copy_from_slice(&0x0000_0201u32.to_le_bytes());
        entries.extend_from_slice(&entry);
        entry_count += 1;
    }

    // 2. ISA Bus entry (8 bytes, bus_id = 0)
    {
        let mut bus = [0u8; 8];
        bus[0] = MP_ENTRY_BUS;
        bus[1] = 0; // bus_id
        bus[2..8].copy_from_slice(b"ISA   ");
        entries.extend_from_slice(&bus);
        entry_count += 1;
    }

    // 3. I/O APIC entry (8 bytes)
    let ioapic_id = num_cpus;
    {
        let mut ioapic = [0u8; 8];
        ioapic[0] = MP_ENTRY_IOAPIC;
        ioapic[1] = ioapic_id;
        ioapic[2] = 0x11; // IOAPIC version
        ioapic[3] = IOAPIC_FLAG_ENABLED;
        ioapic[4..8].copy_from_slice(&IOAPIC_BASE_ADDR.to_le_bytes());
        entries.extend_from_slice(&ioapic);
        entry_count += 1;
    }

    // 4. I/O Interrupt Assignment entries for ISA IRQs 0..16 (8 bytes each)
    let flags = (MP_IRQ_POLARITY_DEFAULT | (MP_IRQ_TRIGGER_DEFAULT << 2)).to_le_bytes();
    for irq in 0u8..16u8 {
        let mut intr = [0u8; 8];
        intr[0] = MP_ENTRY_IO_INTR;
        intr[1] = INTR_TYPE_INT;
        intr[2..4].copy_from_slice(&flags);
        intr[4] = 0; // source bus ID (ISA)
        intr[5] = irq; // source bus IRQ
        intr[6] = ioapic_id; // destination IOAPIC ID
        intr[7] = irq; // destination IOAPIC INTIN#
        entries.extend_from_slice(&intr);
        entry_count += 1;
    }

    // 5. Local Interrupt Assignment entries: ExtINT on LINT0, NMI on LINT1 (8 bytes each)
    for (intr_type, lint) in [(INTR_TYPE_EXTINT, 0u8), (INTR_TYPE_NMI, 1u8)] {
        let mut local = [0u8; 8];
        local[0] = MP_ENTRY_LOCAL_INTR;
        local[1] = intr_type;
        local[2..4].copy_from_slice(&flags);
        local[4] = 0; // source bus ID
        local[5] = 0; // source bus IRQ
        local[6] = 0xFF; // all local APICs
        local[7] = lint;
        entries.extend_from_slice(&local);
        entry_count += 1;
    }

    // Build MP Configuration Table Header (44 bytes)
    let config_total_len = (44 + entries.len()) as u16;
    let mut config_table = vec![0u8; 44];
    config_table[0..4].copy_from_slice(MP_CONFIG_HDR_SIG);
    config_table[4..6].copy_from_slice(&config_total_len.to_le_bytes());
    config_table[6] = 4; // spec revision 1.4
    config_table[7] = 0; // checksum placeholder
    config_table[8..16].copy_from_slice(b"BOXER   "); // OEM ID (8 bytes)
    config_table[16..28].copy_from_slice(b"MICROVM     "); // Product ID (12 bytes)
    // OEM table pointer (28..32), OEM table size (32..34) = 0
    config_table[34..36].copy_from_slice(&entry_count.to_le_bytes());
    config_table[36..40].copy_from_slice(&LAPIC_BASE_ADDR.to_le_bytes());
    // Extended table length (40..42), checksum (42), reserved (43) = 0
    config_table.extend_from_slice(&entries);
    config_table[7] = compute_checksum(&config_table);

    // Build MP Floating Pointer Structure (16 bytes)
    let mut mp_float = [0u8; 16];
    mp_float[0..4].copy_from_slice(MP_FLOATING_PTR_SIG);
    mp_float[4..8].copy_from_slice(&mp_config_addr.to_le_bytes());
    mp_float[8] = 1; // length in 16-byte paragraphs
    mp_float[9] = 4; // spec revision 1.4
    mp_float[10] = 0; // checksum placeholder
    // Feature bytes 11..16 all 0 (MP config table present, virtual wire mode)
    mp_float[10] = compute_checksum(&mp_float);

    let mut blob = Vec::with_capacity(mp_float.len() + config_table.len());
    blob.extend_from_slice(&mp_float);
    blob.extend_from_slice(&config_table);

    mem.write_slice(&blob, GuestAddress(EBDA_START))
        .context("failed to write MPTable into guest memory")?;

    Ok(())
}
