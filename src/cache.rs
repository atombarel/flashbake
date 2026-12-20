//! Flashbake step keys use a versioned cache configuration. Its transport
//! is OCI, but keys are specific to this solver, not BuildKit LLB records.
mod objects;
use crate::{
    bundle::Bundle,
    cli::{self, Build},
    registry, registry_config,
    store::{self, Committed, Descriptor, DigestWriter, Image, Layer, Store, hex_digest},
};
use anyhow::{Context, Result, bail, ensure};
use objects::Objects;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read},
    sync::{Arc, Mutex},
};

const CONFIG: &str = "application/vnd.flashbake.cacheconfig.v1+json";
const INLINE: &str = "io.flashbake.cache.v1";
const MAX_METADATA: u64 = 32 * 1024 * 1024;
type Map = BTreeMap<String, Layer>;
type Options = BTreeMap<String, String>;

/// Scope exports to real instructions reached in this solve. Imported entries
/// stay ephemeral until a matching step actually consumes one.
#[derive(Clone, Default)]
pub struct Steps {
    pub(crate) catalogs: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    imports: Arc<Mutex<Map>>,
    used: Arc<Mutex<Map>>,
}
impl Steps {
    pub fn used(&self, id: &str, layer: &Layer) {
        self.used.lock().unwrap().insert(id.into(), layer.clone());
    }
    pub fn lookup(&self, id: &str) -> Option<Layer> {
        self.imports.lock().unwrap().get(id).cloned()
    }
    /// Whether a registry or layout cache supplied any step record.
    pub fn imported(&self) -> bool {
        !self.imports.lock().unwrap().is_empty()
    }
    fn import(&self, items: Map) {
        self.imports.lock().unwrap().extend(items);
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    layer: usize,
    diff_id: String,
    // Bind both digests to the step. Older records still take the
    // download-and-verify path. A registry cache must be trusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<String>,
}
impl Record {
    fn new(index: usize, id: &str, layer: &Layer) -> Result<Self> {
        Ok(Self {
            layer: index,
            diff_id: layer.diff_id.clone(),
            binding: Some(Self::binding(id, &layer.blob, &layer.diff_id)?),
        })
    }
    fn binding(id: &str, d: &Descriptor, diff: &str) -> Result<String> {
        store::key(("cache-layer-v1", id, &d.digest, d.size, diff))
    }
}
type Records = BTreeMap<String, Record>;

// A trusted cache can carry the same per-layer metadata used by Catalog
// locally. This is a separate blob, never an image layer or an inline record.
const CATALOG: &str = "application/vnd.flashbake.catalog.v1+msgpack+gzip";
const INDEX_LIMIT: u64 = 64 << 20;
type Catalogs = BTreeMap<String, Vec<u8>>;

// Final layers come first, so a size limit drops intermediate stages before
// the layers a downstream COPY over the exported image needs.
fn export_catalog<'a>(
    store: &Store,
    layers: impl IntoIterator<Item = &'a Descriptor>,
) -> Result<Option<Descriptor>> {
    use std::io::Write;
    let imported = store.steps.catalogs.lock().unwrap();
    let mut indexes = Catalogs::new();
    let mut remaining = INDEX_LIMIT as usize;
    for d in layers {
        let id = d.snapshot_id()?;
        if indexes.contains_key(&id) {
            continue;
        }
        let path = crate::rootfs::index_path(store, d)?;
        let bytes = std::fs::metadata(&path)
            .ok()
            .filter(|m| m.len() <= remaining as u64)
            .and_then(|_| std::fs::read(path).ok())
            .or_else(|| imported.get(&id).cloned());
        if let Some(data) = bytes
            && data.len() <= remaining
        {
            remaining -= data.len();
            indexes.insert(id, data);
        }
    }
    drop(imported);
    if indexes.is_empty() {
        return Ok(None);
    }
    let raw = rmp_serde::to_vec(&indexes)?;
    if raw.len() > INDEX_LIMIT as usize {
        return Ok(None);
    }
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(&raw)?;
    Ok(Some(store.put(CATALOG, &gzip.finish()?)?))
}

