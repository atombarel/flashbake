use crate::{
    bundle::{self, Named},
    cli::{self, Build},
    encoding,
    platform::Platform,
    registry,
    rootfs::flattened,
    store::{Image, LAYOUT, Store, atomic, parent},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::Path,
};
use tempfile::NamedTempFile;

fn file_entry(
    tar: &mut tar::Builder<&mut dyn Write>,
    path: &Path,
    size: u64,
    src: impl io::Read,
) -> Result<()> {
    let mut h = tar::Header::new_gnu();
    h.set_size(size);
    h.set_uid(0);
    h.set_gid(0);
    h.set_mode(0o644);
    h.set_mtime(0);
    tar.append_data(&mut h, path, src)?;
    Ok(())
}

pub fn archive(
    store: &Store,
    groups: &[Named],
    docker: bool,
    omit_prefix: usize,
    out: &mut dyn Write,
) -> Result<()> {
    let mut tar = tar::Builder::new(out);
    let entries = groups
        .iter()
        .flat_map(|group| group.bundle.root.named(&group.names))
        .collect();
    let index = bundle::layout(entries)?;
    file_entry(
        &mut tar,
        Path::new("oci-layout"),
        LAYOUT.len() as u64,
        LAYOUT,
    )?;
    file_entry(
        &mut tar,
        Path::new("index.json"),
        index.len() as u64,
        &index[..],
    )?;
    if docker {
        let mut records = vec![];
        for group in groups {
            let tags: Vec<_> = group
                .names
                .iter()
                .map(|n| {
                    n.strip_prefix("docker.io/library/")
                        .or_else(|| n.strip_prefix("docker.io/"))
                        .unwrap_or(n)
                })
                .collect();
            for member in group.bundle.images() {
                let layers = member
                    .layers
                    .iter()
                    .map(|d| d.path())
                    .collect::<Result<Vec<_>>>()?;
                records.push(
                    json!({"Config":member.config.path()?, "RepoTags":tags, "Layers":layers}),
                );
            }
        }
        let manifest = serde_json::to_vec(&records)?;
        file_entry(
            &mut tar,
            Path::new("manifest.json"),
            manifest.len() as u64,
            &manifest[..],
        )?;
    }
    // Only the local Docker transport may omit layers confirmed in that engine.
    let mut seen: HashSet<_> = groups
        .iter()
        .flat_map(|g| g.bundle.images())
        .flat_map(|m| m.layers.iter().take(omit_prefix))
        .map(|d| &d.digest)
        .collect();
    for d in groups.iter().flat_map(|g| g.bundle.blobs()) {
        if !seen.insert(&d.digest) {
            continue;
        }
        let f = File::open(store.path(d)?)?;
        ensure!(f.metadata()?.len() == d.size, "truncated blob {}", d.digest);
        file_entry(&mut tar, &d.path()?, d.size, f)?;
    }
    tar.finish()?;
    Ok(())
}

pub fn write_to(dest: &Path, write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    if dest == Path::new("-") {
        let mut out = BufWriter::with_capacity(256 * 1024, io::stdout().lock());
        write(&mut out)?;
        out.flush()?;
    } else {
        let mut temp = NamedTempFile::new_in(parent(dest))?;
        let mut out = BufWriter::with_capacity(256 * 1024, &mut temp);
        write(&mut out)?;
        out.into_inner().map_err(|e| e.into_error())?;
        temp.persist(dest)?;
    }
    Ok(())
}

fn names(opts: &Build, out: &cli::Export) -> Result<Vec<String>> {
    let raw = if out.names.is_empty() {
        &opts.tags
    } else {
        &out.names
    };
    raw.iter().map(|n| registry::tag(n)).collect()
}

pub fn validate(opts: &Build) -> Result<()> {
    let epoch = encoding::epoch(opts)?;
    let exports = opts.exports()?;
    let attest = crate::attest::Options::parse(opts)?;
    for (i, out) in exports.iter().enumerate() {
        ensure!(
            !attest.enabled() || out.oci && out.kind != "cacheonly",
            "attestations require an OCI-compatible output"
        );
        let tags = names(opts, out)?;
        if out.push || (i == 0 && opts.push) {
            ensure!(!tags.is_empty(), "--push requires a tag");
            ensure!(!cli::offline(), "pushing is unavailable in offline mode");
        }
        ensure!(
            !out.rewrite || epoch.is_some(),
            "rewrite-timestamp requires SOURCE_DATE_EPOCH"
        );
    }
    Ok(())
}

