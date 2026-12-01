# Boxer

**Boxer** is a lightweight `x86_64` Linux `/dev/kvm` microVM hypervisor and live `Dockerfile` builder written in Rust on top of the `rust-vmm` ecosystem—with **no Firecracker, QEMU, or Cloud Hypervisor**.

Boxer pulls OCI base images directly from container registries, materializes an unprivileged `rootfs.ext4` disk image, boots a minimal uncompressed Linux kernel (`vmlinux`, embedded inside the `boxer` binary) in its own KVM microVM, executes `Dockerfile` instructions (`FROM`, `ARG`, `ENV`, `WORKDIR`, `COPY`, `RUN`, `CMD`, `ENTRYPOINT`) live inside the guest over a VirtIO-Console RPC channel, and flushes/persists the mutated ext4 filesystem to disk. Built images can be run as background microVM containers with Docker-style port publishing, `ps`, interactive PTY `exec -it`, and graceful `stop`.

---

## Features

- **Custom `/dev/kvm` Hypervisor (`crates/vmm`)**:
  - `x86_64` long-mode vCPU setup (CPUID, MSRs, GDT/IDT, 4-level identity page tables), in-kernel IRQCHIP (PIC/IOAPIC/LAPIC), PIT2, and Intel MP Spec v1.4 table generation.
  - Direct uncompressed ELF `vmlinux` loading from memory or disk via `linux-loader`.
  - 16550A UART serial console (`vm-superio`, COM1 `0x3F8`, IRQ 4).
  - Modern VirtIO-MMIO v2 transport with KVM `ioeventfd` kicks and `irqfd` interrupts:
    - **VirtIO-Block** backed by `rootfs.ext4` (`IN`/`OUT`/`FLUSH`/`GET_ID`).
    - **VirtIO-Console** (`/dev/hvc0`) for full-duplex framed Host↔Guest RPC.
    - **VirtIO-Net** supporting Linux TAP (`/dev/net/tun`), Unix `SOCK_STREAM` (4-byte BE length-prefixed Ethernet frames compatible with `passt`/`gvproxy`), and Unix `SOCK_DGRAM`.
- **Self-Contained Embedded Kernel**:
  - `crates/cli/build.rs` embeds a gzip-compressed minimal `vmlinux` directly into the `boxer` binary (automatically compiling it via `scripts/build-kernel.sh` if no `vmlinux` is present).
- **Live MicroVM Dockerfile Builder (`crates/dockerfile`, `crates/image`)**:
  - Direct OCI registry pulling (`oci-client` with `rustls-tls`) with SHA256-verified local blob caching and multi-arch `linux/amd64` resolution.
  - Tar/gzip layer unpacking honoring `.wh.*` and `.wh..wh..opq` OCI whiteouts.
  - Unprivileged `rootfs.ext4` creation (`mkfs.ext4 -d`) and post-build verification (`e2fsck -fn`).
- **Static Musl PID 1 Guest Agent (`crates/guest-init`)**:
  - Zero-dependency statically-linked `x86_64-unknown-linux-musl` binary installed at `/sbin/boxer-init`.
  - Serves `RUN`/`COPY`/`WORKDIR`/`SyncAndShutdown` during `boxer build`, and supervises container workloads with concurrent Unix98 PTY `exec -it` and graceful `stop` during `boxer run`.
- **Docker-Style Container Lifecycle (`crates/cli`)**:
  - Detached background `boxer run` with `-p HOST:GUEST` unprivileged port forwarding (via `passt`), `boxer ps`, `boxer exec [-it]`, `boxer stop`, and `boxer pull`.

---

## Workspace Layout

```text
boxer/
├── Cargo.toml                  # Cargo workspace root
├── .cargo/config.toml          # `cargo build-guest` musl alias
├── crates/
│   ├── protocol/               # Framed Host <-> Guest RPC protocol & ImageConfig
│   ├── vmm/                    # Custom x86_64 KVM VMM (vCPU, mem, IRQ, UART, VirtIO-MMIO)
│   ├── dockerfile/             # Dockerfile parser & build state machine
│   ├── image/                  # OCI puller, whiteout unpacker, mkfs.ext4 wrapper
│   ├── guest-init/             # Static musl PID 1 agent (`boxer-init`)
│   └── cli/                    # Host CLI binary (`boxer`) with embedded vmlinux
├── kernel/
│   └── microvm-x86_64.config   # Minimal monolithic x86_64 Linux kernel config
├── scripts/
│   └── build-kernel.sh         # Reproducible minimal Linux `vmlinux` builder
└── examples/
    ├── hello/                  # Basic Alpine Dockerfile example
    └── web/                    # Port 8080 HTTP + CGI dashboard example
```

