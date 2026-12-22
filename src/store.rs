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
    pub snapshot_scope: Option<String>,
    /// Unfiltered execution layers may contain ignored files. Keep them local.
    pub private_steps: bool,
    /// Registry push can retain references to remote layers in local tags.
    pub registry_push: bool,
    /// Keep registry-backed base layers and bound cache records remote until a
    /// consumer demands their bytes (`path`, `reader` or `materialize`).
    pub lazy_push: bool,
    // A reference is registered by a registry manifest, never by an
    // untrusted layer URL. Presence in this map is not local availability.
    origins: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    fetches: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    inflight: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::Mutex<()>>>>,
    >,
    // One authenticated client per source repository, shared by the
    // workers that fetch several base layers at once.
    registries: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Remote>>>,
    /// Context file digests computed by this process (see `context::Memo`).
    pub(crate) hashes: std::sync::Arc<crate::context::Memo>,
}

type Remote =
    std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<crate::registry_config::Registry>>>>;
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
            snapshot_scope: None,
            private_steps: false,
            registry_push: false,
            lazy_push: false,
            origins: Default::default(),
            fetches: Default::default(),
            inflight: Default::default(),
            registries: Default::default(),
            hashes: Default::default(),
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
            let registry = self.registry(&source, &image)?;
            self.download(desc, || {
                crate::registry::fetch(self, &registry, &image, desc)
            })?;
        }
        Ok(path)
    }
    fn registry(
        &self,
        source: &str,
        image: &oci_client::Reference,
    ) -> Result<std::sync::Arc<crate::registry_config::Registry>> {
        let slot = self
            .registries
            .lock()
            .unwrap()
            .entry(source.to_owned())
            .or_default()
            .clone();
        // Concurrent fetches from one repository wait for a single handshake.
        let mut slot = slot.lock().unwrap();
        if let Some(registry) = &*slot {
            return Ok(registry.clone());
        }
        let registry = crate::registry_config::Registry::open(image)?;
        registry.retry(|| {
            Ok(registry
                .client
                .auth(image, &registry.auth, oci_client::RegistryOperation::Pull)?)
        })?;
        let registry = std::sync::Arc::new(registry);
        *slot = Some(registry.clone());
        Ok(registry)
    }
    // Concurrent readers of one remote blob (a catalog scan, the pod
    // preparation thread, a RUN miss) share a single download.
    fn download(&self, desc: &Descriptor, fetch: impl FnOnce() -> Result<()>) -> Result<()> {
        let slot = self
            .inflight
            .lock()
            .unwrap()
            .entry(desc.digest.clone())
            .or_default()
            .clone();
        let _turn = slot.lock().unwrap_or_else(|e| e.into_inner());
        if !self.has(desc)? {
            self.fetches
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            fetch()?;
        }
        Ok(())
    }
    /// Reuse the connection that resolved a manifest for its layers.
    #[cfg(target_os = "linux")]
    pub(crate) fn adopt(
        &self,
        reference: &oci_client::Reference,
        registry: std::sync::Arc<crate::registry_config::Registry>,
    ) {
        let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(registry)));
        self.registries
            .lock()
            .unwrap()
            .insert(reference.whole(), slot);
    }

    /// Download a missing remote blob while `read` consumes the same bytes.
    /// The result is returned only once the whole blob matches its digest.
    /// `None` means that the caller must read the local file instead: the
    /// blob was already there, `read` failed, or a retry broke the stream.
    #[cfg(target_os = "linux")]
    pub(crate) fn stream<T: Send>(
        &self,
        desc: &Descriptor,
        read: impl FnOnce(Box<dyn Read + Send>) -> Result<T> + Send,
    ) -> Result<Option<T>> {
        let Some(source) = self.origin(desc).filter(|_| self.is_remote(desc)) else {
            return Ok(None);
        };
        ensure!(
            !crate::cli::offline(),
            "remote layer {} unavailable offline",
            desc.digest
        );
        let image = crate::registry::reference(&source)?;
        let registry = self.registry(&source, &image)?;
        let mut value = None;
        self.download(desc, || {
            std::thread::scope(|scope| {
                let (share, blocks) = std::sync::mpsc::sync_channel(64);
                let reader = std::thread::Builder::new().spawn_scoped(scope, move || {
                    read(Box::new(Blocks {
                        blocks,
                        current: io::Cursor::default(),
                    }))
                })?;
                let fetched =
                    crate::registry::fetch_shared(self, &registry, &image, desc, Some(share));
                let result = reader.join();
                fetched?;
                value = result.ok().and_then(Result::ok);
                Ok(())
            })
        })?;
        Ok(value)
    }

    /// A blob registered from a registry manifest whose bytes are not local.
    pub fn is_remote(&self, desc: &Descriptor) -> bool {
        self.origin(desc).is_some() && !self.has(desc).unwrap_or(false)
    }

    /// Fetch every missing remote blob in `blobs` before a consumer reads it.
    /// A RUN worker is a separate process without the in-memory origin map,
    /// and `path` would otherwise download one layer at a time. Each source
    /// registry authenticates once, then the largest blobs start first.
    pub fn materialize<'a>(&self, blobs: impl IntoIterator<Item = &'a Descriptor>) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        let mut groups = std::collections::BTreeMap::<String, Vec<&Descriptor>>::new();
        for d in blobs {
            if !seen.insert(&d.digest) || self.has(d)? {
                continue;
            }
            if let Some(source) = self.origin(d) {
                groups.entry(source).or_default().push(d);
            }
        }
        if groups.is_empty() {
            return Ok(());
        }
        ensure!(!crate::cli::offline(), "remote layers unavailable offline");
        let _elapsed = crate::timing::start("fetch remote layers");
        let mut sources = Vec::with_capacity(groups.len());
        let mut jobs = Vec::new();
        for (source, layers) in groups {
            let image = crate::registry::reference(&source)?;
            let registry = self.registry(&source, &image)?;
            jobs.extend(layers.into_iter().map(|d| (sources.len(), d)));
            sources.push((image, registry));
        }
        jobs.sort_by_key(|(_, d)| std::cmp::Reverse(d.size));
        crate::parallel::try_for_each(jobs.into_iter(), 4, |(i, d)| {
            let (image, registry) = &sources[i];
            self.download(d, || crate::registry::fetch(self, registry, image, d))
                .with_context(|| format!("fetching remote layer {}", d.digest))
        })
    }

    /// Number of remote blobs downloaded on demand by this process.
    #[cfg(test)]
    pub fn fetched(&self) -> usize {
        self.fetches.load(std::sync::atomic::Ordering::Relaxed)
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
                    .num_threads(gzip_threads(payload))?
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

    /// A step may hit: either an imported record or any local step record.
    /// Speculative work for a RUN miss (base unpack, pod layer decode) waits
    /// for an actual miss unless this is false.
    pub fn may_hit(&self) -> bool {
        self.steps.imported()
            || fs::read_dir(self.root.join("steps")).is_ok_and(|mut d| d.next().is_some())
    }

    fn scoped_step<'a>(&self, id: &'a str) -> Result<std::borrow::Cow<'a, str>> {
        match &self.snapshot_scope {
            Some(scope) => Ok(key((scope, id))?.into()),
            None => Ok(id.into()),
        }
    }

    pub fn cached_step(&self, id: &str) -> Result<Option<Layer>> {
        let scoped = self.scoped_step(id)?;
        let id = scoped.as_ref();
        let p = self.root.join("steps").join(id);
        if let Ok(bytes) = fs::read(p)
            && let Ok(layer) = serde_json::from_slice::<Layer>(&bytes)
            && self.has(&layer.blob)?
            && hex_digest(&layer.diff_id).is_ok()
        {
            if !self.private_steps {
                self.steps.used(id, &layer);
            }
            return Ok(Some(layer));
        }
        if let Some(layer) = self.steps.lookup(id) {
            self.record_step(id, &layer)?;
            return Ok(Some(layer));
        }
        Ok(None)
    }
    pub fn remember(&self, id: &str, layer: &Layer) -> Result<()> {
        self.record_step(&self.scoped_step(id)?, layer)
    }
    fn record_step(&self, id: &str, layer: &Layer) -> Result<()> {
        if !self.private_steps {
            self.steps.used(id, layer);
        }
        atomic(
            &self.root.join("steps").join(id),
            &serde_json::to_vec(layer)?,
        )
    }
}

