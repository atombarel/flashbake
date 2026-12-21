//! Export transformations operate on a copy of the build result. Exporting
//! several encodings never re-executes a Dockerfile instruction.
use crate::{
    bundle::Bundle,
    cli::{Build, Export},
    platform::Platform,
    store::{
        CONFIG, Committed, DOCKER_CONFIG, DOCKER_LAYER, DOCKER_MANIFEST, Descriptor, Image, LAYER,
        MANIFEST, Store,
    },
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io};

pub fn epoch(opts: &Build) -> Result<Option<u64>> {
    let epoch = opts
        .args()
        .remove("SOURCE_DATE_EPOCH")
        .or_else(|| std::env::var("SOURCE_DATE_EPOCH").ok());
    epoch
        .map(|s| {
            let n = s.parse().context("invalid SOURCE_DATE_EPOCH")?;
            timestamp(n)?;
            Ok(n)
        })
        .transpose()
}

pub fn timestamp(epoch: u64) -> Result<String> {
    Ok(jiff::Timestamp::from_second(epoch.try_into()?)?.to_string())
}

fn rewrite(store: &Store, d: &Descriptor, epoch: Option<u64>) -> Result<crate::store::Layer> {
    store.make_layer(None, d.size, |out| {
        let mut archive = tar::Archive::new(store.reader(d)?);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let mut h = entry.header().clone();
            let path = entry.path()?.into_owned();
            if d.internal_entry(&crate::rootfs::clean(&path)?) {
                continue;
            }
            let link = entry.link_name()?.map(|p| p.into_owned());
            if let Some(epoch) = epoch {
                h.set_mtime(epoch);
                if let Some(gnu) = h.as_gnu_mut() {
                    gnu.set_atime(0);
                    gnu.set_ctime(0);
                }
            }
            if let Some(pax) = entry.pax_extensions()? {
                let mut attrs = Vec::new();
                for f in pax {
                    let f = f?;
                    let key = f.key()?;
                    if !matches!(key, "path" | "linkpath")
                        && (epoch.is_none() || !matches!(key, "mtime" | "atime" | "ctime"))
                    {
                        attrs.push((key, f.value_bytes()));
                    }
                }
                out.append_pax_extensions(attrs)?;
            }
            if let Some(target) = link {
                out.append_link(&mut h, path, target)?;
            } else {
                out.append_data(&mut h, path, &mut entry)?;
            }
        }
        io::copy(&mut archive.into_inner(), &mut io::sink())?;
        Ok(())
    })
}

fn transcode(store: &Store, d: &Descriptor, out: &Export) -> Result<Descriptor> {
    let mut blob = store.temp()?;
    let mut input = store.reader(d)?;
    let media = match out.compression.as_str() {
        "gzip" => {
            let level = flate2::Compression::new(out.gzip_level.unwrap().into());
            if d.size >= 2 * 1024 * 1024 {
                use gzp::{ZWriter, deflate::Gzip, par::compress::ParCompressBuilder};
                let mut encoder = ParCompressBuilder::<Gzip>::new()
                    .buffer_size(512 * 1024)?
                    .num_threads(crate::parallel::cores().min(4))?
                    .compression_level(level)
                    .from_writer(blob);
                io::copy(&mut input, &mut encoder)?;
                blob = encoder.finish()?;
            } else {
                let mut encoder = flate2::write::GzEncoder::new(&mut blob, level);
                io::copy(&mut input, &mut encoder)?;
                encoder.finish()?;
            }
            format!("{LAYER}+gzip")
        }
        "zstd" => {
            zstd::stream::copy_encode(input, &mut blob, out.level.unwrap_or(3))?;
            format!("{LAYER}+zstd")
        }
        _ => {
            io::copy(&mut input, &mut blob)?;
            LAYER.to_owned()
        }
    };
    store.finish(blob, &media, None)
}

pub fn convert(
    store: &Store,
    original: &Image,
    export: &Export,
    primary: &Export,
    epoch: Option<u64>,
) -> Result<Image> {
    let mut image = original.clone();
    if let Some(epoch) = epoch {
        let created = timestamp(epoch)?;
        image.config["created"] = json!(created);
        if let Some(history) = image.config["history"].as_array_mut() {
            for item in history {
                if item["created"].is_null() {
                    item["created"] = json!(created);
                }
            }
        }
    }
    let mut jobs = Vec::new();
    for (i, d) in image.layers.iter().enumerate() {
        let new = i >= image.source_layers;
        let change = export.force
            || export.rewrite
            || new
                && (matches!(export.compression.as_str(), "zstd" | "estargz")
                    || export.gzip_level != primary.gzip_level);
        if change {
            image.docker_layers = image.docker_layers.min(i);
            jobs.push((i, d.clone(), None::<String>));
        }
    }
    crate::parallel::try_for_each(
        jobs.iter_mut(),
        crate::parallel::cores().min(4),
        |(_, d, diff_id)| {
            if export.rewrite || d.estargz() {
                let time = if export.rewrite {
                    Some(epoch.context("rewrite-timestamp requires SOURCE_DATE_EPOCH")?)
                } else {
                    None
                };
                let rewritten = rewrite(store, d, time)?;
                *d = rewritten.blob;
                *diff_id = Some(rewritten.diff_id);
            }
            if export.compression == "estargz" {
                let layer = crate::stargz::encode(store, d, export.gzip_level.unwrap())?;
                *diff_id = Some(layer.diff_id);
                *d = layer.blob;
            } else if !(export.compression == "uncompressed" && d.media_type == LAYER) {
                *d = transcode(store, d, export)?;
            }
            Ok(())
        },
    )?;
    for (i, d, diff_id) in jobs {
        image.layers[i] = d;
        if let Some(diff_id) = diff_id {
            image.config["rootfs"]["diff_ids"][i] = json!(diff_id);
        }
    }
    crate::cache::retain_inline(&mut image);
    Ok(image)
}

