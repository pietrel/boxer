use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};

/// 4-byte framing magic ("BXRP": Boxer RPC).
pub const FRAME_MAGIC: [u8; 4] = *b"BXRP";

/// Maximum JSON header size per frame (4 MiB).
pub const MAX_JSON_LEN: u32 = 4 * 1024 * 1024;

/// Maximum binary payload size per frame (16 MiB).
pub const MAX_BIN_LEN: u32 = 16 * 1024 * 1024;

/// Default chunk size for streaming `COPY` files over VirtIO-Console.
pub const COPY_CHUNK_SIZE: usize = 256 * 1024;

/// Path inside the guest rootfs where final image metadata is stored.
pub const GUEST_IMAGE_CONFIG_PATH: &str = "/etc/boxer-image.json";

/// Path inside the guest rootfs where the static `boxer-init` binary is installed.
pub const GUEST_INIT_PATH: &str = "/sbin/boxer-init";

/// Persisted container image configuration (ENV, WORKDIR, ENTRYPOINT, CMD).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageConfig {
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_workdir")]
    pub workdir: String,
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default)]
    pub cmd: Option<Vec<String>>,
}

fn default_workdir() -> String {
    "/".to_string()
}

impl ImageConfig {
    pub fn new() -> Self {
        Self {
            env: BTreeMap::new(),
            workdir: default_workdir(),
            entrypoint: None,
            cmd: None,
        }
    }

    /// Resolves the final argv to execute according to Docker's ENTRYPOINT + CMD rules.
    pub fn resolve_argv(&self, cmd_override: Option<&[String]>) -> Vec<String> {
        let effective_cmd: Option<Vec<String>> = match cmd_override {
            Some(ov) if !ov.is_empty() => Some(ov.to_vec()),
            _ => self.cmd.clone(),
        };

        match (&self.entrypoint, effective_cmd) {
            (Some(ep), Some(cmd)) => {
                let mut out = ep.clone();
                out.extend(cmd);
                out
            }
            (Some(ep), None) => ep.clone(),
            (None, Some(cmd)) => cmd,
            (None, None) => vec!["/bin/sh".to_string()],
        }
    }
}

/// Request sent from the host CLI to `guest-init` over VirtIO-Console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostRequest {
    Ping,
    Mkdir {
        path: String,
        mode: u32,
    },
    CopyBegin {
        dest: String,
        mode: u32,
        is_dir: bool,
        symlink_target: Option<String>,
        size: u64,
    },
    /// Raw file bytes are carried in the binary tail of the frame.
    CopyChunk,
    CopyEnd,
    Run {
        argv: Vec<String>,
        env: BTreeMap<String, String>,
        workdir: String,
        #[serde(default)]
        attach_stdin: bool,
        #[serde(default)]
        tty: bool,
        #[serde(default)]
        cols: u16,
        #[serde(default)]
        rows: u16,
    },
    /// Raw stdin bytes forwarded to the active `Run` command in the binary frame tail.
    RunInput,
    /// Signals EOF on the active `Run` command's stdin pipe.
    RunStdinEof,
    /// Update PTY window size for an interactive `tty` exec session.
    RunResize {
        cols: u16,
        rows: u16,
    },
    WriteImageConfig {
        config: ImageConfig,
    },
    SyncAndShutdown,
}

/// Event/response sent from `guest-init` to the host CLI over VirtIO-Console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GuestEvent {
    Ready {
        pid: u32,
        kernel_release: String,
    },
    Pong,
    Ok,
    Error {
        message: String,
    },
    /// Raw output bytes are carried in the binary tail of the frame.
    RunOutput {
        is_stderr: bool,
    },
    RunExit {
        exit_code: i32,
    },
    ShutdownAck,
}

