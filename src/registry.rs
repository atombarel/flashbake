use crate::{
    bundle::Bundle,
    platform::Platform,
    registry_config::{self, Registry},
    runtime::transfer::Transfer,
    store::{
        DOCKER_LIST, DOCKER_MANIFEST, Descriptor, INDEX, Image, MANIFEST, Store, atomic, hash, key,
    },
};
use anyhow::{Context, Result, ensure};
use oci_client::{Reference, RegistryOperation, manifest::OciDescriptor};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

// The reference crate compiles a large Unicode regex once per process. Accept
// a strict ASCII subset directly and leave everything else to its full parser.
pub fn reference(raw: &str) -> Result<Reference> {
    fn simple(raw: &str) -> Option<Reference> {
        let (raw, digest) = match raw.split_once('@') {
            Some((name, d)) => {
                crate::store::hex_digest(d).ok()?;
                (name, Some(d))
            }
            None => (raw, None),
        };
        let (name, tag) = match raw.rsplit_once(':') {
            Some((name, tag)) if !tag.contains('/') => {
                if tag.is_empty()
                    || tag.len() > 128
                    || tag.starts_with(['.', '-'])
                    || !tag
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                {
                    return None;
                }
                (name, Some(tag))
            }
            _ => (raw, None),
        };
        let (domain, path) = match name.split_once('/') {
            Some((host, rest)) if host.contains(['.', ':']) || host == "localhost" => {
                let host_name = if let Some((h, port)) = host.split_once(':') {
                    // `u16::from_str` also accepts a leading `+`.
                    if !port.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    port.parse::<u16>().ok()?;
                    h
                } else {
                    host
                };
                if host_name.split('.').any(|p| {
                    p.is_empty()
                        || p.starts_with('-')
                        || p.ends_with('-')
                        || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }) {
                    return None;
                }
                (
                    if host == "index.docker.io" {
                        "docker.io"
                    } else {
                        host
                    },
                    rest,
                )
            }
            _ => ("docker.io", name),
        };
        if path.split('/').any(|word| {
            word.split(['.', '-', '_']).any(|s| {
                s.is_empty()
                    || !s
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
        }) {
            return None;
        }
        let repo = if domain == "docker.io" && !path.contains('/') {
            format!("library/{path}")
        } else {
            path.to_owned()
        };
        if repo.len() > 255 {
            return None;
        }
        Some(match (tag, digest) {
            (Some(t), Some(d)) => {
                Reference::with_tag_and_digest(domain.into(), repo, t.into(), d.into())
            }
            (_, Some(d)) => Reference::with_digest(domain.into(), repo, d.into()),
            (t, None) => Reference::with_tag(domain.into(), repo, t.unwrap_or("latest").into()),
        })
    }
    if let Some(r) = simple(raw) {
        Ok(r)
    } else {
        Ok(raw.parse()?)
    }
}

pub fn tag(raw: &str) -> Result<String> {
    let image = reference(raw).with_context(|| format!("invalid tag {raw}"))?;
    ensure!(image.digest().is_none(), "cannot tag with a digest");
    Ok(image.whole())
}

pub fn local_name(raw: &str) -> Result<String> {
    if crate::store::hex_digest(raw).is_ok() {
        Ok(raw.to_owned())
    } else {
        tag(raw)
    }
}

#[derive(Deserialize, Serialize)]
struct Base {
    #[serde(default)]
    platform: Option<Platform>,
    config: Descriptor,
    layers: Vec<Descriptor>,
    digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    index_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    docker_id: Option<String>,
}

pub fn fetch(
    store: &Store,
    registry: &Registry,
    image: &Reference,
    desc: &Descriptor,
) -> Result<()> {
    if !store.has(desc)? {
        let d: OciDescriptor = serde_json::from_value(serde_json::to_value(desc)?)?;
        registry.retry(|| {
            let mut writer = store.temp()?;
            registry.client.pull_blob(image, &d, &mut writer)?;
            store.finish(writer, &desc.media_type, Some(desc))?;
            Ok(())
        })?;
    }
    Ok(())
}

/// Like `fetch`, and also hand the bytes to `share` as they arrive. A closed
/// receiver never interrupts the download. A retry starts the blob again, so
/// it closes the stream: the reader sees a short blob and rejects it.
#[cfg(target_os = "linux")]
pub(crate) fn fetch_shared(
    store: &Store,
    registry: &Registry,
    image: &Reference,
    desc: &Descriptor,
    mut share: Option<std::sync::mpsc::SyncSender<Vec<u8>>>,
) -> Result<()> {
    struct Tee {
        blob: crate::store::BlobWriter,
        share: Option<std::sync::mpsc::SyncSender<Vec<u8>>>,
        left: u64,
    }
    impl std::io::Write for Tee {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.left = self
                .left
                .checked_sub(data.len() as u64)
                .ok_or_else(|| std::io::Error::other("layer exceeds declared size"))?;
            self.blob.write_all(data)?;
            if self
                .share
                .as_ref()
                .is_some_and(|s| s.send(data.to_vec()).is_err())
            {
                self.share = None;
            }
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.blob.flush()
        }
    }
    let d: OciDescriptor = serde_json::from_value(serde_json::to_value(desc)?)?;
    registry.retry(|| {
        let mut tee = Tee {
            blob: store.temp()?,
            share: share.take(),
            left: desc.size,
        };
        registry.client.pull_blob(image, &d, &mut tee)?;
        store.finish(tee.blob, &desc.media_type, Some(desc))?;
        Ok(())
    })
}

pub(crate) fn record_source(store: &Store, reference: &Reference, desc: &Descriptor) -> Result<()> {
    let dir = store.root.join("sources").join(hash(reference.registry()));
    fs::create_dir_all(&dir)?;
    atomic(
        &dir.join(crate::store::hex_digest(&desc.digest)?),
        reference.repository().as_bytes(),
    )
}

// The manifest owns the order. Download and extract each missing layer in
// parallel through independent streams to the same worker namespace.
fn transfer(
    store: &Store,
    layers: &[Descriptor],
    fetch: impl Fn(usize, bool, &mut Option<Transfer>) -> Result<()> + Sync,
    unpack: Option<&crate::runtime::Executor>,
) -> Result<()> {
    let mut seen = HashMap::new();
    let mut jobs = Vec::new();
    for (i, layer) in layers.iter().enumerate() {
        if let Some(previous) = seen.insert(&layer.digest, layer) {
            ensure!(
                previous == layer,
                "conflicting descriptors for {}",
                layer.digest
            );
        } else {
            let present = store.has(layer)?;
            if present
                && unpack.is_none_or(|_| {
                    layer
                        .snapshot_id()
                        .is_ok_and(|id| store.root.join("snapshots").join(id).is_dir())
                })
            {
                continue;
            }
            jobs.push((i, !present));
        }
    }
    let count = jobs.len().min(4);
    if count == 0 {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    let streams = match unpack {
        Some(executor) => executor.transfers(store, count, false)?,
        None => Vec::new(),
    };
    #[cfg(not(target_os = "linux"))]
    let streams = Vec::<Transfer>::new();
    let pending = Mutex::new(jobs.into_iter());
    let mut streams = streams.into_iter();
    let workers = (0..count).map(|_| streams.next());
    crate::parallel::try_for_each(workers, count, |mut stream| {
        loop {
            let Some((i, missing)) = pending.lock().unwrap().next() else {
                return Ok(());
            };
            fetch(i, missing, &mut stream)
                .with_context(|| format!("fetching {}", layers[i].digest))
                .inspect_err(|_| *pending.lock().unwrap() = Vec::new().into_iter())?;
        }
    })
}

pub fn manifest(registry: &Registry, reference: &Reference) -> Result<(Value, String)> {
    let (body, digest) = registry.retry(|| {
        Ok(registry.client.pull_manifest_raw(
            reference,
            &registry.auth,
            &[MANIFEST, INDEX, DOCKER_MANIFEST, DOCKER_LIST],
        )?)
    })?;
    ensure!(
        crate::store::hex_digest(&digest)? == hash(&body)
            && reference.digest().is_none_or(|d| d == digest),
        "unexpected manifest digest"
    );
    let manifest: Value = serde_json::from_slice(&body)?;
    ensure!(
        manifest["schemaVersion"] == 2,
        "expected OCI schema version 2"
    );
    Ok((manifest, digest))
}

/// A descriptor may point at another index, or omit its platform entirely.
/// Resolve only possible matches, fetching configs at the leaves if needed.
/// The callback returns true once it has everything it needs.
pub fn walk(
    registry: &Registry,
    reference: &Reference,
    root: (Value, String),
    requested: Option<&Platform>,
    mut visit: impl FnMut(&Value, &str, Option<&Platform>) -> Result<bool>,
) -> Result<()> {
    let mut pending = Vec::new();
    let mut seen = HashSet::new();
    let ((mut body, mut digest), mut declared, mut depth) = (root, None, 0);
    loop {
        if let Some(entries) = body["manifests"].as_array() {
            ensure!(depth < 16, "OCI index nested too deeply");
            for entry in entries.iter().rev() {
                let child: Descriptor = serde_json::from_value(entry.clone())?;
                if child.is_attestation() {
                    continue;
                }
                let candidate = match child.platform()? {
                    Some(p) => Some(p.inherit(declared.as_ref())?),
                    None => declared.clone(),
                };
                if let (Some(expected), Some(p)) = (requested, &candidate)
                    && !expected.could_match(p)
                {
                    continue;
                }
                crate::store::hex_digest(&child.digest)?;
                if seen.insert(child.digest.clone()) {
                    ensure!(seen.len() <= 1024, "too many nested OCI manifests");
                    pending.push((child.digest, candidate, depth + 1));
                }
            }
        } else if visit(&body, &digest, declared.as_ref())? {
            break;
        }
        let Some((id, p, next_depth)) = pending.pop() else {
            break;
        };
        declared = p;
        depth = next_depth;
        (body, digest) = manifest(registry, &reference.clone_with_digest(id))?;
    }
    Ok(())
}

/// Unpack base layers while they download.
#[derive(Clone, Copy)]
pub struct Prefetch<'a> {
    pub executor: &'a crate::runtime::Executor,
    /// Pod mode only: this base takes the job root first.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub first: bool,
}

fn download(
    store: &Store,
    reference: &Reference,
    platform: &Platform,
    prefetch: Option<Prefetch<'_>>,
    path: &std::path::Path,
) -> Result<Image> {
    let unpack = prefetch.map(|p| p.executor);
    let registry = Arc::new(Registry::open(reference)?);
    let root = manifest(&registry, reference)?;
    let index = root.0["manifests"].is_array().then(|| root.1.clone());
    let mut selected = None;
    walk(
        &registry,
        reference,
        root,
        Some(platform),
        |body, digest, declared| {
            let config: Descriptor = serde_json::from_value(body["config"].clone())?;
            fetch(store, &registry, reference, &config)?;
            let mut image = Image {
                config: serde_json::from_slice(&store.read(&config)?)?,
                layers: serde_json::from_value(body["layers"].clone())?,
                source_layers: 0,
                evidence: crate::attest::Evidence::source(digest),
                docker_layers: 0,
            };
            let actual = Platform::from_config(&image.config, declared)?;
            if !platform.matches(&actual) {
                return Ok(false);
            }
            actual.apply(&mut image.config);
            image.validate(platform)?;
            let item = Base {
                config,
                layers: image.layers.clone(),
                digest: digest.to_owned(),
                index_digest: index.clone(),
                docker_id: None,
                platform: Some(actual),
            };
            selected = Some((item, image));
            Ok(true)
        },
    )?;
    let (item, image) = selected.with_context(|| format!("no manifest for {platform}"))?;
    if store.lazy_push
        && unpack.is_none()
        && !image.windows()
        && image.config["config"]["OnBuild"]
            .as_array()
            .is_none_or(Vec::is_empty)
    {
        for d in &image.layers {
            store.remote(d, reference);
        }
    } else {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        let unpack = if crate::runtime::use_pod() {
            if let Some(p) = prefetch {
                store.adopt(reference, registry.clone());
                for d in &image.layers {
                    store.remote(d, reference);
                }
                // Whatever this leaves out is downloaded below, which also
                // reports the errors and lets the next mirror take over.
                crate::rootfs::pod::prefetch(store, &image, p.first);
            }
            None
        } else {
            unpack
        };
        let fallback_unpack = AtomicBool::new(false);
        transfer(
            store,
            &image.layers,
            |i, missing, stream| {
                let layer = &image.layers[i];
                if let Some(s) = stream.as_mut() {
                    let d: OciDescriptor = serde_json::from_value(serde_json::to_value(layer)?)?;
                    match s.fetch(store, layer, missing, |out| {
                        registry.client.pull_blob(reference, &d, out)?;
                        Ok(())
                    }) {
                        Ok(()) => return Ok(()),
                        Err(e) if registry_config::is_transient(&e) => {
                            // A transient mid-stream error leaves the stream desynchronized.
                            // Drop it and finish via the standard retrying download path.
                            *stream = None;
                            fallback_unpack.store(true, Ordering::Relaxed);
                        }
                        Err(e) => return Err(e),
                    }
                }
                fetch(store, &registry, reference, layer)
            },
            unpack,
        )?;
        #[cfg(target_os = "linux")]
        if fallback_unpack.load(Ordering::Relaxed)
            && let Some(executor) = unpack
        {
            executor.unpack(store, &image)?;
        }
    }
    for d in std::iter::once(&item.config).chain(&item.layers) {
        record_source(store, reference, d)?;
    }
    atomic(path, &serde_json::to_vec(&item)?)?;
    Ok(image)
}

fn local(store: &Store, name: &str, platform: &Platform) -> Result<Option<Image>> {
    let Some(bundle) = store.local(name)? else {
        return Ok(None);
    };
    bundle
        .select(store, platform)?
        .map(|member| member.image(store))
        .transpose()
}

enum DockerBase {
    Missing,
    Confirmed,
    Imported(Box<Base>),
}

// The Docker shim can see locally built bases that have never been pushed.
// Native flashbake build and flashbake pull never consult a Docker socket.
fn from_docker(
    store: &Store,
    reference: &Reference,
    platform: &Platform,
    cached: Option<&Base>,
    prefetch: Option<&crate::runtime::Executor>,
) -> Result<DockerBase> {
    let _elapsed = crate::timing::start("Docker base lookup");
    let Ok(engine) = crate::docker::Engine::open() else {
        return Ok(DockerBase::Missing);
    };
    let name = reference.whole();
    let Some(id) = engine.inspect(&name)? else {
        return Ok(DockerBase::Missing);
    };
    // A config ID only pins uncompressed diff IDs. A manifest or index ID
    // also pins the compressed layer descriptors needed by the importer.
    if cached.is_some_and(|b| b.config.digest == id) {
        return Ok(DockerBase::Missing);
    }
    if cached.is_some_and(|b| {
        b.docker_id.as_ref() == Some(&id) || b.index_digest.as_ref() == Some(&id) || b.digest == id
    }) {
        return Ok(DockerBase::Confirmed);
    }
    let Some(built) = engine.base(store, &name, platform, prefetch)? else {
        return Ok(DockerBase::Missing);
    };
    Ok(DockerBase::Imported(Box::new(Base {
        platform: Some(platform.clone()),
        config: built.config,
        layers: built.layers,
        digest: built.manifest.digest,
        index_digest: None,
        docker_id: Some(id),
    })))
}

pub fn base(
    store: &Store,
    name: &str,
    platform: &Platform,
    pull: bool,
    offline: bool,
    docker_source: bool,
    prefetch: Option<Prefetch<'_>>,
) -> Result<Image> {
    if name == "scratch" {
        return Ok(Image::empty(platform));
    }
    if !pull && crate::store::hex_digest(name).is_ok() {
        let image = local(store, name, platform)?.context("unknown local image ID")?;
        image.validate(platform)?;
        return Ok(image);
    }
    let reference = reference(name).with_context(|| format!("invalid image {name}"))?;
    let local_base = if !pull && let Some(image) = local(store, &reference.whole(), platform)? {
        image.validate(platform)?;
        if !docker_source {
            return Ok(image);
        }
        let built = image.commit(store)?;
        Some(Base {
            platform: Some(platform.clone()),
            config: built.config,
            layers: built.layers,
            digest: built.manifest.digest,
            docker_id: None,
            index_digest: None,
        })
    } else {
        None
    };
    let path = store
        .root
        .join("bases")
        .join(key((reference.whole(), platform.cache_key()))?);
    let cached = if local_base.is_some() {
        local_base
    } else if !pull && path.try_exists()? {
        let item: Base = serde_json::from_slice(&fs::read(&path)?)?;
        let valid = std::iter::once(&item.config)
            .chain(&item.layers)
            .all(|d| store.has(d).unwrap_or(false));
        valid.then_some(item)
    } else {
        None
    };
    let docker = if docker_source && !pull {
        from_docker(
            store,
            &reference,
            platform,
            cached.as_ref(),
            prefetch.map(|p| p.executor),
        )?
    } else {
        DockerBase::Missing
    };
    let (item, new, confirmed) = if let DockerBase::Imported(item) = docker {
        let confirmed = item.docker_id.as_ref() != Some(&item.config.digest);
        (*item, true, confirmed)
    } else if let Some(item) = cached {
        (item, false, matches!(docker, DockerBase::Confirmed))
    } else {
        ensure!(
            !offline,
            "base image {name} is missing from the offline cache for {platform}"
        );
        let mut failure = None;
        for source in registry_config::sources(&reference)? {
            match download(store, &source, platform, prefetch, &path) {
                Ok(image) => return Ok(image),
                Err(err) => failure = Some(err),
            }
        }
        return Err(failure.context("no registry source")?)
            .with_context(|| format!("pulling {name} for {platform}"));
    };
    let mut image = Image {
        config: serde_json::from_slice(&store.read(&item.config)?)?,
        layers: item.layers.clone(),
        source_layers: 0,
        evidence: crate::attest::Evidence::source(&item.digest),
        docker_layers: if confirmed { item.layers.len() } else { 0 },
    };
    Platform::from_config(&image.config, item.platform.as_ref())?.apply(&mut image.config);
    image.validate(platform)?;
    if new {
        atomic(&path, &serde_json::to_vec(&item)?)?;
    }
    Ok(image)
}

/// Concurrent blob transfers per push. Most blobs of a build are small, so a
/// push is dominated by round-trip latency rather than bandwidth.
const PUSH_STREAMS: usize = 8;

/// One push session per registry repository for the whole process. The
/// cache export and the image push often target the same repository: they
/// share one authenticated client, and each blob is confirmed present (by a
/// HEAD, a mount or an upload) at most once, even while both run at once.
struct Session {
    registry: Registry,
    blobs: Confirmed,
}

impl Session {
    fn open(image: &Reference) -> Result<Arc<Self>> {
        type Slot = Arc<Mutex<Option<Arc<Session>>>>;
        static SESSIONS: Mutex<BTreeMap<(String, String), Slot>> = Mutex::new(BTreeMap::new());
        let key = (image.registry().to_owned(), image.repository().to_owned());
        let slot = SESSIONS.lock().unwrap().entry(key).or_default().clone();
        // Hold only this repository's slot while authenticating.
        let mut slot = slot.lock().unwrap();
        if let Some(session) = &*slot {
            return Ok(session.clone());
        }
        let registry = Registry::open(image)?;
        registry.retry(|| {
            Ok(registry
                .client
                .auth(image, &registry.auth, RegistryOperation::Push)?)
        })?;
        let session = Arc::new(Self {
            registry,
            blobs: Confirmed::default(),
        });
        *slot = Some(session.clone());
        Ok(session)
    }
}

/// Digests known to be present in one repository.
#[derive(Default)]
struct Confirmed(Mutex<HashMap<String, Arc<Mutex<bool>>>>);

impl Confirmed {
    /// Run `confirm` unless the blob is already known to be present. A
    /// concurrent caller for the same digest waits for the first one; a
    /// failure leaves the blob unconfirmed for the next attempt. Returns
    /// whether `confirm` ran and succeeded.
    fn ensure(&self, digest: &str, confirm: impl FnOnce() -> Result<()>) -> Result<bool> {
        let flag = self
            .0
            .lock()
            .unwrap()
            .entry(digest.to_owned())
            .or_default()
            .clone();
        let mut present = flag.lock().unwrap_or_else(|e| e.into_inner());
        if *present {
            return Ok(false);
        }
        confirm()?;
        *present = true;
        Ok(true)
    }
}

pub fn push(store: &Store, name: &str, bundle: &Bundle, by_digest: bool) -> Result<()> {
    ensure!(!crate::cli::offline(), "cannot push in offline mode");
    let image = reference(name)?;
    let session = Session::open(&image)?;
    let registry = &session.registry;
    let client = &registry.client;
    let mut seen = HashSet::new();
    let mut blobs = Vec::new();
    for manifest in &bundle.manifests {
        for d in std::iter::once(&manifest.config).chain(&manifest.layers) {
            if seen.insert(d.digest.clone()) {
                blobs.push(d);
            }
        }
    }
    blobs.sort_by_key(|d| std::cmp::Reverse(d.size));
    crate::parallel::try_for_each(blobs.into_iter(), PUSH_STREAMS, |d| {
        session.blobs.ensure(&d.digest, || {
            if registry.retry(|| Ok(client.blob_exists(&image, &d.digest)?))? {
                return Ok(());
            }
            let origin = store
                .root
                .join("sources")
                .join(hash(image.registry()))
                .join(crate::store::hex_digest(&d.digest)?);
            let mounted = fs::read_to_string(origin)
                .ok()
                .filter(|repo| repo != image.repository())
                .is_some_and(|repo| {
                    let source =
                        Reference::with_digest(image.registry().into(), repo, d.digest.clone());
                    client.mount_blob(&image, &source, &d.digest).is_ok()
                });
            if !mounted {
                registry.retry(|| {
                    client.push_blob_from_read(
                        &image,
                        fs::File::open(store.path(d)?)?,
                        &d.digest,
                        Some(d.size),
                    )?;
                    Ok(())
                })?;
            }
            Ok(())
        })?;
        record_source(store, &image, d)?;
        if !store.has(d)? {
            store.remote(d, &image);
        }
        Ok(())
    })?;
    for d in bundle
        .manifests
        .iter()
        .map(|m| &m.manifest)
        .chain(&bundle.indexes)
    {
        if !seen.insert(d.digest.clone()) {
            continue;
        }
        let target = if !by_digest && d.digest == bundle.root.digest {
            image.clone()
        } else {
            image.clone_with_digest(d.digest.clone())
        };
        registry.retry(|| {
            client.push_manifest_raw(&target, store.read(d)?, d.media_type.parse()?)?;
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn concurrent_pushes_confirm_each_blob_once() {
        let confirmed = Confirmed::default();
        let calls = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for digest in ["sha256:a", "sha256:b"] {
                        confirmed
                            .ensure(digest, || {
                                calls.fetch_add(1, Ordering::SeqCst);
                                // Overlap with the other pushers.
                                std::thread::sleep(std::time::Duration::from_millis(20));
                                Ok(())
                            })
                            .unwrap();
                    }
                });
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(!confirmed.ensure("sha256:a", || unreachable!()).unwrap());
    }

    #[test]
    fn a_failed_confirmation_is_retried() {
        let confirmed = Confirmed::default();
        assert!(
            confirmed
                .ensure("sha256:a", || anyhow::bail!("upload failed"))
                .is_err()
        );
        assert!(confirmed.ensure("sha256:a", || Ok(())).unwrap());
        assert!(!confirmed.ensure("sha256:a", || Ok(())).unwrap());
    }
}

#[cfg(test)]
mod registry_tests;
