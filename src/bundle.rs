//! An image reference can point to a manifest or to a tree of OCI indexes.
//! Keep raw documents intact so save, load and push preserve their digests.
use crate::{
    platform::Platform,
    store::{Committed, DOCKER_LIST, Descriptor, INDEX, Image, LAYOUT, Store, atomic, hash},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
};

pub const NAME: &str = "io.containerd.image.name";
pub const REF: &str = "org.opencontainers.image.ref.name";

#[derive(Clone)]
pub struct Bundle {
    pub root: Descriptor,
    pub manifests: Vec<Committed>,
    // Child indexes precede their parents for registry publication.
    pub indexes: Vec<Descriptor>,
}

pub struct Named {
    pub bundle: Bundle,
    pub names: Vec<String>,
}

impl Descriptor {
    pub fn platform(&self) -> Result<Option<Platform>> {
        self.extra
            .get("platform")
            .map(|v| serde_json::from_value(v.clone()))
            .transpose()
            .map_err(Into::into)
    }

    pub fn is_attestation(&self) -> bool {
        self.extra
            .get("platform")
            .is_some_and(|p| p["os"] == "unknown")
            || self
                .extra
                .get("annotations")
                .is_some_and(|a| a["vnd.docker.reference.type"] == "attestation-manifest")
    }

    pub fn named(&self, names: &[String]) -> Vec<Value> {
        if names.is_empty() {
            return vec![json!(self)];
        }
        names
            .iter()
            .map(|name| {
                let mut item = json!(self);
                item["annotations"][NAME] = json!(name);
                item["annotations"][REF] = json!(name);
                item
            })
            .collect()
    }
}

impl Committed {
    pub fn image(&self, store: &Store) -> Result<Image> {
        let mut config: Value = serde_json::from_slice(&store.read(&self.config)?)?;
        let platform = Platform::from_config(&config, self.manifest.platform()?.as_ref())?;
        platform.apply(&mut config);
        let image = Image {
            config,
            layers: self.layers.clone(),
            source_layers: 0,
            evidence: crate::attest::Evidence::source(&self.manifest.digest),
            docker_layers: 0,
        };
        image.validate(&platform)?;
        Ok(image)
    }
}

impl Bundle {
    pub fn single(image: Committed) -> Self {
        Self {
            root: image.manifest.clone(),
            manifests: vec![image],
            indexes: Vec::new(),
        }
    }

    pub fn combine(
        store: &Store,
        mut parts: Vec<Self>,
        docker: bool,
        annotations: &BTreeMap<String, String>,
        force_index: bool,
    ) -> Result<Self> {
        ensure!(!parts.is_empty(), "empty image index");
        if parts.len() == 1 && annotations.is_empty() && !force_index {
            return Ok(parts.pop().unwrap());
        }
        let media = if docker { DOCKER_LIST } else { INDEX };
        let mut manifests = vec![];
        let mut indexes = vec![];
        let mut entries = vec![];
        for mut part in parts {
            if part.indexes.is_empty()
                && !part.root.is_attestation()
                && part.root.platform()?.is_none()
            {
                let image = part.manifests[0].image(store)?;
                let platform = Platform::from_config(&image.config, None)?;
                part.root.extra.insert("platform".into(), json!(platform));
                part.manifests[0].manifest = part.root.clone();
            }
            entries.push(part.root);
            manifests.extend(part.manifests);
            indexes.extend(part.indexes);
        }
        let mut body = json!({"schemaVersion":2, "mediaType":media, "manifests":entries});
        if !annotations.is_empty() {
            body["annotations"] = json!(annotations);
        }
        let root = store.put(media, &serde_json::to_vec(&body)?)?;
        indexes.push(root.clone());
        Ok(Self {
            root,
            manifests,
            indexes,
        })
    }

