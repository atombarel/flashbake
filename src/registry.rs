use crate::store::{Committed, Descriptor, Image, MANIFEST, Store, atomic, hash, key};
use anyhow::{Context, Result, bail, ensure};
use docker_credential::{DockerCredential, get_credential};
use oci_client::{
    Reference, RegistryOperation,
    blocking::Client,
    client::{ClientConfig, ClientProtocol},
    manifest::OciDescriptor,
    secrets::RegistryAuth,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    sync::{Mutex, mpsc},
    time::Duration,
};

pub fn arch(platform: Option<&str>) -> Result<&'static str> {
    match platform.unwrap_or(std::env::consts::ARCH) {
        "linux/amd64" | "amd64" | "x86_64" => Ok("amd64"),
        "linux/arm64" | "linux/arm64/v8" | "arm64" | "aarch64" => Ok("arm64"),
        p => bail!("unsupported platform {p}"),
    }
}

// The reference crate compiles a large Unicode regex once per process. Accept
// a strict ASCII subset directly and leave everything else to its full parser.
fn reference(raw: &str) -> Result<Reference> {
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

fn client(image: &Reference, arch: &str) -> (Client, RegistryAuth) {
    let docker_hub = image.registry() == "docker.io";
    let server = if docker_hub {
        "https://index.docker.io/v1/"
    } else {
        image.registry()
    };
    let auth = match get_credential(server) {
        Ok(DockerCredential::UsernamePassword(user, pass)) => RegistryAuth::Basic(user, pass),
        Ok(DockerCredential::IdentityToken(token)) => RegistryAuth::Bearer(token),
        Err(_) => RegistryAuth::Anonymous,
    };
    let arch = arch.to_owned();
    let protocol = match image.registry().split(':').next() {
        Some("localhost" | "127.0.0.1") => {
            ClientProtocol::HttpsExcept(vec![image.registry().into()])
        }
        _ => ClientProtocol::Https,
    };
    let config = ClientConfig {
        protocol,
        connect_timeout: Some(Duration::from_secs(15)),
        read_timeout: Some(Duration::from_secs(120)),
        platform_resolver: Some(Box::new(move |entries| {
            entries
                .iter()
                .find(|e| {
                    e.platform.as_ref().is_some_and(|p| {
                        p.os.to_string() == "linux" && p.architecture.to_string() == arch
                    })
                })
                .map(|e| e.digest.clone())
        })),
        ..Default::default()
    };
    (Client::new(config), auth)
}

#[derive(Deserialize, Serialize)]
struct Base {
    config: Descriptor,
    layers: Vec<Descriptor>,
    digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    index_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    docker_id: Option<String>,
}

fn descriptor(d: &OciDescriptor) -> Result<Descriptor> {
    Ok(Descriptor {
        media_type: d.media_type.clone(),
        digest: d.digest.clone(),
        size: d.size.try_into()?,
    })
}

fn fetch(
    store: &Store,
    client: &Client,
    image: &Reference,
    d: &OciDescriptor,
    desc: &Descriptor,
) -> Result<()> {
    if !store.has(desc)? {
        let mut writer = store.temp()?;
        client.pull_blob(image, d, &mut writer)?;
        store.finish(writer, &desc.media_type, Some(desc))?;
    }
    Ok(())
}

// The manifest owns the order. The queue only carries references to verified
// blobs, so a slow layer never holds up a subsequent download or extraction.
fn transfer(
    store: &Store,
    layers: &[Descriptor],
    fetch: impl Fn(usize) -> Result<()> + Sync,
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
            jobs.push(i);
        }
    }
    let count = jobs.len().min(4);
    let pending = Mutex::new(jobs.into_iter());
    std::thread::scope(|scope| {
        let (send, ready) = mpsc::channel();
        for _ in 0..count {
            let send = send.clone();
            let pending = &pending;
            let fetch = &fetch;
            scope.spawn(move || {
                loop {
                    let Some(i) = pending.lock().unwrap().next() else {
                        break;
                    };
                    let result = fetch(i)
                        .with_context(|| format!("fetching {}", layers[i].digest))
                        .map(|()| &layers[i]);
                    if result.is_err() {
                        // Allow in-flight requests to finish, but start no new ones.
                        *pending.lock().unwrap() = Vec::new().into_iter();
                    }
                    if send.send(result).is_err() {
                        break;
                    }
                }
            });
        }
        drop(send);
        #[cfg(target_os = "linux")]
        if let Some(executor) = unpack {
            return executor.unpack_layers(store, ready.into_iter());
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (store, unpack);
        for layer in ready {
            layer?;
        }
        Ok(())
    })
}

