//! OCI registry image pulling (`linux/amd64`) with local content-addressed blob caching.

use anyhow::{Context, Result, bail};
use boxer_protocol::ImageConfig;
use oci_client::client::{ClientConfig, ClientProtocol};
use oci_client::manifest::{OciDescriptor, OciImageManifest, OciManifest};
use oci_client::secrets::RegistryAuth;
use oci_client::{Client, Reference};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tracing::{debug, info};

/// Result of pulling an OCI image from a registry.
#[derive(Debug, Clone)]
pub struct PulledImage {
    pub reference: String,
    pub digest: String,
    pub config: ImageConfig,
    /// Ordered paths to cached layer blobs (bottom layer -> top layer).
    pub layer_paths: Vec<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct OciImageConfigDoc {
    config: Option<OciRuntimeConfig>,
}

#[derive(Debug, Deserialize)]
struct OciRuntimeConfig {
    #[serde(rename = "Env")]
    env: Option<Vec<String>>,
    #[serde(rename = "WorkingDir")]
    working_dir: Option<String>,
    #[serde(rename = "Entrypoint")]
    entrypoint: Option<Vec<String>>,
    #[serde(rename = "Cmd")]
    cmd: Option<Vec<String>>,
}

/// Default host cache directory (`~/.cache/boxer` or `/tmp/boxer-cache`).
pub fn default_cache_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("boxer");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".cache").join("boxer");
        }
    }
    PathBuf::from("/tmp/boxer-cache")
}

/// Pull an OCI image for `linux/amd64`, caching blobs under `cache_dir/blobs/`.
pub async fn pull_oci_image(image_ref: &str, cache_dir: &Path) -> Result<PulledImage> {
    let reference = Reference::from_str(image_ref)
        .with_context(|| format!("invalid OCI image reference '{image_ref}'"))?;

    let client = Client::new(ClientConfig {
        protocol: ClientProtocol::Https,
        ..Default::default()
    });
    let auth = RegistryAuth::Anonymous;

    info!("Pulling manifest for {reference}...");
    let (manifest, digest) = client
        .pull_manifest(&reference, &auth)
        .await
        .with_context(|| format!("failed to pull manifest for '{reference}'"))?;

    let (resolved_ref, image_manifest, resolved_digest) = match manifest {
        OciManifest::Image(img) => (reference.clone(), img, digest),
        OciManifest::ImageIndex(index) => {
            let entry = index
                .manifests
                .iter()
                .find(|m| {
                    m.platform.as_ref().is_some_and(|p| {
                        p.os == "linux".into() && p.architecture == "amd64".into()
                    })
                })
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "image index for '{reference}' has no linux/amd64 manifest"
                    )
                })?;

            let platform_ref = reference.clone_with_digest(entry.digest.clone());
            debug!("Resolved multi-arch index to linux/amd64 digest {}", entry.digest);
            let (sub_manifest, sub_digest) = client
                .pull_manifest(&platform_ref, &auth)
                .await
                .with_context(|| format!("failed to pull platform manifest '{}'", entry.digest))?;

            match sub_manifest {
                OciManifest::Image(img) => (platform_ref, img, sub_digest),
                OciManifest::ImageIndex(_) => {
                    bail!("unexpected nested OCI image index for '{reference}'")
                }
            }
        }
    };

    let blobs_dir = cache_dir.join("blobs");
    std::fs::create_dir_all(&blobs_dir)
        .with_context(|| format!("failed to create blob cache dir {}", blobs_dir.display()))?;

    // Pull config blob and parse ImageConfig
    let config_path = fetch_blob_cached(&client, &resolved_ref, &image_manifest.config, &blobs_dir).await?;
    let config_bytes = std::fs::read(&config_path)
        .with_context(|| format!("failed to read config blob {}", config_path.display()))?;
    let config = parse_oci_config(&config_bytes)?;

    // Pull all layer blobs sequentially (preserving exact layer order)
    let mut layer_paths = Vec::with_capacity(image_manifest.layers.len());
    for (idx, layer) in image_manifest.layers.iter().enumerate() {
        info!(
            "Fetching layer {}/{} ({})...",
            idx + 1,
            image_manifest.layers.len(),
            &layer.digest[..layer.digest.len().min(19)]
        );
        let path = fetch_blob_cached(&client, &resolved_ref, layer, &blobs_dir).await?;
        layer_paths.push(path);
    }

    Ok(PulledImage {
        reference: image_ref.to_string(),
        digest: resolved_digest,
        config,
        layer_paths,
    })
}