fn import_catalog(
    store: &Store,
    d: &Descriptor,
    fetch: &impl Fn(&Descriptor) -> Result<()>,
) -> Result<()> {
    ensure!(d.size <= MAX_METADATA, "oversized catalog");
    fetch(d)?;
    let data = store.read(d)?;
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(data.as_slice())
        .take(INDEX_LIMIT + 1)
        .read_to_end(&mut raw)?;
    ensure!(raw.len() <= INDEX_LIMIT as usize, "oversized catalog");
    let indexes: Catalogs = rmp_serde::from_slice(&raw)?;
    store.steps.catalogs.lock().unwrap().extend(indexes);
    Ok(())
}

enum Destination {
    Inline,
    Registry(String),
    Layout(Box<Objects>),
}
struct Endpoint {
    dest: Destination,
    max: bool,
    ignore: bool,
}

impl Endpoint {
    fn parse(raw: &str, export: bool) -> Result<Self> {
        let mut opts = Options::new();
        if !raw.contains('=') {
            opts.insert("ref".into(), raw.into());
        } else {
            for field in cli::options(raw)? {
                let (k, v) = field
                    .split_once('=')
                    .context("cache option requires key=value")?;
                ensure!(
                    opts.insert(k.into(), v.into()).is_none(),
                    "duplicate cache option {k}"
                );
            }
        }
        let max = match opts.remove("mode").as_deref().unwrap_or("min") {
            "min" => false,
            "max" => true,
            _ => bail!("cache mode must be min or max"),
        };
        let ignore = opts
            .remove("ignore-error")
            .map(|v| v.parse())
            .transpose()?
            .unwrap_or(false);
        let kind = opts.remove("type").unwrap_or_else(|| "registry".into());
        let dest = match kind.as_str() {
            "inline" if export => {
                ensure!(!max, "inline cache supports only mode=min");
                Destination::Inline
            }
            "registry" | "inline" => {
                let name = opts.remove("ref").context("cache reference requires ref")?;
                Destination::Registry(if export {
                    registry::tag(&name)?
                } else {
                    registry::local_name(&name)?
                })
            }
            "local" | "s3" | "gha" => {
                Destination::Layout(Box::new(Objects::new(&kind, &mut opts, export)?))
            }
            _ => bail!("unsupported cache type {kind}"),
        };
        if let Some(k) = opts.keys().next() {
            bail!("unsupported {kind} cache option {k}");
        }
        Ok(Self { dest, max, ignore })
    }

    fn import(&self, store: &Store) -> Result<Map> {
        match &self.dest {
            Destination::Inline => unreachable!(),
            Destination::Layout(objects) => {
                let Some(index) = objects.get("index.json")? else {
                    return Ok(Map::new());
                };
                let body: Value = serde_json::from_reader(index.take(MAX_METADATA))?;
                let desc: Descriptor = serde_json::from_value(body["manifests"][0].clone())
                    .context("invalid cache index")?;
                let fetch = |d: &Descriptor| -> Result<()> {
                    let path = d.path()?;
                    if !store.has(d)? {
                        let mut input = objects
                            .get(path.to_str().context("invalid cache blob path")?)?
                            .with_context(|| format!("missing cache blob {}", d.digest))?;
                        let mut writer = store.temp()?;
                        io::copy(
                            &mut input.by_ref().take(d.size.saturating_add(1)),
                            &mut writer,
                        )?;
                        store.finish(writer, &d.media_type, Some(d))?;
                    }
                    Ok(())
                };
                ensure!(desc.size <= MAX_METADATA, "oversized cache manifest");
                fetch(&desc)?;
                let body: Value = serde_json::from_slice(&store.read(&desc)?)?;
                read_records(store, &body, None, false, &fetch)
            }
            Destination::Registry(name) => {
                if let Some(group) = store.local(name)? {
                    let mut items = Map::new();
                    for image in group.images() {
                        let body: Value = serde_json::from_slice(&store.read(&image.manifest)?)?;
                        items.extend(read_records(store, &body, None, false, &|d| {
                            ensure!(store.path(d)?.is_file(), "missing inline cache layer");
                            Ok(())
                        })?);
                    }
                    if !items.is_empty() || cli::offline() {
                        return Ok(items);
                    }
                }
                ensure!(
                    !cli::offline(),
                    "cannot fetch registry cache in offline mode"
                );
                let reference = registry::reference(name)?;
                let mut last = None;
                for source in registry_config::sources(&reference)? {
                    match from_registry(store, &source) {
                        Ok(items) => return Ok(items),
                        Err(error) => last = Some(error),
                    }
                }
                Err(last.context("no registry cache source")?)
            }
        }
    }

