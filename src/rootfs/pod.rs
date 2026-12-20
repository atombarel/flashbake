//! Prepare seekable layers without touching the job root. A cache hit can
//! cancel this work. Only the RUN owner may install a completed plan.
use super::*;
use crate::runtime::snapshot::Snapshot;
use sha2::{Digest, Sha256};
use std::{
    io::{Seek, Write},
    os::unix::fs::{FileExt, PermissionsExt, lchown, symlink},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

struct Indexed {
    file: fs::File,
    changes: Changes,
    ranges: HashMap<PathBuf, (u64, u64)>,
    links: HashMap<PathBuf, PathBuf>,
}
struct Slot {
    layer: Descriptor,
    diff: String,
    data: OnceLock<Option<Indexed>>,
}

struct Plan {
    slots: Vec<Slot>,
    cancel: AtomicBool,
    remaining: AtomicU64,
}
static ACTIVE: Mutex<Option<Arc<Plan>>> = Mutex::new(None);
pub(crate) struct Preparation(Option<std::thread::JoinHandle<()>>);

impl Drop for Preparation {
    fn drop(&mut self) {
        if let Some(plan) = ACTIVE.lock().unwrap().take() {
            plan.cancel.store(true, Ordering::Relaxed);
        }
        // A cancelled reader must release its store lease before returning.
        if let Some(worker) = self.0.take() {
            let _ = worker.join();
        }
    }
}

fn slots(image: &Image) -> Vec<Slot> {
    image
        .layers
        .iter()
        .enumerate()
        .map(|(i, d)| Slot {
            layer: d.clone(),
            diff: image.config["rootfs"]["diff_ids"][i]
                .as_str()
                .unwrap_or_default()
                .into(),
            data: OnceLock::new(),
        })
        .collect()
}

pub(crate) fn prepare(store: &Store, image: &Image) -> Option<Preparation> {
    if !crate::runtime::use_pod() || !image.layers.iter().any(|d| d.size >= 16 << 20) {
        return None;
    }
    let mut active = ACTIVE.lock().unwrap();
    if active.is_some() {
        return None;
    }
    let stat = nix::sys::statvfs::statvfs(store.root.as_path()).ok()?;
    let limit = (stat.blocks_available().saturating_mul(stat.fragment_size()) / 4).min(2 << 30);
    let total = image
        .layers
        .iter()
        .fold(0u64, |n, d| n.saturating_add(d.size));
    if total.saturating_mul(4) > limit {
        return None;
    }
    let plan = Arc::new(Plan {
        slots: slots(image),
        cancel: AtomicBool::new(false),
        remaining: AtomicU64::new(limit),
    });
    let worker = plan.clone();
    let store = store.clone();
    let thread = std::thread::Builder::new()
        .spawn(move || {
            let _elapsed = crate::timing::start("prepare pod layers");
            let _ = crate::parallel::try_for_each(
                worker.slots.iter(),
                crate::parallel::cores().min(4),
                |slot| {
                    worker.get(&store, slot);
                    Ok(())
                },
            );
        })
        .ok()?;
    *active = Some(plan);
    Some(Preparation(Some(thread)))
}

// A preparation started by the first RUN miss. It lives until the solve ends,
// like the eager one owned by the frontend plan.
static DEFERRED: Mutex<Option<Preparation>> = Mutex::new(None);

/// Start decoding large layers once a RUN actually misses the cache, so a
/// fully cached solve never decompresses its base. At most one plan runs.
pub(crate) fn defer(store: &Store, image: &Image) {
    if ACTIVE.lock().unwrap().is_some() {
        return;
    }
    let mut slot = DEFERRED.lock().unwrap();
    if slot.is_none() {
        *slot = prepare(store, image);
    }
}

/// Cancel and join a deferred preparation at the end of a solve.
pub(crate) fn finish() {
    let preparation = DEFERRED.lock().unwrap().take();
    drop(preparation);
}

impl Plan {
    fn get<'a>(&self, store: &Store, slot: &'a Slot) -> Option<&'a Indexed> {
        slot.data
            .get_or_init(|| index(store, slot, self).ok())
            .as_ref()
    }
}

// Catalog and RUN share a single decode, including on cold jobs.
pub(super) fn prepared(store: &Store, d: &Descriptor) -> Option<Changes> {
    let plan = ACTIVE.lock().unwrap().clone()?;
    let slot = plan.slots.iter().find(|s| s.layer == *d)?;
    Some(plan.get(store, slot)?.changes.clone())
}

