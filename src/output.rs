use crate::{
    cli::{self, Build},
    registry,
    rootfs::flattened,
    store::{Committed, Image, LAYOUT, Store, atomic, parent},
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
    h.set_mode(0o644);
    h.set_mtime(0);
    tar.append_data(&mut h, path, src)?;
    Ok(())
}

pub fn archive(
    store: &Store,
    committed: &Committed,
    names: &[String],
    docker: bool,
    out: &mut dyn Write,
) -> Result<()> {
    write_archive(store, committed, names, docker, 0, out)
}

/// Only the local Docker transport may omit blobs known to be present in
/// the same content store. All user-facing archives are self-contained.
pub fn write_archive(
    store: &Store,
    committed: &Committed,
    names: &[String],
    docker: bool,
    omit_prefix: usize,
    out: &mut dyn Write,
) -> Result<()> {
    let mut tar = tar::Builder::new(out);
    let index = committed.index(names)?;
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
        let tags: Vec<_> = names
            .iter()
            .map(|n| {
                n.strip_prefix("docker.io/library/")
                    .or_else(|| n.strip_prefix("docker.io/"))
                    .unwrap_or(n)
            })
            .collect();
        let layers: Vec<_> = committed
            .layers
            .iter()
            .map(|d| d.path())
            .collect::<Result<_>>()?;
        let manifest = serde_json::to_vec(
            &json!([{"Config":committed.config.path()?,"RepoTags":tags,"Layers":layers}]),
        )?;
        file_entry(
            &mut tar,
            Path::new("manifest.json"),
            manifest.len() as u64,
            &manifest[..],
        )?;
    }
    let mut seen: HashSet<_> = committed
        .layers
        .iter()
        .take(omit_prefix)
        .map(|d| &d.digest)
        .collect();
    for d in committed.blobs() {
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

pub fn names(opts: &Build) -> Result<Vec<String>> {
    opts.tags.iter().map(|n| registry::tag(n)).collect()
}

pub fn publish(store: &Store, image: &Image, opts: &Build) -> Result<()> {
    let export = opts.export()?;
    let committed = image.commit(store)?;
    let tags = names(opts)?;
    let push = opts.push || export.kind == "registry";
    let to_docker = opts.load || (export.kind == "docker" && export.dest.is_none());
    ensure!(!push || !tags.is_empty(), "--push requires a tag");
    ensure!(
        !(push && cli::offline()),
        "pushing is unavailable in offline mode"
    );
    let stdout = export.dest.as_deref() == Some(Path::new("-"));
    if let Some(dest) = &export.dest {
        match export.kind.as_str() {
            "oci" | "docker" => write_to(dest, |out| {
                archive(store, &committed, &tags, export.kind == "docker", out)
            })?,
            "local" => {
                ensure!(!dest.is_symlink(), "local destination is a symlink");
                fs::create_dir_all(dest)?;
                // Resolve whiteouts privately, never against pre-existing user files.
                let root = flattened(store, image)?;
                let mut temp = tempfile::tempfile_in(store.root.join("work"))?;
                let mut tar = tar::Builder::new(&mut temp);
                tar.follow_symlinks(false);
                tar.append_dir_all("", root.path())?;
                tar.into_inner()?;
                std::io::Seek::rewind(&mut temp)?;
                tar::Archive::new(temp).unpack(dest)?;
            }
            "tar" => write_to(dest, |out| {
                let root = flattened(store, image)?;
                let mut tar = tar::Builder::new(out);
                tar.follow_symlinks(false);
                tar.append_dir_all(".", root.path())?;
                tar.finish()?;
                Ok(())
            })?,
            _ => bail!("output {} cannot have a destination", export.kind),
        }
    }
    if push {
        for name in &tags {
            registry::push(store, name, &committed)?;
        }
    }
    let id = if to_docker {
        crate::docker::load(
            store,
            &committed,
            &tags,
            image.docker_layers,
            opts.quiet || opts.iidfile.is_some(),
        )?
    } else {
        committed.config.digest.clone()
    };
    if !matches!(export.kind.as_str(), "local" | "tar" | "cacheonly") {
        store.tag(&committed.config.digest, &committed)?;
        for tag in &tags {
            store.tag(tag, &committed)?;
        }
    }
    if let Some(path) = &opts.iidfile {
        atomic(path, id.as_bytes()).context("writing image ID")?;
    }
    if let Some(path) = &opts.metadata_file {
        let meta = json!({"containerimage.config.digest":committed.config.digest,"containerimage.digest":committed.manifest.digest,
            "containerimage.descriptor":committed.manifest,"image.name":tags.join(","),"flashbake.engine":"native"});
        atomic(path, &serde_json::to_vec_pretty(&meta)?)?;
    }
    if !stdout {
        if opts.quiet {
            cli::line(format_args!("{id}"))?;
        } else {
            opts.log(format_args!(
                "[flashbake] {} {}",
                committed.manifest.digest,
                tags.join(", ")
            ));
        }
    }
    Ok(())
}