    fn export(&self, store: &Store, images: &[Image], steps: &Map) -> Result<()> {
        let output: BTreeSet<_> = images
            .iter()
            .flat_map(|i| i.layers.iter().map(|d| &d.digest))
            .collect();
        let mut layers = Vec::new();
        let mut offsets = BTreeMap::new();
        let mut records = Records::new();
        for (id, layer) in steps {
            if !self.max && !output.contains(&layer.blob.digest) {
                continue;
            }
            let n = *offsets.entry(&layer.blob.digest).or_insert_with(|| {
                layers.push(layer.blob.clone());
                layers.len() - 1
            });
            records.insert(id.clone(), Record::new(n, id, layer)?);
        }
        // Path metadata lets the next solve resolve COPY over cached layers,
        // including RUN output, without downloading or decompressing them.
        if matches!(self.dest, Destination::Registry(_))
            && let Some(index) = export_catalog(
                store,
                images
                    .iter()
                    .flat_map(|image| &image.layers)
                    .chain(layers.iter()),
            )?
        {
            layers.push(index);
        }
        let config = store.put(CONFIG, &serde_json::to_vec(&records)?)?;
        let body =
            json!({"schemaVersion":2,"mediaType":store::MANIFEST,"config":config,"layers":layers});
        let manifest = store.put(store::MANIFEST, &serde_json::to_vec(&body)?)?;
        let bundle = Bundle::single(Committed {
            manifest,
            config,
            layers,
        });
        match &self.dest {
            Destination::Registry(name) => registry::push(store, name, &bundle, false),
            Destination::Inline => unreachable!(),
            Destination::Layout(objects) => {
                // Publish the mutable pointer last, so concurrent readers see a
                // complete old or new generation, including on object stores.
                store.materialize(bundle.blobs())?;
                for d in bundle.blobs() {
                    let path = d.path()?;
                    objects.put(path.to_str().unwrap(), &store.path(d)?)?;
                }
                objects.metadata("oci-layout", store::LAYOUT)?;
                let index = crate::bundle::layout(vec![json!(bundle.root)])?;
                objects.metadata("index.json", &index)
            }
        }
    }
}

fn from_registry(store: &Store, reference: &oci_client::Reference) -> Result<Map> {
    let registry = registry_config::Registry::open(reference)?;
    let root = match registry::manifest(&registry, reference) {
        Ok(root) => root,
        Err(e) if registry_config::missing(&e) => return Ok(Map::new()),
        Err(e) => return Err(e),
    };
    let fetch = |d: &Descriptor| registry::fetch(store, &registry, reference, d);
    let mut items = Map::new();
    registry::walk(&registry, reference, root, None, |body, _, _| {
        items.extend(read_records(
            store,
            body,
            store.lazy_push.then_some(reference),
            true,
            &fetch,
        )?);
        Ok(false)
    })?;
    Ok(items)
}