fn check(plan: &Plan) -> Result<()> {
    ensure!(!plan.cancel.load(Ordering::Relaxed), "cancelled");
    Ok(())
}

fn source(store: &Store, slot: &Slot, plan: &Plan) -> Result<fs::File> {
    let d = &slot.layer;
    let dir = store.root.join("work");
    let path = dir.join(format!("pod-{}", d.snapshot_id()?));
    let expected = crate::store::hex_digest(&slot.diff)?;
    let mut buffer = vec![0; 256 * 1024];
    // Never use a store offset or raw tar from a previous job without
    // verifying the full uncompressed OCI digest on the same descriptor.
    if let Ok(mut file) = fs::File::open(&path)
        && file.metadata()?.len() <= 2 << 30
        && file.metadata()?.is_file()
    {
        let mut hash = Sha256::new();
        loop {
            check(plan)?;
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        if hex::encode(hash.finalize()) == expected {
            file.rewind()?;
            return Ok(file);
        }
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    let mut reader = store.reader(d)?;
    let mut hash = Sha256::new();

    loop {
        check(plan)?;
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        plan.remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(n as u64)
            })
            .map_err(|_| anyhow::anyhow!("pod layer preparation budget exhausted"))?;
        hash.update(&buffer[..n]);
        tmp.write_all(&buffer[..n])?;
    }
    ensure!(
        hex::encode(hash.finalize()) == expected,
        "incorrect layer diff ID"
    );
    tmp.rewind()?;
    if d.size >= 2 << 20 {
        Ok(tmp.persist(path)?)
    } else {
        Ok(tmp.into_file())
    }
}

fn index(store: &Store, slot: &Slot, plan: &Plan) -> Result<Indexed> {
    check(plan)?;
    let mut file = source(store, slot, plan)?;
    let len = file.metadata()?.len();
    let mut tar = tar::Archive::new(&mut file);
    let mut changes = Changes::default();
    let mut ranges = HashMap::new();
    let mut links = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for entry in tar.entries_with_seek()? {
        check(plan)?;
        let mut entry = entry?;
        let path = clean(&entry.path()?)?;
        if path.as_os_str().is_empty() || slot.layer.internal_entry(&path) {
            continue;
        }
        let kind = entry.header().entry_type();
        ensure!(seen.insert(path.clone()), "duplicate path");
        if kind.is_file() {
            let offset = entry.raw_file_position();
            ensure!(
                offset <= len && entry.size() <= len - offset,
                "truncated layer"
            );
            ranges.insert(path.clone(), (offset, entry.size()));
        } else if kind.is_hard_link() {
            let target = clean(&entry.link_name()?.context("empty hardlink")?)?;
            ensure!(ranges.contains_key(&target), "complex hardlink");
            links.insert(path.clone(), target);
        } else {
            ensure!(kind.is_dir() || kind.is_symlink(), "special file");
        }
        let attrs = crate::metadata::pax(&mut entry)?;
        ensure!(
            !attrs.keys().any(|k| k.starts_with("system.posix_acl")),
            "ordered ACL"
        );
        changes.record(path, &mut entry, None, attrs)?;
    }
    Ok(Indexed {
        file,
        changes,
        ranges,
        links,
    })
}
fn copy(src: &fs::File, dst: &mut fs::File, mut offset: u64, mut remaining: u64) -> Result<()> {
    use std::os::fd::AsRawFd;
    while remaining > 0 {
        let mut pos = i64::try_from(offset)?;
        // SAFETY: descriptors remain live and pos points to a local offset.
        let n = unsafe {
            nix::libc::copy_file_range(
                src.as_raw_fd(),
                &mut pos,
                dst.as_raw_fd(),
                std::ptr::null_mut(),
                remaining as usize,
                0,
            )
        };
        if n <= 0 {
            break;
        }
        remaining -= n as u64;
        offset += n as u64;
    }
    if remaining == 0 {
        return Ok(());
    }
    let mut buf = [0; 65536];
    while remaining > 0 {
        let n = remaining.min(buf.len() as u64) as usize;
        src.read_exact_at(&mut buf[..n], offset)?;
        dst.write_all(&buf[..n])?;
        offset += n as u64;
        remaining -= n as u64;
    }
    Ok(())
}