// The bytes of a download, as they arrive.
#[cfg(target_os = "linux")]
struct Blocks {
    blocks: std::sync::mpsc::Receiver<Vec<u8>>,
    current: io::Cursor<Vec<u8>>,
}

#[cfg(target_os = "linux")]
impl Read for Blocks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.current.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            match self.blocks.recv() {
                Ok(block) => self.current = io::Cursor::new(block),
                Err(_) => return Ok(0),
            }
        }
    }
}

// Blocks are 512 KiB and independent of the thread count (see gzip.rs), so
// more workers never change the bytes. Keep one worker per few blocks.
fn gzip_threads(payload: u64) -> usize {
    let blocks = usize::try_from(payload / (512 * 1024)).unwrap_or(usize::MAX);
    crate::parallel::cores().min(12).min(blocks.max(2))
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

/// A minimal anonymous OCI registry over plain HTTP on 127.0.0.1. It serves
/// blobs only, and records every blob download and the peak concurrency.
#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    use std::{
        collections::HashMap,
        io::{BufRead, BufReader},
        net::TcpListener,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    #[derive(Default)]
    pub struct Counters {
        pub gets: Mutex<HashMap<String, usize>>,
        active: AtomicUsize,
        /// Answer this many blob downloads with a retryable error.
        pub busy: AtomicUsize,
        pub peak: AtomicUsize,
    }

    pub struct Registry {
        pub host: String,
        pub counters: Arc<Counters>,
        blobs: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    }

    impl Registry {
        pub fn start(delay: Duration) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let host = listener.local_addr().unwrap().to_string();
            let counters = Arc::new(Counters::default());
            let blobs = Arc::new(Mutex::new(HashMap::<String, Vec<u8>>::new()));
            let (c, b) = (counters.clone(), blobs.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let (c, b) = (c.clone(), b.clone());
                    std::thread::spawn(move || {
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_err() {
                            return;
                        }
                        loop {
                            let mut header = String::new();
                            if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                                break;
                            }
                        }
                        let mut parts = line.split_whitespace();
                        let (method, path) =
                            (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                        let digest = path.rsplit_once("/blobs/").map(|(_, d)| d.to_owned());
                        let manifest = path.rsplit_once("/manifests/").map(|(_, r)| r.to_owned());
                        let mut kind = "application/octet-stream".to_owned();
                        let body = match (&digest, &manifest) {
                            (Some(d), _) => b.lock().unwrap().get(d).cloned(),
                            (_, Some(r)) => b
                                .lock()
                                .unwrap()
                                .get(&format!("manifest:{r}"))
                                .cloned()
                                .inspect(|body| {
                                    kind = serde_json::from_slice::<Value>(body)
                                        .ok()
                                        .and_then(|v| v["mediaType"].as_str().map(str::to_owned))
                                        .unwrap_or(kind.clone());
                                }),
                            _ if path.trim_end_matches('/') == "/v2" => Some(b"{}".to_vec()),
                            _ => None,
                        };
                        if let (Some(d), Some(_), "GET") = (&digest, &body, method) {
                            *c.gets.lock().unwrap().entry(d.clone()).or_default() += 1;
                            let now = c.active.fetch_add(1, Ordering::SeqCst) + 1;
                            c.peak.fetch_max(now, Ordering::SeqCst);
                            std::thread::sleep(delay);
                            c.active.fetch_sub(1, Ordering::SeqCst);
                        }
                        let busy = digest.is_some()
                            && method == "GET"
                            && c.busy
                                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                                    n.checked_sub(1)
                                })
                                .is_ok();
                        let (status, body) = match body {
                            _ if busy => ("503 Service Unavailable", Vec::new()),
                            Some(body) => ("200 OK", body),
                            None => ("404 Not Found", Vec::new()),
                        };
                        let _ = write!(
                            stream,
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: {kind}\r\nDocker-Content-Digest: sha256:{}\r\nConnection: close\r\n\r\n",
                            body.len(),
                            hash(&body)
                        );
                        if method != "HEAD" {
                            let _ = stream.write_all(&body);
                        }
                    });
                }
            });
            Self {
                host,
                counters,
                blobs,
            }
        }

        /// Serve `data` and return its descriptor.
        pub fn blob(&self, media: &str, data: &[u8]) -> Descriptor {
            let d = Descriptor {
                media_type: media.into(),
                digest: format!("sha256:{}", hash(data)),
                size: data.len() as u64,
                extra: Default::default(),
            };
            self.blobs
                .lock()
                .unwrap()
                .insert(d.digest.clone(), data.to_vec());
            d
        }

        /// Serve a manifest by tag and by digest.
        pub fn manifest(&self, tag: &str, body: &Value) -> Descriptor {
            let data = serde_json::to_vec(body).unwrap();
            let d = self.blob(MANIFEST, &data);
            let mut blobs = self.blobs.lock().unwrap();
            blobs.insert(format!("manifest:{tag}"), data.clone());
            blobs.insert(format!("manifest:{}", d.digest), data);
            d
        }

        pub fn reference(&self) -> oci_client::Reference {
            crate::registry::reference(&format!("{}/lazy/test:v1", self.host)).unwrap()
        }

        pub fn downloads(&self) -> usize {
            self.counters.gets.lock().unwrap().values().sum()
        }

        pub fn downloads_of(&self, d: &Descriptor) -> usize {
            self.counters
                .gets
                .lock()
                .unwrap()
                .get(&d.digest)
                .copied()
                .unwrap_or(0)
        }
    }

    pub fn gzip_layer(files: &[(&str, &[u8])]) -> (Vec<u8>, String) {
        let mut tar = tar::Builder::new(Vec::new());
        for (name, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_uid(0);
            h.set_gid(0);
            h.set_mtime(0);
            tar.append_data(&mut h, name, *data).unwrap();
        }
        let raw = tar.into_inner().unwrap();
        let diff = format!("sha256:{}", hash(&raw));
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&raw).unwrap();
        (gz.finish().unwrap(), diff)
    }
}

