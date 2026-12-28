//! Local, digest-pinned layer files and single-platform OCI image manifests.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use purr_net::{json, layer};

use super::Blob;

const MAX_MANIFEST: u64 = 8 << 20;

pub(super) struct Source {
    pub(super) path: PathBuf,
    pub(super) blob: Blob,
}

impl Source {
    pub(super) fn new(path: &Path, id: &str, declared: Option<u64>) -> Result<Self, String> {
        let digest = layer::parse(id).ok_or("expected a lowercase SHA-256 digest")?;
        let meta = path
            .symlink_metadata()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if !meta.is_file() || declared.is_some_and(|n| n != meta.len()) {
            return Err(format!("wrong layer type or size at {}", path.display()));
        }
        Ok(Self {
            path: path.into(),
            blob: Blob {
                digest,
                size: meta.len(),
            },
        })
    }
}

pub(super) fn oci(layout: &str, pinned: &str) -> Result<Vec<Source>, String> {
    let dir = Path::new(layout).join("blobs/sha256");
    let hash = layer::parse(pinned).ok_or("invalid OCI manifest SHA-256")?;
    let manifest = Source::new(&dir.join(layer::hex(&hash)), pinned, None)?;
    let open = || -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut reader =
            layer::Checking::new(File::open(&manifest.path)?, hash).take(MAX_MANIFEST + 1);
        reader.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = open().map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_MANIFEST {
        return Err("image manifest exceeds 8 MiB".into());
    }
    let image = json::parse(&bytes).map_err(|e| e.to_string())?;
    if image.get("schemaVersion").and_then(json::Value::as_i64) != Some(2) {
        return Err("expected an OCI schemaVersion 2 manifest".into());
    }
    let config = image.get("config").ok_or("missing image config")?;
    let layers = image
        .get("layers")
        .and_then(json::Value::as_array)
        .ok_or("missing image layers")?;
    if layers.len() > 254 {
        return Err("too many image layers".into());
    }
    let mut result = vec![manifest];
    for descriptor in std::iter::once(config).chain(layers) {
        let id = descriptor
            .get("digest")
            .and_then(json::Value::as_str)
            .and_then(|s| s.strip_prefix("sha256:"))
            .ok_or("expected a sha256 image descriptor")?;
        let digest = layer::parse(id).ok_or("invalid layer digest")?;
        let size = descriptor
            .get("size")
            .and_then(json::Value::as_i64)
            .and_then(|n| u64::try_from(n).ok())
            .ok_or("missing or invalid image size")?;
        result.push(Source::new(&dir.join(layer::hex(&digest)), id, Some(size))?);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn a_pinned_oci_manifest_selects_its_exact_config_and_layers() {
        let layout = tempfile::tempdir().unwrap();
        let root = layout.path().to_str().unwrap();
        let dir = layout.path().join("blobs/sha256");
        std::fs::create_dir_all(&dir).unwrap();
        let store = |bytes: &[u8]| {
            let id = layer::hex(&Sha256::digest(bytes).into());
            std::fs::write(dir.join(&id), bytes).unwrap();
            id
        };
        let config = store(b"{}");
        let blob = store(b"hello");
        let text = format!(
            r#"{{"schemaVersion":2,"config":{{"size":2,"digest":"sha256:{config}"}},"layers":[{{"size":5,"digest":"sha256:{blob}"}}]}}"#
        );
        let pinned = store(text.as_bytes());
        let items = oci(root, &pinned).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[1].path, dir.join(config));
        assert_eq!(items[2].path, dir.join(blob));
        let wrong = store(text.replace("\"size\":5", "\"size\":6").as_bytes());
        assert!(oci(root, &wrong).is_err());
        let invalid = store(text.replace("sha256:", "sha512:").as_bytes());
        assert!(oci(root, &invalid).is_err());
        std::fs::write(dir.join(&pinned), b"{}").unwrap();
        assert!(oci(root, &pinned).is_err());
        assert!(oci(root, "../outside").is_err());
    }
}
