//! OCI image pulling, tar/gzip layer unpacking, and unprivileged `rootfs.ext4` creation.

pub mod ext4;
pub mod oci;
pub mod unpack;

pub use ext4::{build_ext4_image, prepare_staging_rootfs, verify_ext4_image};
pub use oci::{PulledImage, default_cache_dir, parse_oci_config, pull_oci_image};
pub use unpack::{unpack_layers, unpack_single_layer};

#[cfg(test)]
mod tests {
    use super::*;
    use boxer_protocol::ImageConfig;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::fs::{self, File};
    use tar::{Builder, Header};
    use tempfile::TempDir;

    fn make_tar_gz(path: &std::path::Path, entries: &[(&str, &[u8])]) {
        let f = File::create(path).unwrap();
        let enc = GzEncoder::new(f, Compression::default());
        let mut tar = Builder::new(enc);
        for (name, data) in entries {
            let mut hdr = Header::new_gnu();
            hdr.set_size(data.len() as u64);
            hdr.set_mode(0o644);
            hdr.set_cksum();
            tar.append_data(&mut hdr, name, *data).unwrap();
        }
        let enc = tar.into_inner().unwrap();
        enc.finish().unwrap();
    }

    #[test]
    fn unpacks_layers_with_whiteouts_and_builds_valid_ext4() {
        let tmp = TempDir::new().unwrap();
        let layer1 = tmp.path().join("layer1.tar.gz");
        let layer2 = tmp.path().join("layer2.tar.gz");

        make_tar_gz(
            &layer1,
            &[
                ("etc/keep.txt", b"keep"),
                ("etc/remove.txt", b"old"),
                ("var/cache/a.txt", b"stale1"),
                ("var/cache/b.txt", b"stale2"),
            ],
        );

        make_tar_gz(
            &layer2,
            &[
                ("etc/.wh.remove.txt", b""),
                ("var/cache/.wh..wh..opq", b""),
                ("var/cache/fresh.txt", b"new"),
                ("app/hello.txt", b"hello boxer"),
            ],
        );

        let staging = tmp.path().join("staging");
        unpack_layers(&[layer1, layer2], &staging).unwrap();

        assert_eq!(fs::read_to_string(staging.join("etc/keep.txt")).unwrap(), "keep");
        assert!(!staging.join("etc/remove.txt").exists());
        assert!(!staging.join("var/cache/a.txt").exists());
        assert!(!staging.join("var/cache/b.txt").exists());
        assert_eq!(fs::read_to_string(staging.join("var/cache/fresh.txt")).unwrap(), "new");
        assert_eq!(fs::read_to_string(staging.join("app/hello.txt")).unwrap(), "hello boxer");

        // Fake guest-init binary + build ext4 + verify with e2fsck
        let fake_init = tmp.path().join("fake-init");
        fs::write(&fake_init, b"#!/bin/sh\n").unwrap();
        let cfg = ImageConfig::new();
        prepare_staging_rootfs(&staging, &fake_init, &cfg).unwrap();

        let ext4_path = tmp.path().join("rootfs.ext4");
        let size_mib = build_ext4_image(&staging, &ext4_path, Some(64)).unwrap();
        assert_eq!(size_mib, 64);
        verify_ext4_image(&ext4_path).unwrap();
    }

    #[test]
    fn parses_oci_image_config() {
        let json = br#"{
            "config": {
                "Env": ["PATH=/usr/bin:/bin", "APP=demo"],
                "WorkingDir": "/srv",
                "Entrypoint": ["/bin/app"],
                "Cmd": ["--serve"]
            }
        }"#;
        let cfg = parse_oci_config(json).unwrap();
        assert_eq!(cfg.workdir, "/srv");
        assert_eq!(cfg.env.get("APP").map(String::as_str), Some("demo"));
        assert_eq!(cfg.entrypoint, Some(vec!["/bin/app".into()]));
        assert_eq!(cfg.cmd, Some(vec!["--serve".into()]));
    }
}
