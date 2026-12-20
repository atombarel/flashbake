use crate::{
    bundle::{self, Named},
    cli::{self, Build},
    encoding,
    platform::Platform,
    registry,
    rootfs::flattened,
    store::{Descriptor, Image, LAYOUT, Store, atomic, parent},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::Path,
};
use tempfile::NamedTempFile;

const END: [u8; 1024] = [0; 1024];

fn padding(size: u64) -> usize {
    ((512 - (size % 512)) % 512) as usize
}

// Layout paths are fixed and fit in a single GNU header. Keeping the writer
// concrete lets std::io::copy use the kernel's file-to-file/pipe fast paths.
fn header(out: &mut impl Write, path: &Path, size: u64) -> Result<()> {
    let mut h = tar::Header::new_gnu();
    h.set_size(size);
    h.set_uid(0);
    h.set_gid(0);
    h.set_mode(0o644);
    h.set_mtime(0);
    h.set_path(path)?;
    h.set_cksum();
    out.write_all(h.as_bytes())?;
    Ok(())
}

// A tar member's payload normally starts at a multiple of 512. An unaligned
// destination defeats reflinks on common 4 KiB filesystems. A standard PAX
// comment pads the next header without adding a file or changing blob bytes.
fn align_payload(position: u64) -> Result<Vec<u8>> {
    let extra = (4096 - (position as usize % 4096 + 512)) % 4096;
    if extra == 0 {
        return Ok(Vec::new());
    }
    // A PAX record needs one header block and at least one data block.
    let extra = if extra == 512 { 4608 } else { extra };
    let record = extra - 512;
    let mut pax = tar::Header::new_ustar();
    // BusyBox requires a nonempty name even for an extended header.
    pax.set_path("PaxHeaders/flashbake")?;
    pax.set_entry_type(tar::EntryType::XHeader);
    pax.set_size(record as u64);
    pax.set_mode(0o644);
    pax.set_mtime(0);
    pax.set_cksum();
    let mut bytes = Vec::with_capacity(extra + 512);
    bytes.extend_from_slice(pax.as_bytes());
    // The decimal PAX length includes the length itself and the final LF.
    write!(bytes, "{record} comment=Flashbake blob alignment")?;
    bytes.resize(extra - 1, b' ');
    bytes.push(b'\n');
    Ok(bytes)
}

pub struct Archive<'a> {
    prefix: Vec<u8>,
    blobs: Vec<(Vec<u8>, &'a Descriptor)>,
    len: u64,
}

impl<'a> Archive<'a> {
    pub fn new(groups: &'a [Named], docker: bool) -> Result<Self> {
        Self::plan(groups, docker, None)
    }

    /// Only the Docker transport can omit blobs confirmed by the same daemon.
    pub fn docker_load(group: &'a Named, omit_prefix: usize) -> Result<Self> {
        Self::plan(std::slice::from_ref(group), true, Some(omit_prefix))
    }

    fn plan(groups: &'a [Named], docker: bool, omit_prefix: Option<usize>) -> Result<Self> {
        let mut prefix = Vec::new();
        let mut add = |name: &str, data: &[u8]| -> Result<()> {
            header(&mut prefix, Path::new(name), data.len() as u64)?;
            prefix.extend_from_slice(data);
            prefix.extend_from_slice(&END[..padding(data.len() as u64)]);
            Ok(())
        };
        let entries = groups
            .iter()
            .flat_map(|group| group.bundle.root.named(&group.names))
            .collect();
        let index = bundle::layout(entries)?;
        add("oci-layout", LAYOUT)?;
        add("index.json", &index)?;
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
            add("manifest.json", &serde_json::to_vec(&records)?)?;
        }
        let mut seen: HashSet<_> = omit_prefix
            .into_iter()
            .flat_map(|omit| {
                groups
                    .iter()
                    .flat_map(|g| g.bundle.images())
                    .flat_map(move |m| m.layers.iter().take(omit))
                    .map(|d| &d.digest)
            })
            .collect();
        let mut position = prefix.len() as u64;
        let mut blobs = Vec::new();
        for d in groups.iter().flat_map(|g| g.bundle.blobs()) {
            if !seen.insert(&d.digest) {
                continue;
            }
            let mut meta = if omit_prefix.is_none() && d.size >= 64 * 1024 {
                align_payload(position)?
            } else {
                Vec::with_capacity(512)
            };
            header(&mut meta, &d.path()?, d.size)?;
            position += meta.len() as u64 + d.size + padding(d.size) as u64;
            blobs.push((meta, d));
        }
        Ok(Self {
            prefix,
            blobs,
            len: position + END.len() as u64,
        })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn write(&self, store: &Store, out: &mut impl Write) -> Result<()> {
        out.write_all(&self.prefix)?;
        for (meta, d) in &self.blobs {
            let file = File::open(store.path(d)?)?;
            ensure!(
                file.metadata()?.len() == d.size,
                "truncated blob {}",
                d.digest
            );
            out.write_all(meta)?;
            ensure!(
                io::copy(&mut file.take(d.size), out)? == d.size,
                "truncated blob {}",
                d.digest
            );
            out.write_all(&END[..padding(d.size)])?;
        }
        out.write_all(&END)?;
        Ok(())
    }

    pub fn save(&self, store: &Store, dest: &Path) -> Result<()> {
        if dest == Path::new("-") {
            let mut out = BufWriter::with_capacity(256 * 1024, io::stdout().lock());
            self.write(store, &mut out)?;
            out.flush()?;
        } else {
            let mut temp = NamedTempFile::new_in(parent(dest))?;
            self.write(store, temp.as_file_mut())?;
            temp.persist(dest)?;
        }
        Ok(())
    }
}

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
        if out.dest.is_some() || load {
            // A local export reads every layer. Fetch lazily referenced
            // registry layers in parallel instead of one by one.
            store.materialize(group.bundle.blobs())?;
        }
        if let Some(dest) = &out.dest {
            match out.kind.as_str() {
                "oci" | "docker" => {
                    Archive::new(std::slice::from_ref(&group), out.kind == "docker")?
                        .save(store, dest)?
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pax_padding_aligns_every_block_offset_without_extra_entries() {
        for position in (0..4096).step_by(512) {
            let mut bytes = align_payload(position).unwrap();
            assert_eq!((position + bytes.len() as u64 + 512) % 4096, 0);
            if !bytes.is_empty() {
                assert_ne!(bytes[0], 0);
            }
            header(&mut bytes, Path::new("blob"), 2).unwrap();
            bytes.extend_from_slice(b"ok");
            bytes.extend_from_slice(&END[..510]);
            bytes.extend_from_slice(&END);
            let mut archive = tar::Archive::new(&bytes[..]);
            let mut entries = archive.entries().unwrap();
            let mut entry = entries.next().unwrap().unwrap();
            assert_eq!(&*entry.path().unwrap(), Path::new("blob"));
            let mut body = String::new();
            entry.read_to_string(&mut body).unwrap();
            assert_eq!(body, "ok");
            assert!(entries.next().is_none());
        }
    }
}