/// `remote` keeps bound layers in the registry until a consumer needs them.
/// `catalog` imports the trusted path metadata of a registry cache.
fn read_records(
    store: &Store,
    body: &Value,
    remote: Option<&oci_client::Reference>,
    catalog: bool,
    fetch: &impl Fn(&Descriptor) -> Result<()>,
) -> Result<Map> {
    ensure!(body["schemaVersion"] == 2, "invalid cache manifest version");
    let config: Descriptor = serde_json::from_value(body["config"].clone())?;
    ensure!(config.size <= MAX_METADATA, "oversized cache metadata");
    fetch(&config)?;
    let value: Value = serde_json::from_slice(&store.read(&config)?)?;
    let records: Records = if config.media_type == CONFIG {
        serde_json::from_value(value)?
    } else if let Some(inline) = value.get(INLINE) {
        serde_json::from_value(inline.clone())?
    } else {
        return Ok(Map::new());
    };
    let layers: Vec<Descriptor> = serde_json::from_value(body["layers"].clone())?;
    if catalog
        && config.media_type == CONFIG
        && std::env::var("FLASHBAKE_COPY_STRICT").as_deref() != Ok("1")
        && let Some(d) = layers.iter().find(|d| d.media_type == CATALOG)
    {
        // Missing, old or corrupt optional metadata just costs a layer scan.
        let _ = import_catalog(store, d, fetch);
    }
    let mut digests = BTreeMap::new();
    let mut items = Map::new();
    for (id, record) in records {
        ensure!(
            id.len() == 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "invalid cache step ID"
        );
        let d = layers
            .get(record.layer)
            .context("invalid cache layer index")?;
        hex_digest(&d.digest)?;
        hex_digest(&record.diff_id)?;
        if remote.is_some() && record.binding.is_some() {
            ensure!(
                record.binding.as_ref() == Some(&Record::binding(&id, d, &record.diff_id)?),
                "invalid registry cache binding"
            );
        }
        if let std::collections::btree_map::Entry::Vacant(slot) = digests.entry(record.layer) {
            if let Some(source) = remote
                && record.binding.is_some()
            {
                registry::record_source(store, source, d)?;
                store.remote(d, source);
                slot.insert(record.diff_id.clone());
            } else {
                fetch(d)?;
                let mut writer = DigestWriter::new(io::sink());
                io::copy(&mut store.reader(d)?, &mut writer)?;
                slot.insert(writer.digest());
            }
        }
        ensure!(
            digests[&record.layer] == record.diff_id,
            "cache layer diff ID mismatch"
        );
        items.insert(
            id,
            Layer {
                blob: d.clone(),
                diff_id: record.diff_id,
            },
        );
    }
    Ok(items)
}

pub struct Plan {
    exports: Vec<Endpoint>,
    inline: bool,
}

impl Plan {
    pub fn prepare(store: &Store, opts: &Build) -> Result<Self> {
        let mut inline = opts
            .args()
            .get("BUILDKIT_INLINE_CACHE")
            .is_some_and(|s| matches!(s.as_str(), "1" | "true"));
        let mut exports = vec![];
        for spec in &opts.cache_to {
            let endpoint = Endpoint::parse(spec, true)?;
            if matches!(endpoint.dest, Destination::Inline) {
                inline = true;
            } else {
                exports.push(endpoint);
            }
        }
        for spec in &opts.cache_from {
            let endpoint = Endpoint::parse(spec, false)?;
            if opts.no_cache {
                continue;
            }
            match endpoint.import(store) {
                Ok(items) => {
                    opts.log(format_args!(
                        "[flashbake] imported {} cache records",
                        items.len()
                    ));
                    store.steps.import(items);
                }
                Err(e) if endpoint.ignore => {
                    opts.log(format_args!("[flashbake] cache import skipped ({e})"))
                }
                Err(e) => return Err(e.context("importing build cache")),
            }
        }
        Ok(Self { exports, inline })
    }
    pub fn publish(&self, store: &Store, images: &mut [Image], opts: &Build) -> Result<()> {
        // Never propagate an inherited cache configuration to modified images.
        for image in &mut *images {
            if let Some(map) = image.config.as_object_mut() {
                map.remove(INLINE);
            }
        }
        if self.exports.is_empty() && !self.inline {
            return Ok(());
        }
        let steps = store.steps.used.lock().unwrap().clone();
        for endpoint in &self.exports {
            if let Err(e) = endpoint.export(store, images, &steps) {
                if !endpoint.ignore {
                    return Err(e.context("exporting build cache"));
                }
                opts.log(format_args!("[flashbake] cache export skipped ({e})"));
            }
        }
        if self.inline {
            for image in images {
                let mut records = Records::new();
                for (id, layer) in &steps {
                    if let Some(index) = image
                        .layers
                        .iter()
                        .position(|d| d.digest == layer.blob.digest)
                    {
                        records.insert(id.clone(), Record::new(index, id, layer)?);
                    }
                }
                image.config[INLINE] = json!(records);
            }
        }
        Ok(())
    }
}

