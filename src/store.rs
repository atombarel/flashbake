//! Content store. A ref or cache record is published only after all its blobs.
use anyhow::{Context, Result, ensure};
use flate2::{Compression, write::GzEncoder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
pub const LAYER: &str = "application/vnd.oci.image.layer.v1.tar";
pub const LAYOUT: &[u8] = br#"{"imageLayoutVersion":"1.0.0"}"#;

pub fn hash(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data))
}

pub fn key(value: impl Serialize) -> Result<String> {
    Ok(hash(serde_json::to_vec(&value)?))
}

pub fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub fn atomic(path: &Path, data: &[u8]) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(parent(path))?;
    tmp.write_all(data)?;
    tmp.persist(path)?;
    Ok(())
}

pub fn hex_digest(digest: &str) -> Result<&str> {
    let id = digest
        .strip_prefix("sha256:")
        .context("only sha256 digests are supported")?;
    ensure!(
        id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid SHA-256 digest"
    );
    Ok(id)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Descriptor {
    #[serde(rename = "mediaType")]
    pub media_type: String,
    pub digest: String,
    pub size: u64,
}

impl Descriptor {
    pub fn path(&self) -> Result<PathBuf> {
        Ok(Path::new("blobs/sha256").join(hex_digest(&self.digest)?))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Layer {
    pub blob: Descriptor,
    pub diff_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Image {
    pub config: Value,
    pub layers: Vec<Descriptor>,
    /// Ephemeral evidence from the selected engine, never trusted across builds.
    #[serde(skip)]
    pub docker_layers: usize,
}

impl Image {
    pub fn empty(arch: &str) -> Self {
        Self {
            config: json!({"architecture":arch,"os":"linux","config":{"WorkingDir":"/"},"rootfs":{"type":"layers","diff_ids":[]},"history":[]}),
            layers: Vec::new(),
            docker_layers: 0,
        }
    }

    pub fn validate(&self, arch: &str) -> Result<()> {
        ensure!(
            self.config["os"] == "linux" && self.config["architecture"] == arch,
            "wrong base platform, requested linux/{arch}"
        );
        ensure!(
            self.config["rootfs"]["type"] == "layers"
                && self.config["rootfs"]["diff_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.len() == self.layers.len()),
            "invalid rootfs layer list"
        );
        ensure!(
            self.config["config"].is_null() || self.config["config"].is_object(),
            "invalid image config"
        );
        for field in ["Labels", "ExposedPorts", "Volumes"] {
            let value = &self.config["config"][field];
            ensure!(
                value.is_null() || value.is_object(),
                "invalid image config field {field}"
            );
        }
        for (i, d) in self.layers.iter().enumerate() {
            d.path()?;
            hex_digest(
                self.config["rootfs"]["diff_ids"][i]
                    .as_str()
                    .context("missing diff ID")?,
            )?;
        }
        Ok(())
    }

    pub fn append(&mut self, layer: &Layer) {
        self.config["rootfs"]["diff_ids"]
            .as_array_mut()
            .expect("validated rootfs")
            .push(json!(layer.diff_id));
        self.layers.push(layer.blob.clone());
    }

    pub fn history(&mut self, text: &str, empty: bool) -> Result<()> {
        if self.config["history"].is_null() {
            self.config["history"] = json!([]);
        }
        self.config["history"]
            .as_array_mut()
            .context("invalid image history")?
            .push(json!({"created_by":text,"empty_layer":empty}));
        Ok(())
    }

    pub fn commit(&self, store: &Store) -> Result<Committed> {
        let config = store.put(CONFIG, &serde_json::to_vec(&self.config)?)?;
        let body =
            json!({"schemaVersion":2,"mediaType":MANIFEST,"config":config,"layers":self.layers});
        let manifest = store.put(MANIFEST, &serde_json::to_vec(&body)?)?;
        Ok(Committed {
            config,
            manifest,
            layers: self.layers.clone(),
        })
    }
}

pub struct Committed {
    pub config: Descriptor,
    pub manifest: Descriptor,
    pub layers: Vec<Descriptor>,
}

impl Committed {
    pub fn blobs(&self) -> impl Iterator<Item = &Descriptor> {
        [&self.manifest, &self.config]
            .into_iter()
            .chain(&self.layers)
    }
    pub fn index(&self, names: &[String]) -> Result<Vec<u8>> {
        let mut manifests = Vec::new();
        for name in names {
            let mut item = json!(self.manifest);
            item["annotations"] = json!({
                "io.containerd.image.name":name,
                "org.opencontainers.image.ref.name":name,
            });
            manifests.push(item);
        }
        if manifests.is_empty() {
            manifests.push(json!(self.manifest));
        }
        Ok(serde_json::to_vec(
            &json!({"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":manifests}),
        )?)
    }
}

#[derive(Clone)]
pub struct Store {
    pub root: PathBuf,
}
impl Store {
    pub fn open() -> Result<Self> {
        let root = match std::env::var_os("FLASHBAKE_CACHE") {
            Some(p) => PathBuf::from(p),
            None => PathBuf::from(std::env::var_os("HOME").context("set FLASHBAKE_CACHE")?)
                .join(".cache/flashbake"),
        }
        .join("v2");
        for dir in [
            "blobs/sha256",
            "bases",
            "images",
            "steps",
            "snapshots",
            "work",
            "indexes",
        ] {
            fs::create_dir_all(root.join(dir))?;
        }
        Ok(Self {
            root: root.canonicalize()?,
        })
    }

    pub fn import_oci(&self, input: impl Read, arch: Option<&str>) -> Result<Committed> {
        self.import_with(input, arch, |_, src, dest| {
            std::io::copy(src, dest)?;
            Ok(())
        })
    }

    pub fn import_with(
        &self,
        input: impl Read,
        arch: Option<&str>,
        copy: impl Fn(&Descriptor, &mut dyn Read, &mut BlobWriter) -> Result<()>,
    ) -> Result<Committed> {
        let mut index = Value::Null;
        let mut received = std::collections::HashSet::new();
        let input = BufReader::with_capacity(256 * 1024, input);
        for entry in tar::Archive::new(input).entries()? {
            let mut entry = entry?;
            let p = entry.path()?.into_owned();
            if p == Path::new("index.json") {
                index = serde_json::from_reader(entry.take(4 * 1024 * 1024))?;
            } else if let Ok(id) = p.strip_prefix("blobs/sha256")
                && entry.header().entry_type().is_file()
            {
                let expected = Descriptor {
                    digest: format!("sha256:{}", id.to_str().context("non-UTF8 blob ID")?),
                    size: entry.size(),
                    media_type: String::new(),
                };
                hex_digest(&expected.digest)?;
                let mut writer = self.temp()?;
                copy(&expected, &mut entry, &mut writer)?;
                let d = self.finish(writer, "", Some(&expected))?;
                received.insert(d.digest);
            }
        }
        // BuildKit may wrap the platform manifest and its attestations in
        // another index. Never silently reduce multiple platforms to the first.
        let mut pending = vec![index];
        let mut visited = std::collections::HashSet::new();
        let mut selected = None;
        while let Some(index) = pending.pop() {
            for entry in index["manifests"].as_array().context("missing OCI index")? {
                if entry["platform"]["os"] == "unknown"
                    || entry["annotations"]["vnd.docker.reference.type"] == "attestation-manifest"
                {
                    continue;
                }
                let manifest: Descriptor = serde_json::from_value(entry.clone())?;
                if !visited.insert(manifest.digest.clone()) {
                    continue;
                }
                ensure!(
                    received.contains(&manifest.digest),
                    "OCI archive is missing {}",
                    manifest.digest
                );
                let body: Value = serde_json::from_slice(&self.read(&manifest)?)?;
                if body["manifests"].is_array() {
                    pending.push(body);
                    continue;
                }
                let committed = Committed {
                    manifest,
                    config: serde_json::from_value(body["config"].clone())?,
                    layers: serde_json::from_value(body["layers"].clone())?,
                };
                let config: Value = serde_json::from_slice(&self.read(&committed.config)?)?;
                if config["os"] != "linux" || arch.is_some_and(|a| config["architecture"] != a) {
                    continue;
                }
                let image = Image {
                    config,
                    layers: committed.layers.clone(),
                    docker_layers: 0,
                };
                image.validate(
                    image.config["architecture"]
                        .as_str()
                        .context("missing architecture")?,
                )?;
                ensure!(
                    selected.is_none(),
                    "multiple images in OCI archive, use load --platform or build with -o type=oci,dest=... or --push"
                );
                selected = Some(committed);
            }
        }
        let committed = selected.context("no matching Linux image in OCI output")?;
        for d in committed.blobs() {
            ensure!(
                received.contains(&d.digest) && self.has(d)?,
                "OCI archive is missing {}",
                d.digest
            );
        }
        Ok(committed)
    }
    pub fn path(&self, desc: &Descriptor) -> Result<PathBuf> {
        Ok(self.root.join(desc.path()?))
    }
    pub fn has(&self, desc: &Descriptor) -> Result<bool> {
        Ok(fs::metadata(self.path(desc)?).is_ok_and(|m| m.is_file() && m.len() == desc.size))
    }

    pub fn read(&self, desc: &Descriptor) -> Result<Vec<u8>> {
        let data = fs::read(self.path(desc)?)?;
        ensure!(
            data.len() as u64 == desc.size && hash(&data) == hex_digest(&desc.digest)?,
            "corrupt blob {}",
            desc.digest
        );
        Ok(data)
    }

    pub fn put(&self, media: &str, bytes: &[u8]) -> Result<Descriptor> {
        let d = Descriptor {
            media_type: media.to_owned(),
            digest: format!("sha256:{}", hash(bytes)),
            size: bytes.len() as u64,
        };
        if !self.has(&d)? {
            atomic(&self.path(&d)?, bytes)?;
        }
        Ok(d)
    }

    pub fn temp(&self) -> Result<BlobWriter> {
        Ok(DigestWriter::new(BufWriter::with_capacity(
            128 * 1024,
            NamedTempFile::new_in(self.root.join("work"))?,
        )))
    }

    pub fn finish(
        &self,
        writer: BlobWriter,
        media: &str,
        expected: Option<&Descriptor>,
    ) -> Result<Descriptor> {
        let d = Descriptor {
            media_type: media.to_owned(),
            size: writer.bytes,
            digest: writer.digest(),
        };
        if let Some(expected) = expected {
            ensure!(
                expected == &d,
                "invalid blob: expected {} ({} bytes), got {} ({} bytes)",
                expected.digest,
                expected.size,
                d.digest,
                d.size
            );
        }
        let tmp = writer.inner.into_inner().map_err(|e| e.into_error())?;
        if !self.has(&d)? {
            tmp.persist(self.path(&d)?)?;
        }
        Ok(d)
    }

    pub fn make_layer<F>(&self, gzip_level: Option<u8>, append: F) -> Result<Layer>
    where
        F: FnOnce(&mut tar::Builder<&mut dyn Write>) -> Result<()>,
    {
        let mut blob = self.temp()?;
        let diff_id = if let Some(level) = gzip_level {
            let mut encoder = GzEncoder::new(&mut blob, Compression::new(level.into()));
            let mut uncompressed = DigestWriter::new(&mut encoder);
            let mut tar = tar::Builder::new(&mut uncompressed as &mut dyn Write);
            append(&mut tar)?;
            tar.into_inner()?;
            let digest = uncompressed.digest();
            encoder.finish()?;
            digest
        } else {
            let mut tar = tar::Builder::new(&mut blob as &mut dyn Write);
            append(&mut tar)?;
            tar.into_inner()?;
            blob.digest()
        };
        let media = if gzip_level.is_some() {
            format!("{LAYER}+gzip")
        } else {
            LAYER.to_owned()
        };
        Ok(Layer {
            blob: self.finish(blob, &media, None)?,
            diff_id,
        })
    }

    pub fn reader(&self, d: &Descriptor) -> Result<Box<dyn Read + Send>> {
        let reader = BufReader::with_capacity(128 * 1024, File::open(self.path(d)?)?);
        if d.media_type.ends_with("gzip") {
            Ok(Box::new(flate2::bufread::MultiGzDecoder::new(reader)))
        } else if d.media_type.ends_with("zstd") {
            Ok(Box::new(zstd::Decoder::with_buffer(reader)?))
        } else {
            ensure!(
                d.media_type.ends_with(".tar"),
                "unsupported layer format {}",
                d.media_type
            );
            Ok(Box::new(reader))
        }
    }

    pub fn tag(&self, name: &str, image: &Committed) -> Result<PathBuf> {
        let dir = self.root.join("images").join(hash(name));
        fs::create_dir_all(dir.join("blobs/sha256"))?;
        for d in image.blobs() {
            let dest = dir.join(d.path()?);
            if let Err(e) = fs::hard_link(self.path(d)?, dest)
                && e.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e.into());
            }
        }
        if !dir.join("oci-layout").exists() {
            atomic(&dir.join("oci-layout"), LAYOUT)?;
        }
        atomic(&dir.join("index.json"), &image.index(&[name.to_owned()])?)?;
        Ok(dir)
    }

    pub fn cached_step(&self, id: &str) -> Result<Option<Layer>> {
        let p = self.root.join("steps").join(id);
        if let Ok(bytes) = fs::read(p)
            && let Ok(layer) = serde_json::from_slice::<Layer>(&bytes)
            && self.has(&layer.blob)?
            && hex_digest(&layer.diff_id).is_ok()
        {
            return Ok(Some(layer));
        }
        Ok(None)
    }
    pub fn remember(&self, id: &str, layer: &Layer) -> Result<()> {
        atomic(
            &self.root.join("steps").join(id),
            &serde_json::to_vec(layer)?,
        )
    }
}

pub type BlobWriter = DigestWriter<BufWriter<NamedTempFile>>;
pub struct DigestWriter<W> {
    inner: W,
    sha: Sha256,
    bytes: u64,
}
impl<W> DigestWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            sha: Sha256::new(),
            bytes: 0,
        }
    }
    pub fn digest(&self) -> String {
        format!("sha256:{}", hex::encode(self.sha.clone().finalize()))
    }
}
impl<W: Write> Write for DigestWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(data)?;
        self.sha.update(&data[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