pub fn document(
    store: &Store,
    mut config: Descriptor,
    mut layers: Vec<Descriptor>,
    oci: bool,
    annotations: &BTreeMap<String, String>,
) -> Result<Committed> {
    let kind = if oci { MANIFEST } else { DOCKER_MANIFEST };
    config.media_type = if oci { CONFIG } else { DOCKER_CONFIG }.into();
    for d in &mut layers {
        let foreign = d.media_type.contains("foreign") || d.media_type.contains("nondistributable");
        let base = match (oci, foreign) {
            (true, true) => "application/vnd.oci.image.layer.nondistributable.v1.tar",
            (false, true) => "application/vnd.docker.image.rootfs.foreign.diff.tar",
            (true, false) => LAYER,
            (false, false) => DOCKER_LAYER,
        };
        let suffix = if d.media_type.ends_with("gzip") {
            if oci { "+gzip" } else { ".gzip" }
        } else if d.media_type.ends_with("zstd") {
            ensure!(
                oci,
                "Docker schema 2 requires gzip or uncompressed layers (use force-compression=true)"
            );
            "+zstd"
        } else {
            ensure!(
                d.media_type.ends_with(".tar"),
                "unknown layer media type {}",
                d.media_type
            );
            ""
        };
        d.media_type = format!("{base}{suffix}");
    }
    let mut body = json!({"schemaVersion":2, "mediaType":kind, "config":config, "layers":layers});
    if !annotations.is_empty() {
        body["annotations"] = json!(annotations);
    }
    let manifest = store.put(kind, &serde_json::to_vec(&body)?)?;
    Ok(Committed {
        manifest,
        config,
        layers,
    })
}

pub fn media_types(store: &Store, bundle: &Bundle, oci: bool) -> Result<Bundle> {
    let mut parts = vec![];
    for m in &bundle.manifests {
        ensure!(
            !m.manifest.is_attestation(),
            "media type conversion would invalidate attestations"
        );
        let body: Value = serde_json::from_slice(&store.read(&m.manifest)?)?;
        let annotations = if oci && !body["annotations"].is_null() {
            serde_json::from_value(body["annotations"].clone())?
        } else {
            BTreeMap::new()
        };
        let mut member = document(store, m.config.clone(), m.layers.clone(), oci, &annotations)?;
        member.manifest.extra = m.manifest.extra.clone();
        parts.push(Bundle::single(member));
    }
    Bundle::combine(
        store,
        parts,
        !oci,
        &BTreeMap::new(),
        !bundle.indexes.is_empty(),
    )
}

fn annotations(
    opts: &Build,
    out: &Export,
    scope: &str,
    platform: Option<&Platform>,
) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for raw in opts.annotations.iter().chain(&out.annotations) {
        let (key, value) = raw
            .split_once('=')
            .context("annotations must use KEY=VALUE")?;
        let (scopes, key) = key.split_once(':').unwrap_or(("manifest", key));
        ensure!(!key.is_empty(), "empty annotation key");
        for item in scopes.split(',') {
            let (level, filter) = if let Some((kind, selector)) = item.split_once('[') {
                (
                    kind,
                    Some(
                        selector
                            .strip_suffix(']')
                            .context("invalid annotation platform selector")?
                            .parse::<Platform>()?,
                    ),
                )
            } else {
                (item, None)
            };
            ensure!(
                matches!(
                    level,
                    "index" | "index-descriptor" | "manifest" | "manifest-descriptor"
                ),
                "invalid annotation level {level}"
            );
            if level == scope
                && filter.is_none_or(|p| platform.is_some_and(|actual| p.matches(actual)))
            {
                map.insert(key.to_owned(), value.to_owned());
            }
        }
    }
    ensure!(
        out.oci || map.is_empty(),
        "annotations require OCI media types"
    );
    Ok(map)
}

pub fn bundle(store: &Store, images: &[Image], opts: &Build, out: &Export) -> Result<Bundle> {
    let mut parts = vec![];
    let mut force = false;
    let attest = crate::attest::Options::parse(opts)?;
    let mut statements = vec![];
    for image in images {
        let platform = Platform::from_config(&image.config, None)?;
        let annotations_for = |name| annotations(opts, out, name, Some(&platform));
        let manifest = annotations_for("manifest")?;
        let descriptor = annotations_for("manifest-descriptor")?;
        let config = store.put(CONFIG, &serde_json::to_vec(&image.config)?)?;
        let mut member = document(store, config, image.layers.clone(), out.oci, &manifest)?;
        if !descriptor.is_empty() {
            member
                .manifest
                .extra
                .insert("annotations".into(), json!(descriptor));
            force = true;
        }
        if attest.enabled() {
            statements.push(crate::attest::bundle(store, opts, &attest, image, &member)?);
        }
        parts.push(Bundle::single(member));
    }
    parts.extend(statements);
    let mut index = annotations(opts, out, "index", None)?;
    let descriptor = annotations(opts, out, "index-descriptor", None)?;
    force |= !descriptor.is_empty();
    if (parts.len() > 1 || force || !index.is_empty())
        && out.oci
        && let Some(n) = epoch(opts)?
    {
        index
            .entry("org.opencontainers.image.created".into())
            .or_insert(timestamp(n)?);
    }
    let mut bundle = Bundle::combine(store, parts, !out.oci, &index, force)?;
    if !descriptor.is_empty() {
        bundle
            .root
            .extra
            .insert("annotations".into(), json!(descriptor));
    }
    Ok(bundle)
}

#[cfg(test)]
mod encoding_tests;