/// A timestamp rewrite or eStargz conversion changes the uncompressed diff ID.
/// An inline record for the original bytes would be unusable and misleading.
pub fn retain_inline(image: &mut Image) {
    if let Some(Value::Object(mut records)) = image.config.get_mut(INLINE).map(Value::take) {
        records.retain(|id, r| {
            if let Some(i) = r["layer"].as_u64()
                && let Some(d) = image.layers.get(i as usize)
                && let Some(diff) = r["diff_id"].as_str()
            {
                r["binding"] = json!(Record::binding(id, d, diff).ok());
            }
            r["layer"]
                .as_u64()
                .is_some_and(|idx| image.config["rootfs"]["diff_ids"][idx as usize] == r["diff_id"])
        });
        image.config[INLINE] = Value::Object(records);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        rootfs::Catalog,
        store::fixture::{Registry, gzip_layer},
    };
    use std::{path::Path, time::Duration};

    fn image(layers: &[(&Descriptor, &str)]) -> Image {
        let mut image = Image::empty(&"linux/amd64".parse().unwrap());
        for (d, diff) in layers {
            image.append(&Layer {
                blob: (*d).clone(),
                diff_id: (*diff).into(),
            });
        }
        image
    }

    fn catalog_bytes(layers: &[(Vec<u8>, &str)]) -> Vec<u8> {
        // Index the layers in a separate store, as a previous job would have.
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let mut indexes = Catalogs::new();
        for (data, diff) in layers {
            let d = store.put(&format!("{}+gzip", store::LAYER), data).unwrap();
            Catalog::load(&store, &image(&[(&d, diff)])).unwrap();
            let bytes = std::fs::read(crate::rootfs::index_path(&store, &d).unwrap()).unwrap();
            indexes.insert(d.snapshot_id().unwrap(), bytes);
        }
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gzip, &rmp_serde::to_vec(&indexes).unwrap()).unwrap();
        gzip.finish().unwrap()
    }

    struct Fixture {
        registry: Registry,
        base: (Descriptor, String),
        run: (Descriptor, String),
        ids: [String; 2],
        reference: String,
    }

    /// A registry cache with a base layer, a RUN layer, two bound records and
    /// a catalog for both layers, as exported by a previous push.
    fn fixture() -> Fixture {
        let registry = Registry::start(Duration::ZERO);
        let media = format!("{}+gzip", store::LAYER);
        let (base, base_diff) = gzip_layer(&[("etc/passwd", b"root:x:0:0::/:/bin/sh\n")]);
        let (run, run_diff) = gzip_layer(&[("usr/lib/dep.so", &[1; 1024])]);
        let catalog = catalog_bytes(&[(base.clone(), &base_diff), (run.clone(), &run_diff)]);
        let base_d = registry.blob(&media, &base);
        let run_d = registry.blob(&media, &run);
        let catalog_d = registry.blob(CATALOG, &catalog);
        let ids = ["1".repeat(64), "2".repeat(64)];
        let records: Records = [
            (
                ids[0].clone(),
                Record::new(
                    0,
                    &ids[0],
                    &Layer {
                        blob: base_d.clone(),
                        diff_id: base_diff.clone(),
                    },
                )
                .unwrap(),
            ),
            (
                ids[1].clone(),
                Record::new(
                    1,
                    &ids[1],
                    &Layer {
                        blob: run_d.clone(),
                        diff_id: run_diff.clone(),
                    },
                )
                .unwrap(),
            ),
        ]
        .into();
        let config = registry.blob(CONFIG, &serde_json::to_vec(&records).unwrap());
        registry.manifest(
            "cache",
            &json!({"schemaVersion":2,"mediaType":store::MANIFEST,"config":config,
                "layers":[base_d, run_d, catalog_d]}),
        );
        let reference = format!("{}/lazy/test:cache", registry.host);
        Fixture {
            registry,
            base: (base_d, base_diff),
            run: (run_d, run_diff),
            ids,
            reference,
        }
    }

    #[test]
    fn bound_registry_records_and_catalog_never_download_layers() {
        let f = fixture();
        let temp = tempfile::tempdir().unwrap();
        let mut store = Store::locked_in(temp.path(), false).unwrap();
        store.registry_push = true;
        store.lazy_push = true;
        let endpoint =
            Endpoint::parse(&format!("type=registry,ref={}", f.reference), false).unwrap();
        let items = endpoint.import(&store).unwrap();
        assert_eq!(items.len(), 2);
        store.steps.import(items);
        // Every RUN hit: records resolve without any layer bytes.
        for id in &f.ids {
            assert!(store.cached_step(id).unwrap().is_some());
        }
        assert!(store.cached_step(&"3".repeat(64)).unwrap().is_none());
        assert_eq!(f.registry.downloads_of(&f.base.0), 0);
        assert_eq!(f.registry.downloads_of(&f.run.0), 0);
        assert!(store.is_remote(&f.base.0) && store.is_remote(&f.run.0));
        // A COPY after the cached RUN resolves paths from the imported
        // catalog, independently of the lazy flag, and reads no layer.
        store.lazy_push = false;
        let cached = image(&[(&f.base.0, &f.base.1), (&f.run.0, &f.run.1)]);
        let catalog = Catalog::load(&store, &cached).unwrap();
        assert!(catalog.exists(Path::new("usr/lib/dep.so")));
        assert!(catalog.is_dir(Path::new("usr/lib")));
        assert_eq!(f.registry.downloads_of(&f.base.0), 0);
        assert_eq!(f.registry.downloads_of(&f.run.0), 0);
        // A RUN miss over that image fetches both layers exactly once.
        crate::runtime::materialize(&store, &cached, &[]).unwrap();
        assert_eq!(f.registry.downloads_of(&f.base.0), 1);
        assert_eq!(f.registry.downloads_of(&f.run.0), 1);
        assert_eq!(store.fetched(), 2);
    }

    #[test]
    fn a_cache_miss_does_not_download_invalidated_layers() {
        let f = fixture();
        let temp = tempfile::tempdir().unwrap();
        let mut store = Store::locked_in(temp.path(), false).unwrap();
        store.registry_push = true;
        store.lazy_push = true;
        let endpoint = Endpoint::parse(&f.reference, false).unwrap();
        store.steps.import(endpoint.import(&store).unwrap());
        // The base record hits, the dependency record is invalidated.
        assert!(store.cached_step(&f.ids[0]).unwrap().is_some());
        assert!(store.cached_step(&"4".repeat(64)).unwrap().is_none());
        // The new RUN materializes only its actual input, the base.
        let input = image(&[(&f.base.0, &f.base.1)]);
        crate::runtime::materialize(&store, &input, &[]).unwrap();
        assert_eq!(f.registry.downloads_of(&f.base.0), 1);
        assert_eq!(f.registry.downloads_of(&f.run.0), 0);
    }

    #[test]
    fn eager_import_verifies_layers_and_still_imports_the_catalog() {
        let f = fixture();
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let endpoint = Endpoint::parse(&f.reference, false).unwrap();
        assert_eq!(endpoint.import(&store).unwrap().len(), 2);
        assert_eq!(f.registry.downloads_of(&f.base.0), 1);
        assert_eq!(f.registry.downloads_of(&f.run.0), 1);
        let id = f.run.0.snapshot_id().unwrap();
        assert!(store.steps.catalogs.lock().unwrap().contains_key(&id));
    }

    #[test]
    fn exported_catalog_covers_final_and_intermediate_step_layers() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let media = format!("{}+gzip", store::LAYER);
        let (a, a_diff) = gzip_layer(&[("final", b"1")]);
        let (b, b_diff) = gzip_layer(&[("builder", b"2")]);
        let (c, _) = gzip_layer(&[("imported", b"3")]);
        let a = store.put(&media, &a).unwrap();
        let b = store.put(&media, &b).unwrap();
        let c = store.put(&media, &c).unwrap();
        // Local indexes for the final layer and an intermediate stage layer.
        Catalog::load(&store, &image(&[(&a, &a_diff)])).unwrap();
        Catalog::load(&store, &image(&[(&b, &b_diff)])).unwrap();
        // A catalog imported from the previous job for a layer never scanned.
        store
            .steps
            .catalogs
            .lock()
            .unwrap()
            .insert(c.snapshot_id().unwrap(), b"imported".to_vec());
        let images = [image(&[(&a, &a_diff)])];
        let d = export_catalog(
            &store,
            images.iter().flat_map(|i| &i.layers).chain([&b, &c, &a]),
        )
        .unwrap()
        .unwrap();
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(store.read(&d).unwrap().as_slice())
            .read_to_end(&mut raw)
            .unwrap();
        let exported: Catalogs = rmp_serde::from_slice(&raw).unwrap();
        let keys: BTreeSet<_> = exported.keys().cloned().collect();
        let expected: BTreeSet<_> = [&a, &b, &c]
            .iter()
            .map(|d| d.snapshot_id().unwrap())
            .collect();
        assert_eq!(keys, expected);
        assert_eq!(exported[&c.snapshot_id().unwrap()], b"imported");
    }
}