---

## Prerequisites

- Linux `x86_64` host with read/write access to `/dev/kvm`
- Rust toolchain (`rustup`) with the musl target:
  ```bash
  rustup target add x86_64-unknown-linux-musl
  ```
- `e2fsprogs` (`mkfs.ext4`, `e2fsck`) for unprivileged ext4 image generation
- `passt` (optional, required for unprivileged `boxer run -p ...` port forwarding)
- Kernel build tools (`gcc`, `make`, `flex`, `bison`, `bc`, `perl`, `curl`, `tar`) if building `vmlinux` automatically from source

---

## Building

```bash
# 1. Build the statically-linked musl PID 1 guest agent
cargo build-guest

# 2. Build the host `boxer` binary (automatically builds & embeds vmlinux if not found)
cargo build --release -p boxer-cli
```

> **Kernel resolution order during `cargo build`:**
> `crates/cli/build.rs` checks `$BOXER_VMLINUX`, then `./vmlinux`, then `target/vmlinux`. If none exists, it automatically runs `./scripts/build-kernel.sh target/vmlinux` and embeds the compressed kernel inside `target/release/boxer`.

---

## Quick Start

### 1. Build & Run the Hello Example

```bash
# Build rootfs.ext4 by executing examples/hello/Dockerfile inside a live KVM microVM
./target/release/boxer build ./examples/hello

# Run in foreground to see output directly
./target/release/boxer run --foreground
```

### 2. Build & Run the Port 8080 Web Server Example

```bash
# Build the web example rootfs
./target/release/boxer build ./examples/web -o ./web.ext4

# Start detached in the background with port 8080 published to the host
./target/release/boxer run --name web --rootfs ./web.ext4 -p 8080:8080

# Visit http://127.0.0.1:8080 or curl the live CGI endpoint
curl http://127.0.0.1:8080/cgi-bin/info

# List running microVM containers (`-a` includes stopped/exited)
./target/release/boxer ps

# Run commands or open an interactive PTY shell inside the live microVM
./target/release/boxer exec web ps
./target/release/boxer exec -it web /bin/sh

# Gracefully stop the container, sync & remount ext4 read-only, and clean up
./target/release/boxer stop web
```

---

## CLI Commands

| Command | Description |
| :--- | :--- |
| `boxer build [CONTEXT]` | Parse a `Dockerfile`, pull its base OCI image, execute steps inside a live KVM microVM, and persist `rootfs.ext4` (`-f`, `-o`, `--memory`, `--disk-size`, `--build-arg`, `--kernel`, `-v`). |
| `boxer run` | Start a microVM container in the background (`--rootfs` defaults to `rootfs.ext4`, `--name`, `-p [IP:]HOST[:GUEST][/PROTO]`, `--memory`, `--foreground`, `--net-tap`, `--net-sock`, `--kernel`, `-v`). |
| `boxer ps [-a]` | List running (or all) microVM containers with ID, name, status, ports, and rootfs path. |
| `boxer exec [-it] <CONTAINER> <CMD>...` | Execute a command inside a running microVM over VirtIO-Console (`-i` stdin, `-t` guest Unix98 PTY, `-w` workdir, `-e KEY=VAL`). |
| `boxer stop [-f] <CONTAINER>` | Gracefully stop a running microVM container and flush its ext4 disk image. |
| `boxer pull <IMAGE> [-o rootfs.ext4]` | Pull an OCI image and materialize a bootable `rootfs.ext4` without a `Dockerfile`. |

---

## Testing

```bash
cargo test --workspace
```

Tests cover:
- **Real `/dev/kvm` execution**: boots a hand-assembled 64-bit ELF payload to verify 64-bit long mode, identity page tables, COM1 16550A serial output, VirtIO-MMIO register reads, and `reboot=k` reset.
- **VirtIO-MMIO v2 devices**: VirtIO-Block read/write/flush persistence, VirtIO-Console TX/RX loopback, and VirtIO-Net length-prefixed Unix stream TX/RX.
- **Dockerfile parser & build planner**: multi-line continuations, `$VAR`/`${VAR:-default}` expansion, `WORKDIR` chaining, `COPY` forms, and `ENTRYPOINT`/`CMD` precedence.
- **OCI image unpacker & ext4**: `.wh.*` and `.wh..wh..opq` whiteouts, `mkfs.ext4 -d`, and `e2fsck -fn`.
- **Protocol & CLI**: `"BXRP"` binary+JSON framing and Docker-style `-p` port mapping parsing.
