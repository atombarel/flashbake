//! Project completed execution layers onto the source image. Both workers
//! keep their full filesystem between commands, including on step cache hits.
use super::{Catalog, Image, Store, clean};
use crate::{metadata, store::Descriptor};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    rc::Rc,
};

struct Entry {
    header: tar::Header,
    attrs: metadata::Attributes,
    link: Option<PathBuf>,
    offset: u64,
}

fn directory() -> Entry {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_mode(0o755);
    header.set_size(0);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    Entry {
        header,
        attrs: Default::default(),
        link: None,
        offset: 0,
    }
}

pub(crate) fn project(
    store: &Store,
    image: &mut Image,
    single: bool,
    ignored: &[PathBuf],
    level: Option<u8>,
) -> Result<()> {
    let base = image.source_layers;
    let layers = image.layers.split_off(base);
    if layers.is_empty() {
        return Ok(());
    }
    image.config["rootfs"]["diff_ids"]
        .as_array_mut()
        .context("missing diff IDs")?
        .truncate(base);
    if single {
        // Preserve all instruction descriptions, including inherited history.
        let mut count = 0;
        for row in image.config["history"]
            .as_array_mut()
            .context("missing history")?
            .iter_mut()
            .rev()
        {
            if row["empty_layer"] != true {
                row["empty_layer"] = (count != 0).into();
                count += 1;
                if count == layers.len() {
                    break;
                }
            }
        }
        ensure!(count == layers.len(), "incomplete build history");
    }
    let mut lower = Catalog::default();
    for group in layers.chunks(if single { layers.len() } else { 1 }) {
        lower.update(store, image)?;
        let layer = delta(store, &lower, group, ignored, level)?;
        image.append(&layer);
    }
    Ok(())
}