/// Write a framed message with an optional raw binary tail.
///
/// Wire format:
/// `[4B magic "BXRP"][4B json_len LE][4B bin_len LE][json bytes][bin bytes]`
pub fn write_frame<W: Write, T: Serialize>(
    writer: &mut W,
    msg: &T,
    bin_payload: &[u8],
) -> io::Result<()> {
    let json_bytes = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("json encode: {e}")))?;

    let json_len = u32::try_from(json_bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "json frame too large"))?;
    let bin_len = u32::try_from(bin_payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "binary payload too large"))?;

    if json_len > MAX_JSON_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "json length exceeds limit",
        ));
    }
    if bin_len > MAX_BIN_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "binary length exceeds limit",
        ));
    }

    let mut header = [0u8; 12];
    header[0..4].copy_from_slice(&FRAME_MAGIC);
    header[4..8].copy_from_slice(&json_len.to_le_bytes());
    header[8..12].copy_from_slice(&bin_len.to_le_bytes());

    writer.write_all(&header)?;
    writer.write_all(&json_bytes)?;
    if !bin_payload.is_empty() {
        writer.write_all(bin_payload)?;
    }
    writer.flush()
}

/// Read a framed message and its raw binary tail.
pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> io::Result<(T, Vec<u8>)> {
    let mut header = [0u8; 12];
    reader.read_exact(&mut header)?;

    if header[0..4] != FRAME_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid RPC frame magic: {:02x?}", &header[0..4]),
        ));
    }

    let json_len = u32::from_le_bytes(header[4..8].try_into().unwrap());
    let bin_len = u32::from_le_bytes(header[8..12].try_into().unwrap());

    if json_len > MAX_JSON_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("json frame length {json_len} exceeds max {MAX_JSON_LEN}"),
        ));
    }
    if bin_len > MAX_BIN_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("binary payload length {bin_len} exceeds max {MAX_BIN_LEN}"),
        ));
    }

    let mut json_buf = vec![0u8; json_len as usize];
    reader.read_exact(&mut json_buf)?;

    let mut bin_buf = vec![0u8; bin_len as usize];
    if bin_len > 0 {
        reader.read_exact(&mut bin_buf)?;
    }

    let msg: T = serde_json::from_slice(&json_buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("json decode: {e}")))?;

    Ok((msg, bin_buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn roundtrip_empty_and_binary_frames() {
        let mut wire = Vec::new();
        let req1 = HostRequest::Ping;
        write_frame(&mut wire, &req1, &[]).unwrap();

        let payload = vec![0xABu8; 512 * 1024];
        write_frame(&mut wire, &HostRequest::CopyChunk, &payload).unwrap();

        let mut cursor = Cursor::new(wire);
        let (decoded1, bin1): (HostRequest, Vec<u8>) = read_frame(&mut cursor).unwrap();
        assert_eq!(decoded1, req1);
        assert!(bin1.is_empty());

        let (decoded2, bin2): (HostRequest, Vec<u8>) = read_frame(&mut cursor).unwrap();
        assert_eq!(decoded2, HostRequest::CopyChunk);
        assert_eq!(bin2, payload);
    }

    #[test]
    fn rejects_invalid_magic() {
        let bad = b"NOPE\x02\x00\x00\x00\x00\x00\x00\x00{}";
        let mut cursor = Cursor::new(bad);
        let err = read_frame::<_, HostRequest>(&mut cursor).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn resolves_entrypoint_and_cmd() {
        let mut cfg = ImageConfig::new();
        assert_eq!(cfg.resolve_argv(None), vec!["/bin/sh"]);

        cfg.cmd = Some(vec!["echo".into(), "hi".into()]);
        assert_eq!(cfg.resolve_argv(None), vec!["echo", "hi"]);

        cfg.entrypoint = Some(vec!["/usr/bin/env".into()]);
        assert_eq!(cfg.resolve_argv(None), vec!["/usr/bin/env", "echo", "hi"]);

        let ov = vec!["ls".into(), "-la".into()];
        assert_eq!(
            cfg.resolve_argv(Some(&ov)),
            vec!["/usr/bin/env", "ls", "-la"]
        );
    }
}
