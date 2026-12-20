//! Content store. A ref or cache record is published only after all its blobs.
mod gzip;
use crate::platform::Platform;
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

pub const INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
pub const DOCKER_CONFIG: &str = "application/vnd.docker.container.image.v1+json";
pub const DOCKER_LAYER: &str = "application/vnd.docker.image.rootfs.diff.tar";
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
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, Value>,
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
    #[serde(skip)]
    pub source_layers: usize,
    #[serde(skip)]
    pub evidence: crate::attest::Evidence,
}

impl Image {
    pub fn windows(&self) -> bool {
        self.config["os"] == "windows"
    }
    pub fn empty(platform: &Platform) -> Self {
        let mut config = json!({"config":{"WorkingDir":"/"},"rootfs":{"type":"layers","diff_ids":[]},"history":[]});
        platform.apply(&mut config);
        if platform.os == "windows" {
            config["config"]["WorkingDir"] = json!(crate::winlayers::working_dir("/"));
        }
        Self {
            config,
            layers: Vec::new(),
            source_layers: 0,
            evidence: Default::default(),
            docker_layers: 0,
        }
    }

    pub fn validate(&self, platform: &Platform) -> Result<()> {
        ensure!(
            platform.matches(&Platform::from_config(&self.config, None)?),
            "wrong base platform, requested {platform}"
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

#[derive(Clone, Debug)]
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
}

#[derive(Clone)]
pub struct Store {
    pub root: PathBuf,
    _lease: std::sync::Arc<File>,
    pub steps: crate::cache::Steps,
    /// Registry push can retain references to remote layers in local tags.
    pub registry_push: bool,
    /// A solve without RUN can also reuse trusted remote COPY records.
    pub lazy_push: bool,
    // A reference is registered by a registry manifest, never by an
    // untrusted layer URL. Presence in this map is not local availability.
    origins: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
}
impl Store {
    pub fn untracked(&self) -> Self {
        Self {
            steps: Default::default(),
            ..self.clone()
        }
    }
    pub fn open() -> Result<Self> {
        Self::locked(false)
    }
    pub fn locked(exclusive: bool) -> Result<Self> {
        let root = match std::env::var_os("FLASHBAKE_CACHE") {
            Some(p) => PathBuf::from(p),
            None if crate::runtime::use_pod() => PathBuf::from("/flashbake/store"),
            None => PathBuf::from(std::env::var_os("HOME").context("set FLASHBAKE_CACHE")?)
                .join(".cache/flashbake"),
        }
        .join("v2");
        Self::locked_in(&root, exclusive)
    }

    pub(crate) fn locked_in(root: &Path, exclusive: bool) -> Result<Self> {
        fs::create_dir_all(root)?;
        let lease = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("store.lock"))?;
        if exclusive {
            lease.lock()?;
        } else {
            lease.lock_shared()?;
        }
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
            _lease: std::sync::Arc::new(lease),
            registry_push: false,
            lazy_push: false,
            origins: Default::default(),
            steps: Default::default(),
        })
    }

    pub fn remote(&self, d: &Descriptor, reference: &oci_client::Reference) {
        self.origins
            .lock()
            .unwrap()
            .insert(d.digest.clone(), reference.whole());
    }
    pub fn origin(&self, d: &Descriptor) -> Option<String> {
        self.origins.lock().unwrap().get(&d.digest).cloned()
    }
    // Readers demand bytes. Existence checks, writes and mounts must never
    // trigger a download (in particular while finishing the download itself).
    pub fn path(&self, desc: &Descriptor) -> Result<PathBuf> {
        let path = self.root.join(desc.path()?);
        if !self.has(desc)?
            && let Some(source) = self.origin(desc)
        {
            ensure!(
                !crate::cli::offline(),
                "remote layer {} unavailable offline",
                desc.digest
            );
            let image = crate::registry::reference(&source)?;
            let registry = crate::registry_config::Registry::open(&image)?;
            registry.retry(|| {
                Ok(registry.client.auth(
                    &image,
                    &registry.auth,
                    oci_client::RegistryOperation::Pull,
                )?)
            })?;
            crate::registry::fetch(self, &registry, &image, desc)?;
        }
        Ok(path)
    }
    pub fn has(&self, desc: &Descriptor) -> Result<bool> {
        Ok(fs::metadata(self.root.join(desc.path()?))
            .is_ok_and(|m| m.is_file() && m.len() == desc.size))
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
            extra: Default::default(),
            digest: format!("sha256:{}", hash(bytes)),
            size: bytes.len() as u64,
        };
        if !self.has(&d)? {
            let mut tmp = NamedTempFile::new_in(self.root.join("work"))?;
            tmp.write_all(bytes)?;
            self.install(tmp, &d)?;
        }
        Ok(d)
    }

    // Replacing an identical blob can unlink its inode just as a concurrent
    // tag is hard-linking it into an OCI layout. Publish each digest once.
    fn install(&self, tmp: NamedTempFile, d: &Descriptor) -> Result<()> {
        let path = self.root.join(d.path()?);
        if let Err(e) = tmp.persist_noclobber(&path) {
            if e.error.kind() != io::ErrorKind::AlreadyExists {
                return Err(e.into());
            }
            if !self.has(d)? {
                // Repair a truncated blob using the complete, verified file.
                e.file.persist(path)?;
            }
        }
        Ok(())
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
            extra: Default::default(),
            size: writer.bytes,
            digest: writer.digest(),
        };
        if let Some(expected) = expected {
            ensure!(
                expected.digest == d.digest && expected.size == d.size,
                "invalid blob: expected {} ({} bytes), got {} ({} bytes)",
                expected.digest,
                expected.size,
                d.digest,
                d.size
            );
        }
        let tmp = writer.inner.into_inner().map_err(|e| e.into_error())?;
        if !self.has(&d)? {
            self.install(tmp, &d)?;
        }
        Ok(d)
    }

    pub fn make_layer<F>(&self, gzip_level: Option<u8>, payload: u64, append: F) -> Result<Layer>
    where
        F: FnOnce(&mut LayerTar<'_>) -> Result<()>,
    {
        self.encode_layer(gzip_level, payload, |sink| {
            let mut tar = tar::Builder::new(sink);
            append(&mut tar)?;
            tar.into_inner()?;
            Ok(())
        })
    }

    pub(crate) fn encode_layer(
        &self,
        gzip_level: Option<u8>,
        payload: u64,
        write: impl FnOnce(&mut dyn LayerSink) -> Result<()>,
    ) -> Result<Layer> {
        let mut blob = self.temp()?;
        let diff_id = if let Some(level) = gzip_level {
            let level = Compression::new(level.into());
            let encode = |out: &mut dyn Write| -> Result<_> {
                let mut uncompressed = DigestWriter::new(out);
                write(&mut uncompressed)?;
                Ok(uncompressed.digest())
            };
            if payload >= 2 * 1024 * 1024 {
                // One gzip member with fixed deflate boundaries. Thread count
                // changes throughput, never the bytes or the diff ID.
                use gzp::{ZWriter, par::compress::ParCompressBuilder};
                let mut encoder = ParCompressBuilder::<gzip::StableGzip>::new()
                    .buffer_size(512 * 1024)?
                    .num_threads(crate::parallel::cores().min(4))?
                    .compression_level(level)
                    .from_writer(blob);
                let digest = encode(&mut encoder)?;
                blob = encoder.finish()?;
                digest
            } else {
                let mut encoder = GzEncoder::new(&mut blob, level);
                let digest = encode(&mut encoder)?;
                encoder.finish()?;
                digest
            }
        } else {
            write(&mut blob)?;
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

    pub fn cached_step(&self, id: &str) -> Result<Option<Layer>> {
        let p = self.root.join("steps").join(id);
        if let Ok(bytes) = fs::read(p)
            && let Ok(layer) = serde_json::from_slice::<Layer>(&bytes)
            && self.has(&layer.blob)?
            && hex_digest(&layer.diff_id).is_ok()
        {
            self.steps.used(id, &layer);
            return Ok(Some(layer));
        }
        if let Some(layer) = self.steps.lookup(id) {
            self.remember(id, &layer)?;
            return Ok(Some(layer));
        }
        Ok(None)
    }
    pub fn remember(&self, id: &str, layer: &Layer) -> Result<()> {
        self.steps.used(id, layer);
        atomic(
            &self.root.join("steps").join(id),
            &serde_json::to_vec(layer)?,
        )
    }
}

pub type BlobWriter = DigestWriter<BufWriter<NamedTempFile>>;
// A native tar uses one entry per path. Record the start of the complete
// entry (including any GNU long-name header) for direct reads from plain tar.
pub type LayerTar<'a> = tar::Builder<&'a mut dyn LayerSink>;
pub trait LayerSink: Write {
    fn offset(&self) -> Option<u64> {
        None
    }
}
impl LayerSink for DigestWriter<&mut dyn Write> {}
impl LayerSink for BlobWriter {
    fn offset(&self) -> Option<u64> {
        Some(self.bytes)
    }
}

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
    pub fn len(&self) -> u64 {
        self.bytes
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
