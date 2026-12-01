# Objective
Build a complete CLI application in **Rust** that implements its own lightweight microVM hypervisor directly on top of Linux `/dev/kvm` (without Firecracker, QEMU, or Cloud Hypervisor) to build and run microVMs from an uncompressed Linux kernel (`vmlinux`) and an `ext4` root filesystem (`rootfs.ext4`).

The tool must **parse a `Dockerfile` directly and execute each build instruction (`FROM`, `RUN`, `COPY`, `ENV`, `WORKDIR`, `CMD`, `ENTRYPOINT`) inside a live custom microVM**, flushing and persisting the modified block device to `rootfs.ext4` upon completion.

---

## Technology Stack & Crates

Use the `rust-vmm` ecosystem primitives rather than external hypervisor binaries:
- **KVM & Memory**: `kvm-ioctls`, `kvm-bindings`, `vm-memory` (with `backend-mmap`), `vmm-sys-util`
- **Kernel Loading**: `linux-loader` (ELF `vmlinux` loader for `x86_64` / `aarch64` + boot params / e820 memory map setup)
- **Devices & Event Loop**: `vm-superio` (16550 UART serial console), `virtio-device`, `virtio-queue`, `epoll` (via `nix` or `libc`)
- **OCI Image Pulling & Tar**: `oci-distribution` (or `reqwest` + `flate2` + `tar`) to fetch base layers directly from registries without Docker
- **CLI & Serialization**: `clap`, `serde`, `serde_json`, `anyhow`, `tokio` (for async OCI downloads and host/guest control socket)

---

## Architecture & Workspace Layout

Structure the project as a Cargo workspace with two binaries and shared libraries:

```text
microvm-builder/
├── Cargo.toml                  # Workspace definition
├── crates/
│   ├── vmm/                    # Custom KVM Virtual Machine Monitor library
│   │   ├── src/cpu.rs          # vCPU creation, KVM_RUN loop, MSRs/CPUID/regs setup
│   │   ├── src/mem.rs          # GuestMemoryMmap setup, e820 table, kernel loading
│   │   ├── src/irq.rs          # IrqChip (PIC/IOAPIC/LAPIC), eventfd IRQ injection
│   │   ├── src/serial.rs       # 16550 UART on PIO 0x3F8 (COM1) for earlyprintk/console
│   │   ├── src/virtio/
│   │   │   ├── mmio.rs         # VirtIO-MMIO transport (registered via kernel cmdline)
│   │   │   ├── blk.rs          # VirtIO-Block backed by rootfs.ext4 (read/write/flush)
│   │   │   ├── vsock.rs        # VirtIO-Vsock (or VirtIO-Serial) host-guest RPC transport
│   │   │   └── net.rs          # VirtIO-Net (TAP or user-space slirp/gvproxy socket)
│   │   └── src/vm.rs           # Top-level VMM builder & lifecycle orchestrator
│   ├── dockerfile/             # Dockerfile parser & build state machine
│   ├── image/                  # OCI registry puller, layer unpacker, mkfs.ext4 wrapper
│   ├── cli/                    # Host CLI binary (`vm-tool build` / `vm-tool run`)
│   └── guest-init/             # Statically-linked PID 1 agent (`x86_64-unknown-linux-musl`)