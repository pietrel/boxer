//! Shared CLI helpers: networking arg parsing, `boxer-init` discovery, hex encoding.

use anyhow::{Context, Result, bail};
use boxer_vmm::{KernelImage, NetBackendConfig, VirtioNetConfig};
use clap::Args;
use flate2::read::GzDecoder;
use std::io::Read;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Gzip-compressed uncompressed ELF `vmlinux` kernel embedded at compile time by `build.rs`.
static EMBEDDED_VMLINUX_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/vmlinux.gz"));

/// Decompress the embedded `vmlinux` kernel directly into memory.
pub fn load_embedded_vmlinux() -> Result<Vec<u8>> {
    let mut decoder = GzDecoder::new(EMBEDDED_VMLINUX_GZ);
    let mut bytes = Vec::with_capacity(20 * 1024 * 1024);
    decoder
        .read_to_end(&mut bytes)
        .context("failed to decompress embedded vmlinux kernel")?;
    Ok(bytes)
}

/// Resolve the kernel to boot: explicit `--kernel <path>` if provided, otherwise the embedded `vmlinux`.
pub fn resolve_kernel(override_path: Option<&Path>) -> Result<KernelImage> {
    match override_path {
        Some(path) => Ok(KernelImage::Path(path.to_path_buf())),
        None => Ok(KernelImage::Bytes(load_embedded_vmlinux()?)),
    }
}

#[derive(Debug, Clone, Args)]
pub struct NetArgs {
    /// Attach VirtIO-Net to an existing host TAP interface (e.g., tap0).
    #[arg(long, conflicts_with_all = ["net_sock", "net_dgram"])]
    pub net_tap: Option<String>,

    /// Attach VirtIO-Net to a Unix SOCK_STREAM frame socket (gvproxy / passt / QEMU stream).
    #[arg(long, conflicts_with_all = ["net_tap", "net_dgram"])]
    pub net_sock: Option<PathBuf>,

    /// Attach VirtIO-Net to a Unix SOCK_DGRAM raw Ethernet frame socket.
    #[arg(long, conflicts_with_all = ["net_tap", "net_sock"])]
    pub net_dgram: Option<PathBuf>,

    /// Guest IPv4 CIDR address for eth0 (e.g., 172.16.0.2/24).
    #[arg(long)]
    pub guest_ip: Option<String>,

    /// Guest IPv4 default gateway (e.g., 172.16.0.1).
    #[arg(long)]
    pub guest_gw: Option<String>,

    /// Guest DNS nameserver written to /etc/resolv.conf (e.g., 1.1.1.1).
    #[arg(long)]
    pub dns: Option<String>,

    /// Guest MAC address (default: 02:42:ac:11:00:02).
    #[arg(long)]
    pub mac: Option<String>,
}

impl NetArgs {
    pub fn to_virtio_net_config(&self) -> Result<Option<VirtioNetConfig>> {
        let backend = if let Some(ref ifname) = self.net_tap {
            NetBackendConfig::Tap {
                ifname: ifname.clone(),
            }
        } else if let Some(ref path) = self.net_sock {
            NetBackendConfig::UnixStream { path: path.clone() }
        } else if let Some(ref path) = self.net_dgram {
            NetBackendConfig::UnixDatagram { path: path.clone() }
        } else {
            return Ok(None);
        };

        let mac = match &self.mac {
            Some(s) => parse_mac(s)?,
            None => VirtioNetConfig::default_mac(),
        };

        Ok(Some(VirtioNetConfig { mac, backend }))
    }

    /// Generate `boxer.net=...` and `boxer.dns=...` kernel command-line parameters.
    pub fn guest_cmdline_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(ref cidr) = self.guest_ip {
            match &self.guest_gw {
                Some(gw) => args.push(format!("boxer.net={cidr}:{gw}")),
                None => args.push(format!("boxer.net={cidr}")),
            }
        }
        if let Some(ref dns) = self.dns {
            args.push(format!("boxer.dns={dns}"));
        }
        args
    }
}