    pub fn read(store: &Store, root: Descriptor) -> Result<Self> {
        fn visit(
            store: &Store,
            desc: Descriptor,
            graph: &mut Bundle,
            seen: &mut HashSet<String>,
            depth: usize,
        ) -> Result<()> {
            ensure!(depth <= 16, "OCI index nested too deeply");
            if !seen.insert(desc.digest.clone()) {
                return Ok(());
            }
            let body: Value = serde_json::from_slice(&store.read(&desc)?)?;
            ensure!(body["schemaVersion"] == 2, "expected OCI schema version 2");
            if let Some(entries) = body["manifests"].as_array() {
                let parent = desc.platform()?;
                for entry in entries {
                    let mut child: Descriptor = serde_json::from_value(entry.clone())?;
                    if let Some(p) = &parent
                        && !child.is_attestation()
                    {
                        let merged = match child.platform()? {
                            Some(platform) => platform.inherit(Some(p))?,
                            None => p.clone(),
                        };
                        child.extra.insert("platform".into(), json!(merged));
                    }
                    visit(store, child, graph, seen, depth + 1)?;
                }
                graph.indexes.push(desc);
            } else {
                let committed = Committed {
                    manifest: desc,
                    config: serde_json::from_value(body["config"].clone())?,
                    layers: serde_json::from_value(body["layers"].clone())?,
                };
                if !committed.manifest.is_attestation() {
                    committed.image(store)?;
                }
                graph.manifests.push(committed);
            }
            Ok(())
        }
        let mut graph = Self {
            root: root.clone(),
            manifests: vec![],
            indexes: vec![],
        };
        visit(store, root, &mut graph, &mut HashSet::new(), 0)?;
        Ok(graph)
    }

    pub fn blobs(&self) -> impl Iterator<Item = &Descriptor> {
        self.manifests
            .iter()
            .flat_map(Committed::blobs)
            .chain(&self.indexes)
    }

    pub fn images(&self) -> impl Iterator<Item = &Committed> {
        self.manifests
            .iter()
            .filter(|m| !m.manifest.is_attestation())
    }

    pub fn select<'a>(
        &'a self,
        store: &Store,
        platform: &Platform,
    ) -> Result<Option<&'a Committed>> {
        for member in self.images() {
            if let Some(p) = member.manifest.platform()?
                && !platform.could_match(&p)
            {
                continue;
            }
            let actual = Platform::from_config(&member.image(store)?.config, None)?;
            if platform.matches(&actual) {
                return Ok(Some(member));
            }
        }
        Ok(None)
    }

    pub fn id(&self) -> &str {
        if self.indexes.is_empty() {
            &self.manifests[0].config.digest
        } else {
            &self.root.digest
        }
    }

    pub fn publish(&self, store: &Store, names: &[String]) -> Result<()> {
        for image in self.images() {
            store.tag(&image.config.digest, &Bundle::single(image.clone()))?;
        }
        if !self.indexes.is_empty() {
            store.tag(&self.root.digest, self)?;
        }
        for name in names {
            store.tag(name, self)?;
        }
        Ok(())
    }
}

pub fn layout(entries: Vec<Value>) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(
        &json!({"schemaVersion":2, "mediaType":INDEX, "manifests":entries}),
    )?)
}

impl Store {
    pub fn local(&self, name: &str) -> Result<Option<Bundle>> {
        let path = self.root.join("images").join(hash(name)).join("index.json");
        if !path.try_exists()? {
            return Ok(None);
        }
        let index: Value = serde_json::from_slice(&fs::read(path)?)?;
        let root = serde_json::from_value(index["manifests"][0].clone())
            .context("invalid image reference")?;
        let bundle = Bundle::read(self, root)?;
        if let Some(remote) = index["io.flashbake.remote"].as_object() {
            for d in bundle.blobs() {
                if let Some(source) = remote.get(&d.digest).and_then(Value::as_str) {
                    self.remote(d, &crate::registry::reference(source)?);
                }
            }
        }
        Ok(Some(bundle))
    }

    fn tag(&self, name: &str, bundle: &Bundle) -> Result<()> {
        let dir = self.root.join("images").join(hash(name));
        fs::create_dir_all(dir.join("blobs/sha256"))?;
        let mut remote = BTreeMap::new();
        for d in bundle.blobs() {
            if self.registry_push
                && !self.has(d)?
                && let Some(source) = self.origin(d)
            {
                remote.insert(&d.digest, source);
                continue;
            }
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
        let mut index = json!({"schemaVersion":2,"mediaType":INDEX,"manifests":bundle.root.named(&[name.to_owned()])});
        if !remote.is_empty() {
            index["io.flashbake.remote"] = json!(remote);
        }
        atomic(&dir.join("index.json"), &serde_json::to_vec(&index)?)
    }
}