fn platform_dir(image: &Image) -> Result<String> {
    let p = Platform::from_config(&image.config, None)?;
    let dir = p.to_string().replace('/', "_");
    ensure!(
        !dir.is_empty() && dir != "." && dir != "..",
        "invalid platform directory"
    );
    Ok(dir)
}

fn sidecars(
    store: &Store,
    bundle: &crate::bundle::Bundle,
    index: usize,
    root: &Path,
    prefix: &Path,
    tar: &mut tar::Builder<&mut dyn Write>,
) -> Result<()> {
    for (name, d) in crate::attest::sidecars(bundle, index)? {
        ensure!(
            root.join(name).symlink_metadata().is_err(),
            "attestation path {name} conflicts with image content"
        );
        file_entry(tar, &prefix.join(name), d.size, File::open(store.path(d)?)?)?;
    }
    Ok(())
}

fn local_files(
    store: &Store,
    image: &Image,
    bundle: &crate::bundle::Bundle,
    index: usize,
    dest: &Path,
    epoch: Option<u64>,
) -> Result<()> {
    // Always flatten privately. Whiteouts must never remove pre-existing
    // output files. On an empty destination, stage on its own filesystem
    // so publishing takes only renames, even for large or hard-linked files.
    if fs::read_dir(dest)?.next().is_none() {
        let root =
            crate::rootfs::flattened_in(store, image, dest, crate::rootfs::Extraction::Local)?;
        for (name, d) in crate::attest::sidecars(bundle, index)? {
            let path = root.path().join(name);
            let mut file = File::create_new(&path)
                .with_context(|| format!("attestation path {name} conflicts with image content"))?;
            io::copy(&mut File::open(store.path(d)?)?, &mut file)?;
        }
        use nix::{
            fcntl::AT_FDCWD,
            sys::{
                stat::{UtimensatFlags, utimensat},
                time::TimeSpec,
            },
        };
        use std::os::unix::fs::PermissionsExt;
        let catalog = crate::rootfs::Catalog::load(store, image)?;
        let mut directories = Vec::new();
        for entry in walkdir::WalkDir::new(root.path())
            .min_depth(1)
            .contents_first(true)
        {
            let entry = entry?;
            let relative = entry.path().strip_prefix(root.path())?;
            let info = catalog.mode_time(relative);
            if let Some(seconds) = epoch.or_else(|| info.map(|(_, t)| t)) {
                let time = TimeSpec::new(seconds.try_into()?, 0);
                utimensat(
                    AT_FDCWD,
                    entry.path(),
                    &time,
                    &time,
                    UtimensatFlags::NoFollowSymlink,
                )
                .with_context(|| format!("setting timestamp on {}", relative.display()))?;
            }
            if let Some((mode, _)) = info
                && !entry.file_type().is_symlink()
            {
                let permissions = fs::Permissions::from_mode(mode & 0o777);
                if entry.file_type().is_dir() && entry.depth() == 1 {
                    // Reparenting a directory requires write access on macOS.
                    directories.push((relative.to_owned(), permissions));
                } else if entry.file_type().is_dir() || mode & 0o400 == 0 {
                    fs::set_permissions(entry.path(), permissions)?;
                }
            }
        }
        for item in fs::read_dir(root.path())? {
            let item = item?;
            let path = dest.join(item.file_name());
            fs::rename(item.path(), &path)
                .with_context(|| format!("exporting {}", path.display()))?;
        }
        for (dir, permissions) in directories {
            fs::set_permissions(dest.join(dir), permissions)?;
        }
        return Ok(());
    }

    // Merge into an existing tree using the same checked archive paths as
    // contexts. A bounded pipe avoids another uncompressed tar on disk.
    let root = flattened(store, image)?;
    let (reader, mut writer) = io::pipe()?;
    std::thread::scope(|scope| {
        let producer = scope.spawn(move || -> Result<()> {
            let mut tar = tar::Builder::new(&mut writer as &mut dyn Write);
            crate::context::append_tree(store, image, root.path(), Path::new(""), epoch, &mut tar)?;
            sidecars(store, bundle, index, root.path(), Path::new(""), &mut tar)?;
            tar.finish()?;
            Ok(())
        });
        let result = crate::rootfs::merge_files(reader, dest);
        let sent = producer
            .join()
            .map_err(|_| anyhow::anyhow!("local export worker exited"))?;
        result?;
        sent
    })
}

