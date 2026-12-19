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
    fn import(&self, items: Map) {
        self.imports.lock().unwrap().extend(items);
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    layer: usize,
    diff_id: String,
}
type Records = BTreeMap<String, Record>;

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
                read_records(store, &body, &fetch)
            }
            Destination::Registry(name) => {
                if let Some(group) = store.local(name)? {
                    let mut items = Map::new();
                    for image in group.images() {
                        let body: Value = serde_json::from_slice(&store.read(&image.manifest)?)?;
                        items.extend(read_records(store, &body, &|d| {
                            ensure!(store.has(d)?, "missing inline cache layer");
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
            records.insert(
                id.clone(),
                Record {
                    layer: n,
                    diff_id: layer.diff_id.clone(),
                },
            );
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
        items.extend(read_records(store, body, &fetch)?);
        Ok(false)
    })?;
    Ok(items)
}

fn read_records(
    store: &Store,
    body: &Value,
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
        if let std::collections::btree_map::Entry::Vacant(slot) = digests.entry(record.layer) {
            fetch(d)?;
            let mut writer = DigestWriter::new(io::sink());
            io::copy(&mut store.reader(d)?, &mut writer)?;
            slot.insert(writer.digest());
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
                        records.insert(
                            id.clone(),
                            Record {
                                layer: index,
                                diff_id: layer.diff_id.clone(),
                            },
                        );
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
        records.retain(|_, r| {
            r["layer"]
                .as_u64()
                .is_some_and(|idx| image.config["rootfs"]["diff_ids"][idx as usize] == r["diff_id"])
        });
        image.config[INLINE] = Value::Object(records);
    }
}