#[cfg(test)]
mod tests {
    use super::{fixture::Registry, *};
    use std::time::{Duration, Instant};

    fn store(dir: &Path) -> Store {
        Store::locked_in(dir, false).unwrap()
    }

    #[test]
    fn remote_layers_stay_remote_until_materialized_in_parallel() {
        let registry = Registry::start(Duration::from_millis(300));
        let temp = tempfile::tempdir().unwrap();
        let store = store(temp.path());
        let reference = registry.reference();
        let layers: Vec<_> = (0..4u8)
            .map(|i| registry.blob(&format!("{LAYER}+gzip"), &[i; 4096]))
            .collect();
        for d in &layers {
            store.remote(d, &reference);
            assert!(store.is_remote(d));
        }
        // Registering an origin never downloads anything.
        assert_eq!(registry.downloads(), 0);
        let local = store.put(LAYER, b"local").unwrap();
        let unknown = Descriptor {
            digest: format!("sha256:{}", "1".repeat(64)),
            ..local.clone()
        };
        let started = Instant::now();
        store
            .materialize(layers.iter().chain([&local, &unknown]).chain(&layers))
            .unwrap();
        let elapsed = started.elapsed();
        for d in &layers {
            assert!(store.has(d).unwrap() && !store.is_remote(d));
            assert_eq!(registry.downloads_of(d), 1, "one download per blob");
        }
        assert_eq!(registry.downloads(), 4);
        assert!(
            registry
                .counters
                .peak
                .load(std::sync::atomic::Ordering::SeqCst)
                >= 2,
            "layers must download concurrently"
        );
        assert!(
            elapsed < Duration::from_millis(1100),
            "serial fetch took {elapsed:?}"
        );
        assert_eq!(store.fetched(), 4);
        // Already local: no further request.
        store.materialize(&layers).unwrap();
        assert_eq!(registry.downloads(), 4);
    }

    #[test]
    fn concurrent_readers_share_one_download() {
        let registry = Registry::start(Duration::from_millis(200));
        let temp = tempfile::tempdir().unwrap();
        let store = store(temp.path());
        let d = registry.blob(LAYER, &[7; 8192]);
        store.remote(&d, &registry.reference());
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| store.read(&d).unwrap()))
                .collect();
            for r in readers {
                assert_eq!(r.join().unwrap(), vec![7; 8192]);
            }
        });
        store.materialize([&d]).unwrap();
        assert_eq!(registry.downloads_of(&d), 1);
    }

    #[test]
    fn may_hit_reflects_imported_and_local_records() {
        let temp = tempfile::tempdir().unwrap();
        let store = store(temp.path());
        assert!(!store.may_hit());
        let layer = store.make_layer(None, 0, |_| Ok(())).unwrap();
        store.remember(&"a".repeat(64), &layer).unwrap();
        assert!(store.may_hit());
    }
}
