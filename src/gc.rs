//! Mark reachable content before removing anything. The exclusive store lease
//! prevents a writer from creating a new unreferenced blob during collection.
use crate::{
    bundle::{Bundle, NAME},
    cli,
    store::{Descriptor, Store, hex_digest},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

fn children(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.try_exists()? {
        return Ok(vec![]);
    }
    ensure!(!dir.is_symlink(), "invalid cache path {}", dir.display());
    Ok(fs::read_dir(dir)?
        .map(|e| e.map(|f| f.path()))
        .collect::<std::io::Result<_>>()?)
}

fn remove(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        if let Err(err) = fs::remove_dir_all(path) {
            // Persistent snapshots can be owned by subordinate UIDs.
            #[cfg(target_os = "linux")]
            if err.kind() == std::io::ErrorKind::PermissionDenied
                && !nix::unistd::geteuid().is_root()
            {
                let status = std::process::Command::new("unshare")
                    .args(["--map-root-user", "--map-auto", "--", "rm", "-rf", "--"])
                    .arg(path)
                    .status()?;
                ensure!(status.success(), "could not remove {}", path.display());
                return Ok(());
            }
            return Err(err.into());
        }
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub fn prune(all: bool, dry_run: bool) -> Result<()> {
    let store = Store::locked(true)?;
    let mut live = HashSet::new();
    let mut ids = HashSet::new();
    let mut anonymous = Vec::new();
    let mut garbage = Vec::new();
    for dir in children(&store.root.join("images"))? {
        let path = dir.join("index.json");
        if !path.try_exists()? {
            garbage.push(dir);
            continue;
        }
        let index: Value = serde_json::from_slice(&fs::read(path)?)?;
        let root = &index["manifests"][0];
        let name = root["annotations"][NAME]
            .as_str()
            .context("missing local image name")?;
        if all && hex_digest(name).is_ok() {
            anonymous.push((name.to_owned(), dir));
            continue;
        }
        let bundle = Bundle::read(&store, serde_json::from_value(root.clone())?)?;
        ids.insert(bundle.id().to_owned());
        for manifest in bundle.images() {
            ids.insert(manifest.config.digest.clone());
        }
        let mut linked = HashSet::new();
        for d in bundle.blobs() {
            linked.insert(hex_digest(&d.digest)?.to_owned());
        }
        for blob in children(&dir.join("blobs/sha256"))? {
            if !linked.contains(blob.file_name().unwrap().to_string_lossy().as_ref()) {
                garbage.push(blob);
            }
        }
        live.extend(linked);
    }
    for (name, dir) in anonymous {
        if !ids.contains(&name) {
            garbage.push(dir);
        } else {
            // An ID reference may retain different compression from its tag.
            let bundle = store.local(&name)?.context("missing image ID")?;
            for d in bundle.blobs() {
                live.insert(hex_digest(&d.digest)?.to_owned());
            }
        }
    }
    for base in children(&store.root.join("bases"))? {
        if all {
            garbage.push(base);
            continue;
        }
        let item: Value = serde_json::from_slice(&fs::read(base)?)?;
        for d in std::iter::once(&item["config"])
            .chain(item["layers"].as_array().context("invalid base record")?)
        {
            let d: Descriptor = serde_json::from_value(d.clone())?;
            live.insert(hex_digest(&d.digest)?.to_owned());
        }
    }
    for dir in [
        "steps",
        "indexes",
        "snapshots",
        "mounts",
        "work",
        "sources",
        "http",
        "context",
        "compressed",
    ] {
        garbage.extend(children(&store.root.join(dir))?);
    }
    let mut bytes = 0u64;
    let mut blobs = 0usize;
    for blob in children(&store.root.join("blobs/sha256"))? {
        if !live.contains(blob.file_name().unwrap().to_string_lossy().as_ref()) {
            bytes += fs::symlink_metadata(&blob)?.len();
            blobs += 1;
            garbage.push(blob);
        }
    }
    if !dry_run {
        for path in &garbage {
            remove(path).with_context(|| format!("pruning {}", path.display()))?;
        }
    }
    let action = if dry_run { "Would remove" } else { "Removed" };
    cli::line(format_args!(
        "{action} {} entries including {blobs} blobs ({bytes} blob bytes)",
        garbage.len()
    ))?;
    Ok(())
}

#[cfg(test)]
mod gc_tests;