fn parse_mac(s: &str) -> Result<[u8; 6]> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 6 {
        bail!("invalid MAC address '{s}' (expected 6 colon-separated hex bytes)");
    }
    let mut mac = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        mac[i] = u8::from_str_radix(part, 16)
            .with_context(|| format!("invalid hex byte '{part}' in MAC address '{s}'"))?;
    }
    Ok(mac)
}

/// Locate the statically-linked `boxer-init` guest agent binary.
pub fn locate_guest_init(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        bail!("specified --guest-init '{}' does not exist", p.display());
    }

    if let Ok(env_path) = std::env::var("BOXER_GUEST_INIT") {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Ok(p);
        }
    }

    let mut candidates = vec![
        PathBuf::from("target/x86_64-unknown-linux-musl/release/boxer-init"),
        PathBuf::from("target/x86_64-unknown-linux-musl/debug/boxer-init"),
    ];

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("boxer-init"));
            if let Some(target_dir) = dir.parent() {
                candidates.push(target_dir.join("x86_64-unknown-linux-musl/release/boxer-init"));
                candidates.push(target_dir.join("x86_64-unknown-linux-musl/debug/boxer-init"));
            }
        }
    }

    for cand in &candidates {
        if cand.is_file() {
            return Ok(cand.clone());
        }
    }

    bail!(
        "could not locate statically-linked `boxer-init` binary.\n\
         Build it with:\n\
           cargo build -p boxer-guest-init --target x86_64-unknown-linux-musl --release\n\
         or pass --guest-init <path>."
    )
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub const DEFAULT_PASST_GUEST_IP: &str = "172.16.0.2/24";
pub const DEFAULT_PASST_GUEST_GW: &str = "172.16.0.1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortProto {
    Tcp,
    Udp,
}

/// Parsed Docker-style `-p` / `--publish` specification:
/// `[BIND_IP:]HOST_PORT[:GUEST_PORT][/tcp|/udp]` or `PORT[/tcp|/udp]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortMapping {
    pub bind_ip: Option<Ipv4Addr>,
    pub host_port: u16,
    pub guest_port: u16,
    pub proto: PortProto,
}

impl PortMapping {
    pub fn parse(raw: &str) -> Result<Self> {
        let (addr_part, proto) = match raw.rsplit_once('/') {
            Some((left, "tcp")) => (left, PortProto::Tcp),
            Some((left, "udp")) => (left, PortProto::Udp),
            Some((_, other)) => {
                bail!("invalid protocol '/{other}' in -p '{raw}' (expected /tcp or /udp)")
            }
            None => (raw, PortProto::Tcp),
        };

        let parts: Vec<&str> = addr_part.split(':').collect();
        let (bind_ip, host_port_str, guest_port_str) = match parts.as_slice() {
            [port] => (None, *port, *port),
            [host, guest] => (None, *host, *guest),
            [ip, host, guest] => {
                let parsed_ip: Ipv4Addr = ip
                    .parse()
                    .with_context(|| format!("invalid bind IPv4 '{ip}' in -p '{raw}'"))?;
                (Some(parsed_ip), *host, *guest)
            }
            _ => bail!(
                "invalid port publish spec '{raw}' (expected PORT, HOST:GUEST, or IP:HOST:GUEST)"
            ),
        };

        let host_port: u16 = host_port_str
            .parse()
            .with_context(|| format!("invalid host port '{host_port_str}' in -p '{raw}'"))?;
        let guest_port: u16 = guest_port_str
            .parse()
            .with_context(|| format!("invalid guest port '{guest_port_str}' in -p '{raw}'"))?;
        if host_port == 0 || guest_port == 0 {
            bail!("port numbers must be between 1 and 65535 in -p '{raw}'");
        }

        Ok(Self {
            bind_ip,
            host_port,
            guest_port,
            proto,
        })
    }

    /// Format into a `passt` `-t`/`-u` port specification (`[ADDR/]HOST:GUEST`).
    pub fn to_passt_spec(&self) -> String {
        match self.bind_ip {
            Some(ip) => format!("{ip}/{}:{}", self.host_port, self.guest_port),
            None => format!("{}:{}", self.host_port, self.guest_port),
        }
    }
}