// Fold whiteouts before entries in each layer. Ambiguous replacements
// go through the streaming extractor, before any fast-path writes.
type Winner<'a> = (&'a Indexed, &'a Node, &'a FileInfo);
fn winners<'a>(
    layers: &[&'a Indexed],
    excluded: &[PathBuf],
) -> Option<HashMap<&'a Path, Winner<'a>>> {
    let mut paths: HashMap<&Path, Winner> = HashMap::new();
    const IMPLICIT: FileInfo = FileInfo {
        uid: 0,
        gid: 0,
        mode: 0o755,
        mtime: 0,
    };
    for &layer in layers {
        for (p, n, _) in &layer.changes.entries {
            if matches!(n, Node::Opaque | Node::Whiteout) {
                paths.retain(|name, _| {
                    !name.starts_with(p) || (*name == p && matches!(n, Node::Opaque))
                });
            }
        }
        for (p, n, info) in &layer.changes.entries {
            if matches!(n, Node::Opaque | Node::Whiteout)
                || excluded
                    .iter()
                    .any(|e| p.starts_with(e) || (!matches!(n, Node::Dir) && e.starts_with(p)))
            {
                continue;
            }
            // A later whiteout can remove the last child of an implicit
            // directory. The directory itself must still exist.
            for parent in p
                .ancestors()
                .skip(1)
                .take_while(|p| !p.as_os_str().is_empty())
            {
                if let Some((_, node, _)) = paths.get(parent) {
                    if !matches!(node, Node::Dir) {
                        return None;
                    }
                    break;
                }
                paths.insert(parent, (layer, &Node::Dir, &IMPLICIT));
            }
            if let Some((_, prev, _)) = paths.insert(p, (layer, n, info))
                && matches!(prev, Node::Dir) != matches!(n, Node::Dir)
            {
                return None;
            }
        }
    }
    for (p, (layer, _, _)) in &paths {
        if p.ancestors().skip(1).any(|a| {
            paths
                .get(a)
                .is_some_and(|(_, n, _)| !matches!(n, Node::Dir))
        }) {
            return None;
        }
        if let Some(target) = layer.links.get(*p)
            && !std::ptr::eq(paths.get(target.as_path())?.0, *layer)
        {
            return None;
        }
    }
    Some(paths)
}