fn delta(
    store: &Store,
    lower: &Catalog,
    layers: &[Descriptor],
    ignored: &[PathBuf],
    level: Option<u8>,
) -> Result<crate::store::Layer> {
    let skip = |p: &Path| ignored.iter().any(|i| p.starts_with(i));
    // Keep ancestors of excluded base entries traversable even when a RUN
    // deletes their parent or replaces it with a non-directory.
    let protected: BTreeSet<_> = ignored
        .iter()
        .filter(|p| lower.exists(p))
        .flat_map(|p| p.ancestors().skip(1))
        .collect();
    let mut removed = BTreeSet::new();
    let mut files = BTreeMap::<PathBuf, Rc<Entry>>::new();
    // Spool bodies, never unpack untrusted paths or require host ownership.
    let mut data = tempfile::tempfile_in(store.root.join("work"))?;
    for layer in layers {
        let mut additions = Vec::new();
        let mut whiteouts = BTreeSet::new();
        let mut opaque_dirs = BTreeSet::new();
        for entry in tar::Archive::new(store.reader(layer)?).entries()? {
            let mut item = entry?;
            let path = clean(&item.path()?)?;
            if layer.internal_entry(&path) || path.as_os_str().is_empty() {
                continue;
            }
            let name = path.file_name().unwrap().as_encoded_bytes();
            if let Some(target) = name.strip_prefix(b".wh.") {
                // OCI whiteouts apply to lower entries only, regardless of
                // where they occur relative to additions in the same tar.
                let opaque = target == b".wh..opq";
                ensure!(!matches!(target, b"" | b"." | b".."), "invalid whiteout");
                let root = if opaque {
                    path.parent().unwrap().to_owned()
                } else {
                    use std::os::unix::ffi::OsStrExt;
                    path.with_file_name(std::ffi::OsStr::from_bytes(target))
                };
                if opaque {
                    opaque_dirs.insert(root);
                } else {
                    whiteouts.insert(root);
                }
                continue;
            }
            let entry = Entry {
                header: item.header().clone(),
                link: item.link_name()?.map(|s| s.into_owned()),
                attrs: metadata::pax(&mut item)?,
                offset: data.stream_position()?,
            };
            std::io::copy(&mut item, &mut data)?;
            additions.push((path, entry));
        }
        if !whiteouts.is_empty() || !opaque_dirs.is_empty() {
            let hides = |p: &Path| {
                p.ancestors()
                    .any(|a| whiteouts.contains(a) || (a != p && opaque_dirs.contains(a)))
            };
            files.retain(|p, _| !hides(p));
            removed.extend(
                lower
                    .nodes
                    .keys()
                    .filter(|p| hides(p) && !skip(p) && !protected.contains(p.as_path()))
                    .cloned(),
            );
        }
        for (path, entry) in additions {
            let entry = if entry.header.entry_type().is_hard_link() {
                let target = clean(entry.link.as_deref().context("missing hardlink target")?)?;
                files
                    .get(&target)
                    .context("snapshot hardlink target outside build layer")?
                    .clone()
            } else {
                Rc::new(entry)
            };
            if skip(&path) {
                // A later visible hardlink may need this payload.
                files.insert(path, entry);
                continue;
            }
            if !entry.header.entry_type().is_dir() {
                if protected.contains(path.as_path()) {
                    continue;
                }
                if files
                    .get(&path)
                    .is_some_and(|e| e.header.entry_type().is_dir())
                {
                    files.retain(|p, _| !p.starts_with(&path));
                }
                if lower.is_dir(&path) {
                    removed.extend(lower.nodes.keys().filter(|p| p.starts_with(&path)).cloned());
                }
            }
            for parent in path.ancestors().skip(1) {
                if parent.as_os_str().is_empty()
                    || files.contains_key(parent)
                    || (lower.is_dir(parent) && !removed.contains(parent))
                {
                    break;
                }
                files.insert(parent.to_owned(), Rc::new(directory()));
            }
            files.insert(path, entry);
        }
    }
    store.make_layer(level, data.stream_position()?, |tar| {
        for path in &removed {
            if path.parent().is_some_and(|p| removed.contains(p)) {
                continue;
            }
            let mut name = OsString::from(".wh.");
            name.push(path.file_name().unwrap());
            let mut h = directory().header;
            h.set_entry_type(tar::EntryType::Regular);
            h.set_mode(0);
            tar.append_data(&mut h, path.with_file_name(name), std::io::empty())?;
        }
        let mut links = BTreeMap::new();
        for (path, entry) in &files {
            if skip(path) {
                continue;
            }
            let mut h = entry.header.clone();
            metadata::emit(tar, &entry.attrs)?;
            if let Some(target) = &entry.link {
                tar.append_link(&mut h, path, target)?;
            } else if h.entry_type().is_file()
                && let Some(first) = links.insert(Rc::as_ptr(entry), path)
            {
                h.set_entry_type(tar::EntryType::Link);
                h.set_size(0);
                tar.append_link(&mut h, path, first)?;
            } else {
                data.seek(SeekFrom::Start(entry.offset))?;
                let size = h.size()?;
                tar.append_data(&mut h, path, (&mut data).take(size))?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::Platform;

    #[test]
    fn whiteouts_only_hide_lower_paths_and_respect_ignored_descendants() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::locked_in(dir.path(), false)?;
        let layer = |paths: &[&str]| {
            store.make_layer(None, 0, |tar| {
                for path in paths {
                    let mut h = directory().header;
                    h.set_entry_type(tar::EntryType::Regular);
                    tar.append_data(&mut h, path, std::io::empty())?;
                }
                Ok(())
            })
        };
        let mut image = Image::empty(&Platform::host()?);
        image.append(&layer(&["a/keep", "a/remove", "b/old", "gone", "ignored"])?);
        image.history("base", false)?;
        image.source_layers = 1;
        image.append(&layer(&["transient", "b/temporary", "a/new"])?);
        image.history("first", false)?;
        image.append(&layer(&[
            "b/new",
            "b/.wh..wh..opq",
            ".wh.a",
            ".wh.gone",
            ".wh.transient",
            ".wh.ignored",
        ])?);
        image.history("second", false)?;
        project(
            &store,
            &mut image,
            true,
            &["a/keep".into(), "ignored".into()],
            None,
        )?;
        assert_eq!(image.layers.len(), 2);
        let names = tar::Archive::new(store.reader(&image.layers[1])?)
            .entries()?
            .map(|e| Ok(e?.path()?.into_owned()))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            names,
            ["a/.wh.remove", "b/.wh.old", ".wh.gone", "b/new"].map(PathBuf::from)
        );
        let result = Catalog::load(&store, &image)?;
        for p in ["a/keep", "b/new", "ignored"] {
            assert!(result.exists(Path::new(p)));
        }
        for p in [
            "a/remove",
            "b/old",
            "transient",
            "gone",
            "a/new",
            "b/temporary",
        ] {
            assert!(!result.exists(Path::new(p)));
        }
        Ok(())
    }
}