/// RAII handle for a managed `passt` child process backing `boxer run -p ...`.
pub struct ManagedPasst {
    child: Child,
    sock_path: PathBuf,
}

impl ManagedPasst {
    pub fn spawn(
        ports: &[PortMapping],
        guest_cidr: &str,
        guest_gw: &str,
        dns: Option<&str>,
    ) -> Result<Self> {
        let (ip_str, prefix_str) = guest_cidr
            .split_once('/')
            .ok_or_else(|| anyhow::anyhow!("invalid --guest-ip '{guest_cidr}' (expected IP/PREFIX)"))?;
        let prefix: u32 = prefix_str
            .parse()
            .with_context(|| format!("invalid prefix length in '{guest_cidr}'"))?;
        if prefix > 32 {
            bail!("invalid IPv4 prefix length '/{prefix}' in '{guest_cidr}'");
        }
        let mask_u32 = if prefix == 0 {
            0
        } else {
            !0u32 << (32 - prefix)
        };
        let netmask = Ipv4Addr::from(mask_u32);

        let sock_path = std::env::temp_dir().join(format!(
            "boxer-passt-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_file(&sock_path);

        let mut cmd = Command::new("passt");
        cmd.arg("-f")
            .arg("-4")
            .arg("-1")
            .arg("-m")
            .arg("1500")
            .arg("-s")
            .arg(&sock_path)
            .arg("-a")
            .arg(ip_str)
            .arg("-n")
            .arg(netmask.to_string())
            .arg("-g")
            .arg(guest_gw);

        if let Some(dns_ip) = dns {
            cmd.arg("--dns-forward").arg(dns_ip);
        }

        for pm in ports {
            match pm.proto {
                PortProto::Tcp => cmd.arg("-t").arg(pm.to_passt_spec()),
                PortProto::Udp => cmd.arg("-u").arg(pm.to_passt_spec()),
            };
        }

        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().context(
            "failed to spawn `passt` for -p/--publish port forwarding (is `passt` installed?)",
        )?;

        // Wait up to 3s for passt to bind its Unix socket (failing fast if passt exits early).
        let deadline = Instant::now() + Duration::from_secs(3);
        while !sock_path.exists() {
            if let Some(status) = child.try_wait()? {
                let mut err_text = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut err_text);
                }
                bail!(
                    "`passt` exited prematurely ({status}) while setting up port forwarding:\n{}",
                    err_text.trim()
                );
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("timed out waiting for `passt` to create socket {}", sock_path.display());
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        Ok(Self { child, sock_path })
    }

    pub fn sock_path(&self) -> &Path {
        &self.sock_path
    }
}

impl Drop for ManagedPasst {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_docker_style_port_mappings() {
        let p1 = PortMapping::parse("8080").unwrap();
        assert_eq!(p1.bind_ip, None);
        assert_eq!(p1.host_port, 8080);
        assert_eq!(p1.guest_port, 8080);
        assert_eq!(p1.proto, PortProto::Tcp);
        assert_eq!(p1.to_passt_spec(), "8080:8080");

        let p2 = PortMapping::parse("8080:80").unwrap();
        assert_eq!(p2.host_port, 8080);
        assert_eq!(p2.guest_port, 80);
        assert_eq!(p2.to_passt_spec(), "8080:80");

        let p3 = PortMapping::parse("127.0.0.1:9000:8080/tcp").unwrap();
        assert_eq!(p3.bind_ip, Some(Ipv4Addr::LOCALHOST));
        assert_eq!(p3.host_port, 9000);
        assert_eq!(p3.guest_port, 8080);
        assert_eq!(p3.to_passt_spec(), "127.0.0.1/9000:8080");

        let p4 = PortMapping::parse("5353:53/udp").unwrap();
        assert_eq!(p4.proto, PortProto::Udp);
        assert_eq!(p4.to_passt_spec(), "5353:53");

        assert!(PortMapping::parse("0:80").is_err());
        assert!(PortMapping::parse("8080:80/sctp").is_err());
    }
}