fn download(
    store: &Store,
    reference: &Reference,
    arch: &str,
    unpack: Option<&crate::runtime::Executor>,
    path: &std::path::Path,
) -> Result<Image> {
    let (client, auth) = client(reference, arch);
    let (manifest, digest, index) = client.pull_image_manifest_and_list_digest(reference, &auth)?;
    if let Some(expected) = reference.digest() {
        ensure!(
            index.as_deref().unwrap_or(&digest) == expected,
            "unexpected manifest digest for {reference}"
        );
    }
    let config = descriptor(&manifest.config)?;
    fetch(store, &client, reference, &manifest.config, &config)?;
    let image = Image {
        config: serde_json::from_slice(&store.read(&config)?)?,
        layers: manifest
            .layers
            .iter()
            .map(descriptor)
            .collect::<Result<_>>()?,
        docker_layers: 0,
    };
    image.validate(arch)?;
    transfer(
        store,
        &image.layers,
        |i| {
            fetch(
                store,
                &client,
                reference,
                &manifest.layers[i],
                &image.layers[i],
            )
        },
        unpack,
    )?;
    let item = Base {
        config,
        layers: image.layers.clone(),
        digest,
        index_digest: index,
        docker_id: None,
    };
    atomic(path, &serde_json::to_vec(&item)?)?;
    Ok(image)
}

pub fn local(store: &Store, name: &str) -> Result<Option<Image>> {
    let path = store
        .root
        .join("images")
        .join(hash(name))
        .join("index.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let index: Value = serde_json::from_slice(&fs::read(path)?)?;
    let manifest: Descriptor = serde_json::from_value(index["manifests"][0].clone())?;
    let body: Value = serde_json::from_slice(&store.read(&manifest)?)?;
    let config = store.read(&serde_json::from_value(body["config"].clone())?)?;
    Ok(Some(Image {
        config: serde_json::from_slice(&config)?,
        layers: serde_json::from_value(body["layers"].clone())?,
        docker_layers: 0,
    }))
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
    arch: &str,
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
    let Some(built) = engine.base(store, &name, arch, prefetch)? else {
        return Ok(DockerBase::Missing);
    };
    Ok(DockerBase::Imported(Box::new(Base {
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
    arch: &str,
    pull: bool,
    offline: bool,
    docker_source: bool,
    prefetch: Option<&crate::runtime::Executor>,
) -> Result<Image> {
    if name == "scratch" {
        return Ok(Image::empty(arch));
    }
    if !pull && crate::store::hex_digest(name).is_ok() {
        let image = local(store, name)?.context("unknown local image ID")?;
        image.validate(arch)?;
        return Ok(image);
    }
    let reference = reference(name).with_context(|| format!("invalid image {name}"))?;
    let local_base = if !pull
        && let Some(image) = local(store, &reference.whole())?
        && image.config["architecture"] == arch
    {
        image.validate(arch)?;
        if !docker_source {
            return Ok(image);
        }
        let built = image.commit(store)?;
        Some(Base {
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
        .join(key((reference.whole(), arch))?);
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
        from_docker(store, &reference, arch, cached.as_ref(), prefetch)?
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
            "base image {name} is missing from the offline cache for linux/{arch}"
        );
        return download(
            store,
            &reference,
            arch,
            if docker_source { None } else { prefetch },
            &path,
        )
        .with_context(|| format!("pulling {name} for linux/{arch}"));
    };
    let image = Image {
        config: serde_json::from_slice(&store.read(&item.config)?)?,
        layers: item.layers.clone(),
        docker_layers: if confirmed { item.layers.len() } else { 0 },
    };
    image.validate(arch)?;
    if new {
        atomic(&path, &serde_json::to_vec(&item)?)?;
    }
    Ok(image)
}

pub fn push(store: &Store, name: &str, committed: &Committed) -> Result<()> {
    let image = reference(name)?;
    let (client, auth) = client(&image, arch(None)?);
    client.auth(&image, &auth, RegistryOperation::Push)?;
    for d in std::iter::once(&committed.config).chain(&committed.layers) {
        if !client.blob_exists(&image, &d.digest)? {
            client.push_blob_from_read(
                &image,
                fs::File::open(store.path(d)?)?,
                &d.digest,
                Some(d.size),
            )?;
        }
    }
    client.push_manifest_raw(&image, store.read(&committed.manifest)?, MANIFEST.parse()?)?;
    Ok(())
}
