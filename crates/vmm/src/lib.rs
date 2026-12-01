//! Boxer custom `x86_64` KVM Virtual Machine Monitor library.

pub mod cpu;
pub mod irq;
pub mod layout;
pub mod mem;
pub mod mptable;
pub mod serial;
pub mod virtio;
pub mod vm;

pub use cpu::VcpuStopReason;
pub use mem::KernelImage;
pub use serial::SerialInputHandle;
pub use virtio::net::{NetBackendConfig, VirtioNetConfig};
pub use vm::{MicroVm, VmConfig, VmExitInfo};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::mmio::{MmioTransport, VIRTIO_MMIO_MAGIC};
    use crate::virtio::blk::VirtioBlock;
    use crate::virtio::console::VirtioConsole;
    use crate::virtio::net::VirtioNet;
    use crate::virtio::{
        STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
        VIRTIO_F_VERSION_1, VIRTIO_ID_BLOCK, VIRTIO_ID_CONSOLE, VIRTIO_ID_NET,
    };
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use tempfile::NamedTempFile;
    use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
    use vmm_sys_util::eventfd::EventFd;

    /// Build a minimal valid 64-bit ELF executable that loads at `load_addr` (`0x10_0000`)
    /// containing raw x86_64 machine code.
    fn build_minimal_elf64(load_addr: u64, code: &[u8]) -> Vec<u8> {
        const EHDR_SIZE: usize = 64;
        const PHDR_SIZE: usize = 56;
        let code_offset = (EHDR_SIZE + PHDR_SIZE) as u64;
        let code_len = code.len() as u64;

        let mut elf = vec![0u8; EHDR_SIZE + PHDR_SIZE];
        // ELF64 header
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // ELFCLASS64
        elf[5] = 1; // ELFDATA2LSB
        elf[6] = 1; // EV_CURRENT
        elf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        elf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        elf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        elf[24..32].copy_from_slice(&load_addr.to_le_bytes()); // e_entry
        elf[32..40].copy_from_slice(&(EHDR_SIZE as u64).to_le_bytes()); // e_phoff
        elf[52..54].copy_from_slice(&(EHDR_SIZE as u16).to_le_bytes()); // e_ehsize
        elf[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes()); // e_phentsize
        elf[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum

        // Program header (PT_LOAD)
        let p = &mut elf[EHDR_SIZE..EHDR_SIZE + PHDR_SIZE];
        p[0..4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        p[4..8].copy_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
        p[8..16].copy_from_slice(&code_offset.to_le_bytes()); // p_offset
        p[16..24].copy_from_slice(&load_addr.to_le_bytes()); // p_vaddr
        p[24..32].copy_from_slice(&load_addr.to_le_bytes()); // p_paddr
        p[32..40].copy_from_slice(&code_len.to_le_bytes()); // p_filesz
        p[40..48].copy_from_slice(&code_len.to_le_bytes()); // p_memsz
        p[48..56].copy_from_slice(&0x1000u64.to_le_bytes()); // p_align

        elf.extend_from_slice(code);
        elf
    }

    #[test]
    fn real_kvm_boots_64bit_payload_serial_and_virtio_mmio() {
        // Hand-assembled x86_64 machine code running in 64-bit long mode:
        // 1. Reads 32-bit VirtIO-MMIO MagicValue at 0xD000_0000 (VirtIO-Block slot).
        // 2. Writes the 4 ASCII bytes of MagicValue ("virt") to COM1 (0x3F8).
        // 3. Writes " OK\n" to COM1 (0x3F8).
        // 4. Writes 0xFE to port 0x64 (i8042 reset -> VcpuStopReason::GuestReset).
        let mut code: Vec<u8> = Vec::new();

        // mov rbx, 0xD0000000
        code.extend_from_slice(&[0x48, 0xBB]);
        code.extend_from_slice(&0xD000_0000u64.to_le_bytes());
        // mov ecx, dword ptr [rbx]  -> ecx = 0x74726976 ("virt" LE)
        code.extend_from_slice(&[0x8B, 0x0B]);
        // mov dx, 0x3F8
        code.extend_from_slice(&[0x66, 0xBA, 0xF8, 0x03]);

        // Emit 4 bytes of ECX to COM1
        for _ in 0..4 {
            // mov al, cl; out dx, al; shr ecx, 8
            code.extend_from_slice(&[0x88, 0xC8, 0xEE, 0xC1, 0xE9, 0x08]);
        }

        // Emit " OK\n" to COM1
        for &b in b" OK\n" {
            // mov al, imm8; out dx, al
            code.extend_from_slice(&[0xB0, b, 0xEE]);
        }

        // Trigger reboot=k reset: mov al, 0xFE; out 0x64, al; hlt
        code.extend_from_slice(&[0xB0, 0xFE, 0xE6, 0x64, 0xF4]);

        let elf_bytes = build_minimal_elf64(0x10_0000, &code);
        let mut kernel_file = NamedTempFile::new().unwrap();
        kernel_file.write_all(&elf_bytes).unwrap();
        kernel_file.flush().unwrap();

        let rootfs_file = NamedTempFile::new().unwrap();
        rootfs_file.as_file().set_len(4096).unwrap();

        let mut cfg = VmConfig::new(kernel_file.path().to_path_buf());
        cfg.rootfs_path = Some(rootfs_file.path().to_path_buf());
        cfg.memory_mib = 64;
        cfg.enable_console_rpc = true;
        cfg.raw_cmdline_only = true;

        let (vm, rpc_stream) = MicroVm::build(cfg).expect("MicroVm::build failed");
        assert!(rpc_stream.is_some());

        let exit_info = vm.run().expect("MicroVm::run failed");
        assert_eq!(exit_info.reason, VcpuStopReason::GuestReset);
        assert_eq!(exit_info.serial_output, "virt OK\n");
    }

    fn mmio_read_u32(t: &MmioTransport, offset: u64) -> u32 {
        let mut buf = [0u8; 4];
        t.read(offset, &mut buf);
        u32::from_le_bytes(buf)
    }

    fn mmio_write_u32(t: &mut MmioTransport, offset: u64, val: u32) {
        t.write(offset, &val.to_le_bytes());
    }

    /// Helper to configure a split virtqueue on `MmioTransport` and push a descriptor chain.
    fn setup_queue(
        t: &mut MmioTransport,
        q_idx: u32,
        desc: u64,
        avail: u64,
        used: u64,
        size: u32,
    ) {
        mmio_write_u32(t, 0x030, q_idx);
        mmio_write_u32(t, 0x038, size);
        mmio_write_u32(t, 0x080, desc as u32);
        mmio_write_u32(t, 0x084, (desc >> 32) as u32);
        mmio_write_u32(t, 0x090, avail as u32);
        mmio_write_u32(t, 0x094, (avail >> 32) as u32);
        mmio_write_u32(t, 0x0A0, used as u32);
        mmio_write_u32(t, 0x0A4, (used >> 32) as u32);
        mmio_write_u32(t, 0x044, 1); // QueueReady
    }

    fn write_desc(mem: &GuestMemoryMmap, desc_table: u64, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let base = desc_table + u64::from(idx) * 16;
        mem.write_obj(addr, GuestAddress(base)).unwrap();
        mem.write_obj(len, GuestAddress(base + 8)).unwrap();
        mem.write_obj(flags, GuestAddress(base + 12)).unwrap();
        mem.write_obj(next, GuestAddress(base + 14)).unwrap();
    }

    #[test]
    fn virtio_blk_read_write_flush_via_mmio_transport() {
        let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 2 * 1024 * 1024)]).unwrap());
        let backing = NamedTempFile::new().unwrap();
        backing.as_file().set_len(8192).unwrap();
        let file = backing.reopen().unwrap();

        let blk = VirtioBlock::new(file).unwrap();
        let irq_evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let q_evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let mut transport = MmioTransport::new(
            Box::new(blk),
            Arc::clone(&mem),
            irq_evt.try_clone().unwrap(),
            vec![q_evt],
        )
        .unwrap();

        assert_eq!(mmio_read_u32(&transport, 0x000), VIRTIO_MMIO_MAGIC);
        assert_eq!(mmio_read_u32(&transport, 0x008), VIRTIO_ID_BLOCK);

        // Negotiate VIRTIO_F_VERSION_1
        mmio_write_u32(&mut transport, 0x070, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        mmio_write_u32(&mut transport, 0x024, 1);
        mmio_write_u32(&mut transport, 0x020, (VIRTIO_F_VERSION_1 >> 32) as u32);
        mmio_write_u32(
            &mut transport,
            0x070,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );

        let desc_addr = 0x10000;
        let avail_addr = 0x12000;
        let used_addr = 0x14000;
        setup_queue(&mut transport, 0, desc_addr, avail_addr, used_addr, 16);
        mmio_write_u32(
            &mut transport,
            0x070,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );

        // Prepare a VIRTIO_BLK_T_OUT (write) to sector 1
        let hdr_addr = 0x20000;
        let data_addr = 0x21000;
        let status_addr = 0x22000;
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&1u32.to_le_bytes()); // OUT
        hdr[8..16].copy_from_slice(&1u64.to_le_bytes()); // sector 1
        mem.write_slice(&hdr, GuestAddress(hdr_addr)).unwrap();
        let pattern = [0x5Au8; 512];
        mem.write_slice(&pattern, GuestAddress(data_addr)).unwrap();
        mem.write_slice(&[0xFF], GuestAddress(status_addr)).unwrap();

        // Descriptor flags: NEXT=1, WRITE=2
        write_desc(&mem, desc_addr, 0, hdr_addr, 16, 1, 1);
        write_desc(&mem, desc_addr, 1, data_addr, 512, 1, 2);
        write_desc(&mem, desc_addr, 2, status_addr, 1, 2, 0);

        // Avail ring: ring[0] = 0, idx = 1
        mem.write_obj(0u16, GuestAddress(avail_addr + 4)).unwrap();
        mem.write_obj(1u16, GuestAddress(avail_addr + 2)).unwrap();

        // Kick queue 0
        mmio_write_u32(&mut transport, 0x050, 0);

        // Poll until used.idx becomes 1
        let mut completed = false;
        for _ in 0..200 {
            let used_idx: u16 = mem.read_obj(GuestAddress(used_addr + 2)).unwrap();
            if used_idx == 1 {
                completed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(completed, "virtio-blk write did not complete");
        let mut st = [0xFFu8; 1];
        mem.read_slice(&mut st, GuestAddress(status_addr)).unwrap();
        assert_eq!(st[0], 0);

        // Verify host file sector 1 contains the written pattern
        transport.reset();
        let mut check = [0u8; 512];
        use std::os::unix::fs::FileExt;
        backing.as_file().read_exact_at(&mut check, 512).unwrap();
        assert_eq!(check, pattern);
    }

    #[test]
    fn virtio_console_tx_rx_loopback() {
        let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 2 * 1024 * 1024)]).unwrap());
        let (console, mut host_stream) = VirtioConsole::new().unwrap();
        let irq_evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let q0_evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let q1_evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let mut transport = MmioTransport::new(
            Box::new(console),
            Arc::clone(&mem),
            irq_evt,
            vec![q0_evt, q1_evt],
        )
        .unwrap();

        assert_eq!(mmio_read_u32(&transport, 0x008), VIRTIO_ID_CONSOLE);

        mmio_write_u32(&mut transport, 0x070, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        mmio_write_u32(&mut transport, 0x024, 1);
        mmio_write_u32(&mut transport, 0x020, (VIRTIO_F_VERSION_1 >> 32) as u32);
        mmio_write_u32(
            &mut transport,
            0x070,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        // Queue 0 (rx) and Queue 1 (tx)
        setup_queue(&mut transport, 0, 0x10000, 0x11000, 0x12000, 16);
        setup_queue(&mut transport, 1, 0x13000, 0x14000, 0x15000, 16);
        mmio_write_u32(
            &mut transport,
            0x070,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );

        // 1. Guest TX -> Host
        let tx_buf = 0x20000;
        mem.write_slice(b"ping-from-guest", GuestAddress(tx_buf)).unwrap();
        write_desc(&mem, 0x13000, 0, tx_buf, 15, 0, 0);
        mem.write_obj(0u16, GuestAddress(0x14000 + 4)).unwrap();
        mem.write_obj(1u16, GuestAddress(0x14000 + 2)).unwrap();
        mmio_write_u32(&mut transport, 0x050, 1);

        let mut got = [0u8; 15];
        host_stream.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ping-from-guest");

        // 2. Host -> Guest RX
        let rx_buf = 0x21000;
        write_desc(&mem, 0x10000, 0, rx_buf, 64, 2, 0); // WRITE flag = 2
        mem.write_obj(0u16, GuestAddress(0x11000 + 4)).unwrap();
        mem.write_obj(1u16, GuestAddress(0x11000 + 2)).unwrap();
        mmio_write_u32(&mut transport, 0x050, 0);

        host_stream.write_all(b"pong-from-host").unwrap();
        host_stream.flush().unwrap();

        let mut done = false;
        for _ in 0..200 {
            let used_idx: u16 = mem.read_obj(GuestAddress(0x12000 + 2)).unwrap();
            if used_idx == 1 {
                done = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(done, "virtio-console RX did not complete");
        let mut rx_got = [0u8; 14];
        mem.read_slice(&mut rx_got, GuestAddress(rx_buf)).unwrap();
        assert_eq!(&rx_got, b"pong-from-host");

        transport.reset();
    }

    #[test]
    fn virtio_net_unix_stream_frame_tx_rx() {
        let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 2 * 1024 * 1024)]).unwrap());
        let (mut peer, dev_stream) = UnixStream::pair().unwrap();
        let net = VirtioNet::from_unix_stream(VirtioNetConfig::default_mac(), dev_stream).unwrap();

        let irq_evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let q0_evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let q1_evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let mut transport = MmioTransport::new(
            Box::new(net),
            Arc::clone(&mem),
            irq_evt,
            vec![q0_evt, q1_evt],
        )
        .unwrap();

        assert_eq!(mmio_read_u32(&transport, 0x008), VIRTIO_ID_NET);
        mmio_write_u32(&mut transport, 0x070, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        mmio_write_u32(&mut transport, 0x024, 1);
        mmio_write_u32(&mut transport, 0x020, (VIRTIO_F_VERSION_1 >> 32) as u32);
        mmio_write_u32(
            &mut transport,
            0x070,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        setup_queue(&mut transport, 0, 0x10000, 0x11000, 0x12000, 16);
        setup_queue(&mut transport, 1, 0x13000, 0x14000, 0x15000, 16);
        mmio_write_u32(
            &mut transport,
            0x070,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );

        // Guest TX -> peer socket (12-byte virtio_net_hdr + 20-byte fake eth frame)
        let mut tx_pkt = vec![0u8; 12];
        let eth_payload = b"ETHERNET_TEST_FRAME!";
        tx_pkt.extend_from_slice(eth_payload);
        mem.write_slice(&tx_pkt, GuestAddress(0x20000)).unwrap();
        write_desc(&mem, 0x13000, 0, 0x20000, tx_pkt.len() as u32, 0, 0);
        mem.write_obj(0u16, GuestAddress(0x14000 + 4)).unwrap();
        mem.write_obj(1u16, GuestAddress(0x14000 + 2)).unwrap();
        mmio_write_u32(&mut transport, 0x050, 1);

        let mut len_hdr = [0u8; 4];
        peer.read_exact(&mut len_hdr).unwrap();
        let frame_len = u32::from_be_bytes(len_hdr) as usize;
        assert_eq!(frame_len, eth_payload.len());
        let mut got_eth = vec![0u8; frame_len];
        peer.read_exact(&mut got_eth).unwrap();
        assert_eq!(&got_eth, eth_payload);

        // Peer socket -> Guest RX
        let rx_buf = 0x21000;
        write_desc(&mem, 0x10000, 0, rx_buf, 128, 2, 0);
        mem.write_obj(0u16, GuestAddress(0x11000 + 4)).unwrap();
        mem.write_obj(1u16, GuestAddress(0x11000 + 2)).unwrap();
        mmio_write_u32(&mut transport, 0x050, 0);

        let reply_eth = b"REPLY_FROM_HOST_NET!";
        peer.write_all(&(reply_eth.len() as u32).to_be_bytes()).unwrap();
        peer.write_all(reply_eth).unwrap();
        peer.flush().unwrap();

        let mut rx_done = false;
        for _ in 0..200 {
            let used_idx: u16 = mem.read_obj(GuestAddress(0x12000 + 2)).unwrap();
            if used_idx == 1 {
                rx_done = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(rx_done, "virtio-net RX did not complete");
        let mut rx_data = vec![0u8; 12 + reply_eth.len()];
        mem.read_slice(&mut rx_data, GuestAddress(rx_buf)).unwrap();
        assert_eq!(&rx_data[12..], reply_eth);

        transport.reset();
    }
}