pub(crate) fn install(
    store: &Store,
    image: &Image,
    excluded: &[PathBuf],
) -> Result<Option<Snapshot>> {
    let Some(plan) = ACTIVE.lock().unwrap().clone() else {
        return Ok(None);
    };
    if plan.slots.len() > image.layers.len()
        || !plan
            .slots
            .iter()
            .zip(&image.layers)
            .all(|(s, d)| s.layer == *d)
    {
        return Ok(None);
    }
    let extra = slots(image);
    let Some(layers) = plan
        .slots
        .iter()
        .chain(&extra[plan.slots.len()..])
        .map(|s| plan.get(store, s))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let Some(paths) = winners(&layers, excluded) else {
        return Ok(None);
    };
    let _elapsed = crate::timing::start("install flattened pod layers");
    let root = Path::new("/");
    // The wipe leaves only protected ancestors. Capture them before adding
    // image entries so even an implicit mount parent has a baseline.
    let mut state = Snapshot::default();
    for protected in excluded {
        for p in protected
            .ancestors()
            .skip(1)
            .take_while(|p| !p.as_os_str().is_empty())
        {
            if root.join(p).try_exists()? {
                state.restored(p)?;
            }
        }
    }
    let mut dirs = Directories::default();
    let mut leaves = Vec::new();
    let mut directories = Vec::new();
    let mut links = Vec::new();
    for (p, (layer, node, info)) in paths {
        dirs.ensure_parent(root, p)?;
        if let Some(target) = layer.links.get(p) {
            links.push((p, target));
        } else if matches!(node, Node::Dir) {
            fs::create_dir_all(root.join(p))?;
            directories.push((p, layer, node, info));
        } else {
            leaves.push((p, layer, node, info, None));
        }
    }
    // Keep adjacent reads together and avoid interleaving unrelated directories.
    leaves.sort_unstable_by_key(|(p, layer, ..)| {
        (
            std::ptr::from_ref(*layer),
            layer.ranges.get(*p).map(|r| r.0),
        )
    });
    let install =
        |p: &Path, layer: &Indexed, node: &Node, info: &FileInfo| -> Result<fs::Metadata> {
            let path = root.join(p);
            match node {
                Node::File => {
                    let (offset, len) = *layer.ranges.get(p).context("missing indexed file")?;
                    copy(&layer.file, &mut fs::File::create_new(&path)?, offset, len)?;
                }
                Node::Link(target) => symlink(target, &path)?,
                Node::Dir => (),
                _ => unreachable!(),
            }
            if info.uid != 0 || info.gid != 0 || matches!(node, Node::Dir) {
                lchown(&path, Some(info.uid), Some(info.gid))?;
            }
            if !matches!(node, Node::Link(_)) {
                fs::set_permissions(&path, fs::Permissions::from_mode(info.mode))?;
            }
            restore_time(&path, info.mtime)?;
            if let Some(attrs) = layer.changes.attrs.get(p) {
                crate::metadata::restore(&path, attrs, true)?;
            }
            Ok(fs::symlink_metadata(&path)?)
        };
    crate::parallel::try_for_each(
        leaves.chunks_mut(32),
        crate::parallel::cores().min(4),
        |batch| {
            for (p, layer, node, info, meta) in batch {
                *meta = Some(install(p, layer, node, info)?);
            }
            Ok(())
        },
    )?;
    for (p, _, _, _, meta) in leaves {
        state.record(p, &meta.unwrap());
    }
    for (p, target) in links {
        fs::hard_link(root.join(target), root.join(p))?;
        state.restored(target)?;
        state.restored(p)?;
    }
    for (p, layer, node, info) in directories {
        dirs.0.remove(p);
        state.record(p, &install(p, layer, node, info)?);
    }
    for p in dirs.0.keys() {
        state.restored(p)?;
    }
    Ok(Some(state))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(entries: &[(&str, Node)]) -> Indexed {
        let mut changes = Changes::default();
        for (path, node) in entries {
            changes
                .add(
                    PathBuf::from(path),
                    node.clone(),
                    FileInfo {
                        uid: 42,
                        gid: 17,
                        mode: 0o640,
                        mtime: 9,
                    },
                    &Default::default(),
                )
                .unwrap();
        }
        Indexed {
            file: tempfile::tempfile().unwrap(),
            changes,
            ranges: HashMap::new(),
            links: HashMap::new(),
        }
    }

    #[test]
    fn whiteouts_only_mask_lower_entries_and_keep_implicit_directories() {
        let a = layer(&[
            ("a/x", Node::File),
            ("b/y", Node::File),
            ("c/z", Node::File),
        ]);
        let b = layer(&[
            ("a/y", Node::File),
            ("a/.wh..wh..opq", Node::File),
            ("b/.wh.y", Node::File),
            ("c/z", Node::File),
            ("c/.wh.z", Node::File),
        ]);
        let paths = winners(&[&a, &b], &[]).unwrap();
        assert!(!paths.contains_key(Path::new("a/x")));
        assert!(!paths.contains_key(Path::new("b/y")));
        assert!(matches!(paths[Path::new("b")].1, Node::Dir));
        assert!(std::ptr::eq(paths[Path::new("c/z")].0, &b));
        assert!(paths.contains_key(Path::new("a/y")));
    }

    #[test]
    fn overwritten_or_protected_hardlink_sources_require_ordered_unpack() {
        let mut a = layer(&[("src", Node::File), ("dst", Node::File)]);
        a.links.insert("dst".into(), "src".into());
        let b = layer(&[("src", Node::File)]);
        assert!(winners(&[&a], &[]).is_some());
        assert!(winners(&[&a, &b], &[]).is_none());
        assert!(winners(&[&a], &["src".into()]).is_none());
    }

    #[test]
    fn never_install_leaves_through_symlinks_or_over_mounts() {
        let a = layer(&[
            ("dir", Node::Link("target".into())),
            ("dir/file", Node::File),
        ]);
        assert!(winners(&[&a], &[]).is_none());
        let b = layer(&[
            ("etc", Node::Link("elsewhere".into())),
            ("flashbake/bin/sh", Node::File),
        ]);
        assert!(
            winners(&[&b], &["etc/hosts".into(), "flashbake".into()])
                .unwrap()
                .is_empty()
        );
    }
}