fn filesystem(
    store: &Store,
    images: &[Image],
    bundle: &crate::bundle::Bundle,
    dest: &Path,
    local: bool,
    epoch: Option<u64>,
) -> Result<()> {
    if local {
        ensure!(!dest.is_symlink(), "local destination is a symlink");
        fs::create_dir_all(dest)?;
        for (i, image) in images.iter().enumerate() {
            let path = if images.len() > 1 {
                dest.join(platform_dir(image)?)
            } else {
                dest.to_owned()
            };
            ensure!(!path.is_symlink(), "local destination is a symlink");
            fs::create_dir_all(&path)?;
            local_files(store, image, bundle, i, &path, epoch)?;
        }
        Ok(())
    } else {
        write_to(dest, |writer| {
            let mut tar = tar::Builder::new(writer);
            tar.follow_symlinks(false);
            for (i, image) in images.iter().enumerate() {
                let prefix = if images.len() > 1 {
                    platform_dir(image)?
                } else {
                    ".".into()
                };
                let root = flattened(store, image)?;
                crate::context::append_tree(
                    store,
                    image,
                    root.path(),
                    Path::new(&prefix),
                    epoch,
                    &mut tar,
                )?;
                sidecars(store, bundle, i, root.path(), Path::new(&prefix), &mut tar)?;
            }
            tar.finish()?;
            Ok(())
        })
    }
}

pub fn publish(store: &Store, images: &[Image], opts: &Build) -> Result<()> {
    let exports = opts.exports()?;
    let epoch = encoding::epoch(opts)?;
    let stdout = exports
        .iter()
        .any(|e| e.dest.as_deref() == Some(Path::new("-")));
    let mut publications = vec![];
    let mut first_id = None;
    let mut first_meta = None;
    for (i, out) in exports.iter().enumerate() {
        let push = out.push || (i == 0 && opts.push);
        let load = (i == 0 && opts.load) || (out.kind == "docker" && out.dest.is_none());
        let images = images
            .iter()
            .map(|image| encoding::convert(store, image, out, &exports[0], epoch))
            .collect::<Result<Vec<_>>>()?;
        let tags = names(opts, out)?;
        let bundle = encoding::bundle(store, &images, opts, out)?;
        let group = Named {
            bundle,
            names: tags,
        };
        if let Some(dest) = &out.dest {
            match out.kind.as_str() {
                "oci" | "docker" => write_to(dest, |writer| {
                    archive(
                        store,
                        std::slice::from_ref(&group),
                        out.kind == "docker",
                        0,
                        writer,
                    )
                })?,
                "local" | "tar" => filesystem(
                    store,
                    &images,
                    &group.bundle,
                    dest,
                    out.kind == "local",
                    epoch,
                )?,
                _ => bail!("output {} cannot have a destination", out.kind),
            }
        }
        if push {
            for name in &group.names {
                registry::push(store, name, &group.bundle, out.by_digest)?;
            }
        }
        let id = if load {
            let confirmed = if images.len() == 1 {
                images[0].docker_layers
            } else {
                0
            };
            crate::docker::load(
                store,
                &group,
                confirmed,
                opts.quiet || opts.iidfile.is_some(),
            )?
        } else {
            group.bundle.id().to_owned()
        };
        if first_id.is_none() {
            let mut meta = json!({"containerimage.digest":group.bundle.root.digest, "containerimage.descriptor":group.bundle.root,
                "image.name":group.names.join(","), "flashbake.engine":"native"});
            if images.len() == 1 {
                meta["containerimage.config.digest"] =
                    json!(group.bundle.manifests[0].config.digest);
            }
            first_meta = Some(meta);
            first_id = Some(id);
        }
        opts.log(format_args!(
            "[flashbake] {} {}",
            group.bundle.root.digest,
            group.names.join(", ")
        ));
        if push || load || !matches!(out.kind.as_str(), "local" | "tar" | "cacheonly") {
            publications.push(group);
        }
    }
    for group in &publications {
        group.bundle.publish(store, &group.names)?;
    }
    let id = first_id.context("missing build result")?;
    if let Some(path) = &opts.iidfile {
        atomic(path, id.as_bytes()).context("writing image ID")?;
    }
    if let Some(path) = &opts.metadata_file {
        atomic(path, &serde_json::to_vec_pretty(&first_meta)?)?;
    }
    if !stdout && opts.quiet {
        cli::line(format_args!("{id}"))?;
    }
    Ok(())
}