async fn fetch_blob_cached(
    client: &Client,
    reference: &Reference,
    desc: &OciDescriptor,
    blobs_dir: &Path,
) -> Result<PathBuf> {
    let safe_name = desc.digest.replace(':', "_");
    let final_path = blobs_dir.join(&safe_name);

    if final_path.exists() {
        if verify_digest(&final_path, &desc.digest).is_ok() {
            debug!("Cache hit for blob {}", desc.digest);
            return Ok(final_path);
        }
        let _ = std::fs::remove_file(&final_path);
    }

    let tmp_path = blobs_dir.join(format!("{safe_name}.part.{}", std::process::id()));
    {
        let mut out = tokio::fs::File::create(&tmp_path)
            .await
            .with_context(|| format!("failed to create temp blob {}", tmp_path.display()))?;
        client
            .pull_blob(reference, desc, &mut out)
            .await
            .with_context(|| format!("failed to download blob {}", desc.digest))?;
        tokio::io::AsyncWriteExt::flush(&mut out).await?;
    }

    verify_digest(&tmp_path, &desc.digest)?;
    std::fs::rename(&tmp_path, &final_path).with_context(|| {
        format!(
            "failed to move verified blob {} -> {}",
            tmp_path.display(),
            final_path.display()
        )
    })?;

    Ok(final_path)
}

fn verify_digest(path: &Path, expected: &str) -> Result<()> {
    let Some(expected_hex) = expected.strip_prefix("sha256:") else {
        // Non-sha256 digest: accept without failing.
        return Ok(());
    };
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    let actual_hex = format!("{:x}", hasher.finalize());
    if actual_hex != expected_hex {
        bail!(
            "digest mismatch for {}: expected {expected_hex}, got {actual_hex}",
            path.display()
        );
    }
    Ok(())
}

/// Parse an OCI image config JSON document into Boxer's `ImageConfig`.
pub fn parse_oci_config(bytes: &[u8]) -> Result<ImageConfig> {
    let doc: OciImageConfigDoc =
        serde_json::from_slice(bytes).context("failed to parse OCI image config JSON")?;

    let mut env = BTreeMap::new();
    let mut workdir = "/".to_string();
    let mut entrypoint = None;
    let mut cmd = None;

    if let Some(cfg) = doc.config {
        if let Some(env_list) = cfg.env {
            for item in env_list {
                if let Some((k, v)) = item.split_once('=') {
                    env.insert(k.to_string(), v.to_string());
                }
            }
        }
        if let Some(wd) = cfg.working_dir {
            if !wd.is_empty() {
                workdir = wd;
            }
        }
        if let Some(ep) = cfg.entrypoint {
            if !ep.is_empty() {
                entrypoint = Some(ep);
            }
        }
        if let Some(c) = cfg.cmd {
            if !c.is_empty() {
                cmd = Some(c);
            }
        }
    }

    // Ensure PATH has a sane default if the base image omitted it.
    env.entry("PATH".to_string()).or_insert_with(|| {
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string()
    });

    Ok(ImageConfig {
        env,
        workdir,
        entrypoint,
        cmd,
    })
}

/// Helper to construct an `OciImageManifest` list check (unused outside tests/diagnostics).
#[allow(dead_code)]
fn _manifest_layers(m: &OciImageManifest) -> usize {
    m.layers.len()
}
