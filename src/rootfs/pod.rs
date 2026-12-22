//! Index base layers without touching the job root, then install them into /.
//! A cache hit can cancel the indexing. Only the RUN owner may install.
//!
//! The index pass decodes each layer once, while it downloads if possible. It
//! learns the entries and writes regular files under /flashbake, which is on
//! the same overlay as /. The install pass then only renames the files that
//! survive in the flattened image. No file is installed before its layer
//! matches its diff ID.
//!
//! Staged files are an optimization. Without enough space, on another
//! filesystem, or once a RUN could have touched them, the install pass decodes
//! the layer again and writes the surviving files straight from the decoder.
//! Neither path spools an uncompressed tar: the store usually lives on a
//! network volume, so that would cost a full extra write and read.
use super::*;
use crate::runtime::snapshot::Snapshot;
use sha2::{Digest, Sha256};
use std::{
    io::{BufReader, Write},
    os::{
        fd::AsFd,
        unix::fs::{FileExt, PermissionsExt, lchown, symlink},
    },
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};

struct Indexed {
    changes: Changes,
    // Regular files, which are the only entries whose data is streamed.
    files: std::collections::HashSet<PathBuf>,
    links: HashMap<PathBuf, PathBuf>,
    // A verified uncompressed tar left by an older version of this code.
    raw: Option<fs::File>,
    // Taken by the first install.
    staged: Mutex<Option<Staged>>,
}

/// A private directory on the filesystem of the job root.
struct Area {
    dir: tempfile::TempDir,
    // Cleared for good before a command runs.
    live: AtomicBool,
    left: AtomicU64,
    used: AtomicU64,
}

impl Area {
    // Leave most of the free space to the commands and other stages.
    fn open(root: &Path, parent: &Path) -> Option<Arc<Self>> {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(parent).ok()?;
        if !meta.is_dir() || meta.dev() != fs::metadata(root).ok()?.dev() {
            return None;
        }
        let stat = nix::sys::statvfs::statvfs(root).ok()?;
        let free = stat.blocks_available().saturating_mul(stat.fragment_size());
        Some(Arc::new(Self {
            dir: tempfile::Builder::new()
                .prefix(".stage-")
                .tempdir_in(parent)
                .ok()?,
            live: AtomicBool::new(true),
            left: AtomicU64::new(free / 4),
            used: AtomicU64::new(0),
        }))
    }

    fn live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    fn close(&self) {
        if self.live.swap(false, Ordering::AcqRel) {
            // A writer can race with the removal. Dropping the directory
            // removes what is left, and nothing reads it any more.
            let _ = fs::remove_dir_all(self.dir.path());
        }
    }
}

/// The regular files of one layer, complete with owner, mode, time and
/// attributes, under numeric names.
struct Staged {
    area: Arc<Area>,
    dir: tempfile::TempDir,
    names: HashMap<PathBuf, u64>,
}

impl Staged {
    fn new(area: &Arc<Area>) -> Option<Self> {
        if !area.live() {
            return None;
        }
        Some(Self {
            area: area.clone(),
            dir: tempfile::tempdir_in(area.dir.path()).ok()?,
            names: HashMap::new(),
        })
    }

    fn file(&self, id: u64) -> PathBuf {
        self.dir.path().join(id.to_string())
    }

    fn add(
        &mut self,
        path: &Path,
        entry: &mut tar::Entry<'_, impl Read>,
        attrs: &crate::metadata::Attributes,
        buffer: &mut Vec<u8>,
    ) -> Result<PathBuf> {
        let size = entry.size();
        let cost = size.saturating_add(4096);
        ensure!(self.area.live(), "staging closed");
        self.area
            .left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_sub(cost)
            })
            .map_err(|_| anyhow::anyhow!("staging full"))?;
        self.area.used.fetch_add(size, Ordering::Relaxed);
        let id = self.names.len() as u64;
        let target = self.file(id);
        let mut file = fs::File::create_new(&target)?;
        copy(entry, &mut file, size, buffer)?;
        drop(file);
        let info = FileInfo::read(entry.header())?;
        finish_entry(&target, &Node::File, &info, Some(attrs))?;
        self.names.insert(path.to_owned(), id);
        Ok(target)
    }
}

fn copy(
    input: &mut impl Read,
    file: &mut fs::File,
    mut left: u64,
    buffer: &mut Vec<u8>,
) -> Result<()> {
    buffer.resize(1 << 20, 0);
    while left > 0 {
        let n = left.min(buffer.len() as u64) as usize;
        input.read_exact(&mut buffer[..n])?;
        file.write_all(&buffer[..n])?;
        left -= n as u64;
    }
    Ok(())
}

struct Slot {
    layer: Descriptor,
    diff: String,
    data: OnceLock<Option<Indexed>>,
}

struct Plan {
    slots: Vec<Slot>,
    cancel: AtomicBool,
    area: Option<Arc<Area>>,
}
static ACTIVE: Mutex<Vec<Arc<Plan>>> = Mutex::new(Vec::new());

struct Preparation {
    plan: Arc<Plan>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Preparation {
    fn drop(&mut self) {
        ACTIVE
            .lock()
            .unwrap()
            .retain(|p| !Arc::ptr_eq(p, &self.plan));
        self.plan.cancel.store(true, Ordering::Relaxed);
        // A cancelled reader must release its store lease before returning.
        if let Some(worker) = self.worker.take() {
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

fn prepare(store: &Store, image: &Image, staged: bool) -> Option<Preparation> {
    if !crate::runtime::use_pod() || !image.layers.iter().any(|d| d.size >= 16 << 20) {
        return None;
    }
    let plan = Arc::new(Plan {
        slots: slots(image),
        cancel: AtomicBool::new(false),
        area: staged
            .then(|| Area::open(Path::new("/"), Path::new("/flashbake")))
            .flatten(),
    });
    let worker = plan.clone();
    // Downloads mostly wait for the network, even on a small machine.
    let threads = if image.layers.iter().any(|d| store.is_remote(d)) {
        crate::parallel::cores().max(4)
    } else {
        crate::parallel::cores()
    };
    let store = store.clone();
    let worker = std::thread::Builder::new()
        .spawn(move || {
            let _elapsed = crate::timing::start("prepare pod layers");
            // Each layer is one sequential decoder. Index all of them at once.
            let _ = crate::parallel::try_for_each(worker.slots.iter(), threads, |slot| {
                worker.get(&store, slot);
                Ok(())
            });
        })
        .ok()?;
    ACTIVE.lock().unwrap().push(plan.clone());
    Some(Preparation {
        plan,
        worker: Some(worker),
    })
}

// Started by the pull, by the frontend plan or by a RUN miss. They live until
// the solve ends.
static PREPARATIONS: Mutex<Vec<Preparation>> = Mutex::new(Vec::new());

/// Start decoding the large layers of a base that a RUN needs, unless a plan
/// already covers them. A fully cached solve never gets here. Stage files only
/// for the base that takes the root before any other command runs.
pub(crate) fn defer(store: &Store, image: &Image, staged: bool) {
    let mut preparations = PREPARATIONS.lock().unwrap();
    if active(image).is_none()
        && let Some(preparation) = prepare(store, image, staged)
    {
        preparations.push(preparation);
    }
}

fn active(image: &Image) -> Option<Arc<Plan>> {
    let covers = |plan: &&Arc<Plan>| {
        plan.slots.len() <= image.layers.len()
            && plan
                .slots
                .iter()
                .zip(&image.layers)
                .all(|(s, d)| s.layer == *d)
    };
    ACTIVE
        .lock()
        .unwrap()
        .iter()
        .filter(covers)
        .max_by_key(|p| p.slots.len())
        .cloned()
}

/// Wait until the plan of this image has downloaded and indexed its layers.
pub(crate) fn wait(store: &Store, image: &Image) {
    if let Some(plan) = active(image) {
        for slot in &plan.slots {
            plan.get(store, slot);
        }
    }
}

/// Index a base while it downloads. If a layer is still missing afterwards,
/// drop the plan so that another attempt or another mirror starts afresh.
pub(crate) fn prefetch(store: &Store, image: &Image, staged: bool) {
    defer(store, image, staged);
    wait(store, image);
    if image.layers.iter().any(|d| store.is_remote(d))
        && let Some(plan) = active(image)
    {
        let mut preparations = PREPARATIONS.lock().unwrap();
        if let Some(i) = preparations
            .iter()
            .position(|p| Arc::ptr_eq(&p.plan, &plan))
        {
            let failed = preparations.swap_remove(i);
            drop(preparations);
            drop(failed);
        }
    }
}

/// Bytes already staged for an install of this image. Files staged for any
/// other image are removed: the coming RUN would invalidate them.
pub(crate) fn reserve(image: &Image) -> u64 {
    let plan = active(image);
    let plans = ACTIVE.lock().unwrap().clone();
    for other in plans {
        if plan.as_ref().is_none_or(|p| !Arc::ptr_eq(p, &other))
            && let Some(area) = &other.area
        {
            area.close();
        }
    }
    plan.as_ref()
        .and_then(|p| p.area.as_ref())
        .filter(|a| a.live())
        .map_or(0, |a| a.used.load(Ordering::Relaxed))
}

/// Remove staged files and never use them again. This must happen before a
/// command starts, since a RUN can modify anything under /flashbake.
pub(crate) fn unstage() {
    let plans = ACTIVE.lock().unwrap().clone();
    for area in plans.iter().filter_map(|p| p.area.as_ref()) {
        area.close();
    }
}

/// Cancel and join every preparation at the end of a solve.
pub(crate) fn finish() {
    let preparations = std::mem::take(&mut *PREPARATIONS.lock().unwrap());
    for preparation in &preparations {
        preparation.plan.cancel.store(true, Ordering::Relaxed);
    }
    drop(preparations);
}

impl Plan {
    fn get<'a>(&self, store: &Store, slot: &'a Slot) -> Option<&'a Indexed> {
        slot.data
            .get_or_init(|| index(store, slot, &self.cancel, self.area.as_ref()).ok())
            .as_ref()
    }
}

// Catalog and RUN share a single decode, including on cold jobs.
pub(super) fn prepared(store: &Store, d: &Descriptor) -> Option<Changes> {
    let plans = ACTIVE.lock().unwrap().clone();
    let (plan, slot) = plans
        .iter()
        .find_map(|p| Some((p, p.slots.iter().find(|s| s.layer == *d)?)))?;
    Some(plan.get(store, slot)?.changes.clone())
}

fn check(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
    Ok(())
}

struct Hashing<R> {
    inner: R,
    hash: Sha256,
}
impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

// Positional reads leave the shared descriptor offset alone.
struct At<'a>(&'a fs::File, u64);
impl Read for At<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read_at(buf, self.1)?;
        self.1 += n as u64;
        Ok(n)
    }
}

// Like Store::reader, but keeps the blob descriptor for page cache advice.
fn decoder(store: &Store, d: &Descriptor) -> Result<(Box<dyn Read + Send>, fs::File)> {
    let file = fs::File::open(store.path(d)?)?;
    Ok((decode(d, file.try_clone()?)?, file))
}

fn decode(d: &Descriptor, input: impl Read + Send + 'static) -> Result<Box<dyn Read + Send>> {
    let reader = BufReader::with_capacity(256 * 1024, input);
    Ok(if d.media_type.ends_with("gzip") {
        Box::new(flate2::bufread::MultiGzDecoder::new(reader))
    } else if d.media_type.ends_with("zstd") {
        Box::new(zstd::Decoder::with_buffer(reader)?)
    } else {
        ensure!(
            d.media_type.ends_with(".tar"),
            "unsupported layer format {}",
            d.media_type
        );
        Box::new(reader)
    })
}

// Clean blob pages are reclaimable, but they still count towards the job's
// cgroup peak. Nothing reads a base blob again after it is installed.
fn release(file: &fs::File) {
    use nix::fcntl::{PosixFadviseAdvice, posix_fadvise};
    let _ = posix_fadvise(file.as_fd(), 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED);
}

// Parse one layer and hash every byte of it, including the tar padding.
// Losing the staged files is never an error.
fn scan(
    reader: impl Read,
    layer: &Descriptor,
    cancel: &AtomicBool,
    mut staged: Option<Staged>,
) -> Result<(Indexed, String)> {
    let mut buffer = Vec::new();
    let mut tar = tar::Archive::new(Hashing {
        inner: reader,
        hash: Sha256::new(),
    });
    let mut changes = Changes::default();
    let mut files = std::collections::HashSet::new();
    let mut links = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for entry in tar.entries()? {
        check(cancel)?;
        let mut entry = entry?;
        let path = clean(&entry.path()?)?;
        if path.as_os_str().is_empty() || layer.internal_entry(&path) {
            continue;
        }
        let kind = entry.header().entry_type();
        ensure!(seen.insert(path.clone()), "duplicate path");
        if kind.is_file() {
            files.insert(path.clone());
        } else if kind.is_hard_link() {
            let target = clean(&entry.link_name()?.context("empty hardlink")?)?;
            ensure!(files.contains(&target), "complex hardlink");
            links.insert(path.clone(), target);
        } else {
            ensure!(kind.is_dir() || kind.is_symlink(), "special file");
        }
        let attrs = crate::metadata::pax(&mut entry)?;
        ensure!(
            !attrs.keys().any(|k| k.starts_with("system.posix_acl")),
            "ordered ACL"
        );
        let whiteout = path
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(b".wh."));
        let mut unpacked = None;
        if kind.is_file()
            && !whiteout
            && let Some(files) = &mut staged
        {
            match files.add(&path, &mut entry, &attrs, &mut buffer) {
                Ok(target) => unpacked = Some(target),
                Err(e) => {
                    // The entry may be partly consumed, and the catalog
                    // needs the whole account file.
                    if changes.account(&path).is_some() {
                        return Err(e);
                    }
                    staged = None;
                }
            }
        }
        changes.record(path, &mut entry, unpacked.as_deref(), attrs)?;
    }
    let mut rest = tar.into_inner();
    std::io::copy(&mut rest, &mut std::io::sink())?;
    let indexed = Indexed {
        changes,
        files,
        links,
        raw: None,
        staged: Mutex::new(staged),
    };
    Ok((indexed, hex::encode(rest.hash.finalize())))
}

fn index(
    store: &Store,
    slot: &Slot,
    cancel: &AtomicBool,
    area: Option<&Arc<Area>>,
) -> Result<Indexed> {
    check(cancel)?;
    let d = &slot.layer;
    let expected = crate::store::hex_digest(&slot.diff)?;
    // Older versions persisted raw tars here. Never use one from a previous
    // job without verifying the full uncompressed OCI digest. The verified
    // descriptor stays open, so a later replacement cannot change its bytes.
    let legacy = store
        .root
        .join("work")
        .join(format!("pod-{}", d.snapshot_id()?));
    if let Ok(file) = fs::File::open(&legacy)
        && let Ok(meta) = file.metadata()
        && meta.is_file()
        && meta.len() <= 2 << 30
    {
        let reader = BufReader::with_capacity(256 * 1024, At(&file, 0));
        match scan(reader, d, cancel, None) {
            Ok((mut indexed, digest)) if digest == expected => {
                indexed.raw = Some(file);
                return Ok(indexed);
            }
            _ => {
                check(cancel)?;
                let _ = fs::remove_file(&legacy);
            }
        }
    }
    let pass = |reader, staged| {
        let (indexed, digest) = scan(reader, d, cancel, staged)?;
        ensure!(digest == expected, "incorrect layer diff ID");
        Ok(indexed)
    };
    let stage = || area.and_then(Staged::new);
    if let Some(indexed) = store.stream(d, |input| pass(decode(d, input)?, stage()))? {
        return Ok(indexed);
    }
    check(cancel)?;
    match pass(decoder(store, d)?.0, stage()) {
        // The staging area may have closed or filled up inside an account file.
        Err(_)
            if area
                .is_some_and(|a| !a.live() || a.left.load(Ordering::Relaxed) < ACCOUNT_LIMIT)
                && !cancel.load(Ordering::Relaxed) =>
        {
            pass(decoder(store, d)?.0, None)
        }
        result => result,
    }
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
    let Some(plan) = active(image) else {
        return Ok(None);
    };
    let extra = slots(image);
    let slots: Vec<&Slot> = plan
        .slots
        .iter()
        .chain(&extra[plan.slots.len()..])
        .collect();
    let Some(layers) = slots
        .iter()
        .map(|s| plan.get(store, s))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let _elapsed = crate::timing::start("install flattened pod layers");
    place(Some(store), Path::new("/"), &slots, &layers, excluded)
}

// Apply ownership, mode, time and attributes in this order: chown clears
// setuid bits and file capabilities.
fn finish_entry(
    path: &Path,
    node: &Node,
    info: &FileInfo,
    attrs: Option<&crate::metadata::Attributes>,
) -> Result<fs::Metadata> {
    if info.uid != 0 || info.gid != 0 || matches!(node, Node::Dir) {
        lchown(path, Some(info.uid), Some(info.gid))?;
    }
    if !matches!(node, Node::Link(_)) {
        fs::set_permissions(path, fs::Permissions::from_mode(info.mode))?;
    }
    restore_time(path, info.mtime)?;
    if let Some(attrs) = attrs {
        crate::metadata::restore(path, attrs, true)?;
    }
    Ok(fs::symlink_metadata(path)?)
}

// Small files are handed to writer threads so a decoder never waits on
// metadata syscalls. Larger files are written by the decoder in blocks.
// This bounds queued data to QUEUE * INLINE bytes.
const INLINE: u64 = 128 * 1024;
const QUEUE: usize = 256;
struct Job<'a> {
    path: &'a Path,
    info: &'a FileInfo,
    attrs: Option<&'a crate::metadata::Attributes>,
    data: Vec<u8>,
}
type Installed<'a> = Vec<(&'a Path, fs::Metadata)>;

// Decode one layer and write only the regular files it wins. The index pass
// verified these bytes, and tar order is fixed, so every wanted file appears.
#[allow(clippy::too_many_arguments)]
fn stream<'a>(
    store: Option<&Store>,
    root: &Path,
    slot: &Slot,
    layer: &'a Indexed,
    wanted: &HashMap<&'a Path, &'a FileInfo>,
    queue: &mpsc::SyncSender<Job<'a>>,
    failed: &AtomicBool,
) -> Result<Installed<'a>> {
    let mut blob = None;
    let reader: Box<dyn Read + Send + '_> = match &layer.raw {
        Some(file) => Box::new(BufReader::with_capacity(256 * 1024, At(file, 0))),
        None => {
            let (reader, file) = decoder(store.context("missing store")?, &slot.layer)?;
            blob = Some(file);
            reader
        }
    };
    let mut tar = tar::Archive::new(reader);
    let mut left = wanted.len();
    let mut buffer = Vec::new();
    let mut installed = Vec::new();
    for entry in tar.entries()? {
        // Trailing directories, symlinks and overwritten files need no decode.
        if left == 0 {
            break;
        }
        ensure!(!failed.load(Ordering::Relaxed), "pod install failed");
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = clean(&entry.path()?)?;
        let Some((&path, &info)) = wanted.get_key_value(path.as_path()) else {
            continue;
        };
        left -= 1;
        let attrs = layer.changes.attrs.get(path);
        let size = entry.size();
        if size < INLINE {
            let mut data = Vec::with_capacity(size as usize);
            entry.read_to_end(&mut data)?;
            ensure!(data.len() as u64 == size, "truncated layer");
            queue
                .send(Job {
                    path,
                    info,
                    attrs,
                    data,
                })
                .map_err(|_| anyhow::anyhow!("pod writers stopped"))?;
            continue;
        }
        let target = root.join(path);
        let mut file = fs::File::create_new(&target)?;
        copy(&mut entry, &mut file, size, &mut buffer)?;
        drop(file);
        installed.push((path, finish_entry(&target, &Node::File, info, attrs)?));
    }
    ensure!(
        left == 0,
        "layer {} changed after indexing",
        slot.layer.digest
    );
    if let Some(blob) = blob {
        release(&blob);
    }
    Ok(installed)
}

// Move the surviving files of one layer into place. A rename changes ctime, so
// sample the metadata afterwards.
fn adopt<'a>(
    root: &Path,
    layer: &'a Indexed,
    staged: &Staged,
    wanted: HashMap<&'a Path, &'a FileInfo>,
) -> Result<Installed<'a>> {
    let mut wanted: Vec<_> = wanted.into_iter().collect();
    wanted.sort_unstable_by_key(|(p, _)| *p);
    let installed = Mutex::new(Vec::with_capacity(wanted.len()));
    crate::parallel::try_for_each(wanted.chunks(256), crate::parallel::cores(), |batch| {
        let mut done = Vec::with_capacity(batch.len());
        for (path, info) in batch {
            let id = staged.names.get(*path).context("missing staged file")?;
            let (source, target) = (staged.file(*id), root.join(path));
            let meta = match fs::rename(&source, &target) {
                Ok(()) => fs::symlink_metadata(&target)?,
                Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                    fs::copy(&source, &target)?;
                    finish_entry(&target, &Node::File, info, layer.changes.attrs.get(*path))?
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("installing /{}", path.display()));
                }
            };
            done.push((*path, meta));
        }
        installed.lock().unwrap().extend(done);
        Ok(())
    })?;
    Ok(installed.into_inner().unwrap())
}

// Write every surviving regular file. Layers decode in parallel: winners
// are unique per path and directories already exist.
fn files<'a>(
    store: Option<&Store>,
    root: &Path,
    work: Vec<(&Slot, &'a Indexed, HashMap<&'a Path, &'a FileInfo>)>,
) -> Result<Installed<'a>> {
    if work.is_empty() {
        return Ok(Vec::new());
    }
    let threads = crate::parallel::cores();
    let failed = AtomicBool::new(false);
    let (tx, rx) = mpsc::sync_channel::<Job<'a>>(QUEUE);
    let rx = Mutex::new(rx);
    std::thread::scope(|scope| {
        let mut writers = Vec::with_capacity(threads);
        for _ in 0..threads {
            writers.push(scope.spawn(|| -> Result<Installed<'a>> {
                let mut installed = Vec::new();
                loop {
                    let job = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok(job) = job else {
                        return Ok(installed);
                    };
                    if failed.load(Ordering::Relaxed) {
                        continue;
                    }
                    let target = root.join(job.path);
                    let result = fs::File::create_new(&target)
                        .and_then(|mut f| f.write_all(&job.data))
                        .map_err(anyhow::Error::from)
                        .and_then(|()| finish_entry(&target, &Node::File, job.info, job.attrs))
                        .with_context(|| format!("installing /{}", job.path.display()));
                    match result {
                        Ok(meta) => installed.push((job.path, meta)),
                        Err(e) => {
                            failed.store(true, Ordering::Relaxed);
                            return Err(e);
                        }
                    }
                }
            }));
        }
        let decoded = Mutex::new(Vec::new());
        let result =
            crate::parallel::try_for_each(work.into_iter(), threads, |(slot, layer, wanted)| {
                let installed = stream(store, root, slot, layer, &wanted, &tx, &failed)
                    .inspect_err(|_| failed.store(true, Ordering::Relaxed))
                    .with_context(|| format!("installing {}", slot.layer.digest))?;
                decoded.lock().unwrap().extend(installed);
                Ok(())
            });
        drop(tx);
        // Prefer the writer's error over the decoder that noticed it.
        let mut installed = decoded.into_inner().unwrap();
        let mut written = Ok(());
        for writer in writers {
            match writer.join() {
                Ok(Ok(done)) => installed.extend(done),
                Ok(Err(e)) => written = written.and(Err(e)),
                Err(_) => written = written.and(Err(anyhow::anyhow!("pod writer panicked"))),
            }
        }
        written.and(result)?;
        Ok(installed)
    })
}

fn place(
    store: Option<&Store>,
    root: &Path,
    slots: &[&Slot],
    layers: &[&Indexed],
    excluded: &[PathBuf],
) -> Result<Option<Snapshot>> {
    let Some(paths) = winners(layers, excluded) else {
        return Ok(None);
    };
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
                state.restored_at(root, p)?;
            }
        }
    }
    let mut dirs = Directories::default();
    let mut regular: Vec<HashMap<&Path, &FileInfo>> = vec![HashMap::new(); layers.len()];
    let mut symlinks = Vec::new();
    let mut directories = Vec::new();
    let mut links = Vec::new();
    // Parents before children, so the directory tree exists before any
    // leaf is written from another thread.
    let mut sorted: Vec<_> = paths.into_iter().collect();
    sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));
    for (p, (layer, node, info)) in sorted {
        dirs.ensure_parent(root, p)?;
        let i = layers
            .iter()
            .position(|l| std::ptr::eq(*l, layer))
            .context("unknown layer")?;
        if let Some(target) = layer.links.get(p) {
            links.push((p, target));
        } else if matches!(node, Node::Dir) {
            fs::create_dir_all(root.join(p))?;
            directories.push((p, layer, node, info));
        } else if matches!(node, Node::Link(_)) {
            symlinks.push((p, layer, node, info, None));
        } else {
            ensure!(
                matches!(node, Node::File) && layer.files.contains(p),
                "unexpected pod entry {}",
                p.display()
            );
            regular[i].insert(p, info);
        }
    }
    let threads = crate::parallel::cores();
    crate::parallel::try_for_each(symlinks.chunks_mut(64), threads, |batch| {
        for (p, layer, node, info, meta) in batch {
            let path = root.join(*p);
            let Node::Link(target) = node else {
                unreachable!()
            };
            symlink(target, &path)?;
            *meta = Some(finish_entry(
                &path,
                node,
                info,
                layer.changes.attrs.get(*p),
            )?);
        }
        Ok(())
    })?;
    for (p, _, _, _, meta) in symlinks {
        state.record(p, &meta.unwrap());
    }
    let mut work = Vec::new();
    for ((slot, layer), wanted) in slots.iter().zip(layers).zip(regular) {
        let staged = layer.staged.lock().unwrap().take();
        if wanted.is_empty() {
            continue;
        }
        if let Some(staged) = staged.filter(|s| s.area.live()) {
            for (p, meta) in adopt(root, layer, &staged, wanted)? {
                state.record(p, &meta);
            }
            if let Some(blob) = store
                .and_then(|s| s.path(&slot.layer).ok())
                .and_then(|p| fs::File::open(p).ok())
            {
                release(&blob);
            }
        } else {
            work.push((*slot, *layer, wanted));
        }
    }
    for (p, meta) in files(store, root, work)? {
        state.record(p, &meta);
    }
    for (p, target) in &links {
        fs::hard_link(root.join(target), root.join(p))?;
    }
    // Each link changes ctime for every name on the inode. Sampling earlier
    // would split BusyBox link groups into a spurious layer on the next RUN.
    for (p, target) in links {
        let meta = fs::symlink_metadata(root.join(target))?;
        state.record(target, &meta);
        state.record(p, &meta);
    }
    // Directory times last: creating children changes them.
    let mut directories: Vec<_> = directories.into_iter().map(|d| (d, None)).collect();
    crate::parallel::try_for_each(directories.chunks_mut(64), threads, |batch| {
        for ((p, layer, node, info), meta) in batch {
            *meta = Some(finish_entry(
                &root.join(*p),
                node,
                info,
                layer.changes.attrs.get(*p),
            )?);
        }
        Ok(())
    })?;
    for ((p, ..), meta) in directories {
        dirs.0.remove(p);
        state.record(p, &meta.unwrap());
    }
    for p in dirs.0.keys() {
        state.restored_at(root, p)?;
    }
    Ok(Some(state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn layer(entries: &[(&str, Node)]) -> Indexed {
        let mut changes = Changes::default();
        let mut files = std::collections::HashSet::new();
        for (path, node) in entries {
            if matches!(node, Node::File) {
                files.insert(PathBuf::from(path));
            }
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
            changes,
            files,
            links: HashMap::new(),
            raw: None,
            staged: Default::default(),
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

    enum E<'a> {
        Dir(&'a str, u32),
        File(&'a str, Vec<u8>, u32, u32),
        Xattr(&'a str, &'a [u8]),
        Sym(&'a str, &'a str),
        Hard(&'a str, &'a str),
    }

    fn tar(entries: &[E]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (i, e) in entries.iter().enumerate() {
            let mut h = tar::Header::new_gnu();
            h.set_mtime(1000 + i as u64);
            h.set_uid(0);
            h.set_gid(0);
            h.set_mode(0o644);
            h.set_size(0);
            match e {
                E::Dir(p, mode) => {
                    h.set_entry_type(tar::EntryType::Directory);
                    h.set_mode(*mode);
                    tar.append_data(&mut h, p, std::io::empty()).unwrap();
                }
                E::File(p, data, mode, owner) => {
                    h.set_mode(*mode);
                    h.set_uid((*owner).into());
                    h.set_gid((*owner / 2).into());
                    h.set_size(data.len() as u64);
                    tar.append_data(&mut h, p, data.as_slice()).unwrap();
                }
                E::Xattr(p, value) => {
                    let attrs = [("user.test".to_owned(), value.to_vec())].into();
                    crate::metadata::emit(&mut tar, &attrs).unwrap();
                    h.set_size(5);
                    tar.append_data(&mut h, p, b"attrs".as_slice()).unwrap();
                }
                E::Sym(p, target) => {
                    h.set_entry_type(tar::EntryType::Symlink);
                    tar.append_link(&mut h, p, target).unwrap();
                }
                E::Hard(p, target) => {
                    h.set_entry_type(tar::EntryType::Link);
                    tar.append_link(&mut h, p, target).unwrap();
                }
            }
        }
        tar.into_inner().unwrap()
    }

    fn publish(store: &Store, raw: &[u8]) -> Slot {
        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(raw).unwrap();
        let blob = gz.finish().unwrap();
        let digest = crate::store::hash(&blob);
        fs::write(store.root.join("blobs/sha256").join(&digest), &blob).unwrap();
        Slot {
            layer: Descriptor {
                media_type: format!("{}+gzip", crate::store::LAYER),
                digest: format!("sha256:{digest}"),
                size: blob.len() as u64,
                extra: Default::default(),
            },
            diff: format!("sha256:{}", crate::store::hash(raw)),
            data: OnceLock::new(),
        }
    }

    fn image() -> Vec<Vec<u8>> {
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let base = tar(&[
            E::Dir("etc", 0o755),
            E::File(
                "etc/passwd",
                b"root:x:0:0::/root:/bin/sh\n".to_vec(),
                0o644,
                0,
            ),
            E::Dir("usr", 0o755),
            E::Dir("usr/bin", 0o755),
            E::File("usr/bin/tool", big.clone(), 0o755, 0),
            E::File("usr/bin/small", b"small".to_vec(), 0o640, 42),
            E::Hard("usr/bin/hard", "usr/bin/small"),
            E::Sym("usr/bin/alias", "tool"),
            E::File("usr/bin/suid", b"suid".to_vec(), 0o4755, 42),
            E::File("a/x", b"x".to_vec(), 0o644, 0),
            E::File("a/kept", b"kept".to_vec(), 0o644, 0),
            E::File("b/y", b"y".to_vec(), 0o644, 0),
            E::File("keep/z", b"old".to_vec(), 0o644, 0),
            E::Dir("opaque", 0o750),
            E::File("opaque/old", b"old".to_vec(), 0o644, 0),
            E::Xattr("xattr", b"hello"),
            E::File("flashbake/inside", b"protected".to_vec(), 0o644, 0),
            E::Dir("gone", 0o755),
            E::File("gone/sub/file", b"gone".to_vec(), 0o644, 0),
            E::Hard("usr/bin/another", "usr/bin/small"),
        ]);
        let middle = tar(&[
            E::File("a/.wh.x", Vec::new(), 0o644, 0),
            E::File("opaque/.wh..wh..opq", Vec::new(), 0o644, 0),
            E::File("opaque/new", b"new".to_vec(), 0o600, 0),
            E::File("keep/z", b"new".to_vec(), 0o600, 0),
            E::File(".wh.gone", Vec::new(), 0o644, 0),
            E::Dir("layer1", 0o700),
            E::File("layer1/big", big[..200_000].to_vec(), 0o644, 7),
            E::File("mnt/vol/hidden", b"mount".to_vec(), 0o644, 0),
        ]);
        let top = tar(&[
            E::Sym("b/y", "../keep/z"),
            E::File(
                "etc/passwd",
                b"root:x:0:0::/root:/bin/bash\n".to_vec(),
                0o644,
                0,
            ),
        ]);
        vec![base, middle, top]
    }

    fn excluded() -> Vec<PathBuf> {
        vec!["flashbake".into(), "mnt/vol".into()]
    }

    // A surviving mount and its ancestors, as after the wipe of /.
    fn mounted_root() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("flashbake/store")).unwrap();
        fs::create_dir_all(root.path().join("mnt/vol")).unwrap();
        fs::write(root.path().join("mnt/vol/data"), "volume").unwrap();
        // Two roots can be created on either side of a second boundary.
        restore_time(&root.path().join("mnt/vol/data"), 5).unwrap();
        root
    }

    fn describe(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for entry in walkdir::WalkDir::new(root).min_depth(1).sort_by_file_name() {
            let entry = entry.unwrap();
            let rel = entry.path().strip_prefix(root).unwrap();
            let m = fs::symlink_metadata(entry.path()).unwrap();
            let mut line = format!(
                "{} {:o} {}:{} n{}",
                rel.display(),
                m.mode(),
                m.uid(),
                m.gid(),
                m.nlink()
            );
            if m.is_file() {
                let data = fs::read(entry.path()).unwrap();
                line += &format!(" t{} {}", m.mtime(), crate::store::hash(data));
            } else if m.is_symlink() {
                line += &format!(" -> {}", fs::read_link(entry.path()).unwrap().display());
            }
            if let Ok(Some(v)) = xattr::get(entry.path(), "user.test") {
                line += &format!(" user.test={}", String::from_utf8_lossy(&v));
            }
            out.push(line);
        }
        out
    }

    fn indexed<'a>(store: &Store, slots: &'a [Slot]) -> Vec<&'a Indexed> {
        staged(store, slots, None)
    }

    fn staged<'a>(store: &Store, slots: &'a [Slot], area: Option<&Arc<Area>>) -> Vec<&'a Indexed> {
        let cancel = AtomicBool::new(false);
        slots
            .iter()
            .map(|s| {
                s.data
                    .get_or_init(|| Some(index(store, s, &cancel, area).unwrap()))
                    .as_ref()
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn streaming_install_matches_ordered_extraction_and_its_baseline() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let slots: Vec<_> = image().iter().map(|raw| publish(&store, raw)).collect();
        let excluded = excluded();

        let root = mounted_root();
        let layers = indexed(&store, &slots);
        let refs: Vec<&Slot> = slots.iter().collect();
        let state = place(Some(&store), root.path(), &refs, &layers, &excluded)
            .unwrap()
            .expect("flattened install");
        // Cold extraction never spools an uncompressed tar into the store.
        let work: Vec<_> = fs::read_dir(store.root.join("work"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(work.is_empty(), "{work:?}");

        // The ordered streaming extractor is the reference behaviour.
        let reference = mounted_root();
        for (i, slot) in slots.iter().enumerate() {
            let mode = if i == 0 {
                Extraction::PodBase
            } else {
                Extraction::Seed
            };
            unpack_filtered(
                &store,
                &slot.layer,
                reference.path(),
                mode,
                store.reader(&slot.layer).unwrap(),
                &excluded,
                None,
            )
            .unwrap();
        }
        // Type, mode, owner, link count, file time and bytes, symlink target
        // and xattrs. Directory times depend on later child creation.
        let (got, want) = (describe(root.path()), describe(reference.path()));
        assert_eq!(got, want);
        let has = |prefix: &str| got.iter().any(|l| l.starts_with(prefix));
        assert!(has("usr/bin/suid 104755 42:21"));
        assert!(has("usr/bin/small 100640 42:21 n3"));
        assert!(has("usr/bin/hard 100640 42:21 n3"));
        assert!(has("usr/bin/alias 120777 0:0 n1 -> tool"));
        assert!(has("b/y 120777 0:0 n1 -> ../keep/z"));
        assert!(
            has("xattr 100644 0:0 n1 t1015") && got.iter().any(|l| l.ends_with("user.test=hello"))
        );
        assert!(has("layer1 40700"));
        assert!(has("mnt/vol/data"));
        for gone in [
            "a/x ",
            "opaque/old",
            "gone",
            "flashbake/inside",
            "mnt/vol/hidden",
        ] {
            assert!(!has(gone), "{gone}");
        }
        assert_eq!(
            fs::read_to_string(root.path().join("etc/passwd")).unwrap(),
            "root:x:0:0::/root:/bin/bash\n"
        );
        assert_eq!(fs::read(root.path().join("keep/z")).unwrap(), b"new");
        assert_eq!(
            fs::read(root.path().join("usr/bin/tool")).unwrap().len(),
            300_000
        );

        // The incremental snapshot is exactly what a full scan records, so
        // the first RUN sees no spurious changes.
        let baseline = Snapshot::baseline(root.path(), &excluded).unwrap();
        assert_eq!(state.paths(), baseline.paths());
        assert!(state == baseline);
        let (items, _) = state.pod_changes(root.path(), &excluded).unwrap();
        assert!(items.is_empty(), "{}", items.len());
    }

    fn area(root: &Path) -> Arc<Area> {
        Area::open(root, &root.join("flashbake")).unwrap()
    }

    fn installed(store: &Store, slots: &[Slot], layers: &[&Indexed], root: &Path) -> Snapshot {
        let refs: Vec<&Slot> = slots.iter().collect();
        place(Some(store), root, &refs, layers, &excluded())
            .unwrap()
            .expect("flattened install")
    }

    /// Install with the second decode, the reference for staged installs.
    fn decoded(raws: &[Vec<u8>]) -> Vec<String> {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let slots: Vec<_> = raws.iter().map(|raw| publish(&store, raw)).collect();
        let layers = indexed(&store, &slots);
        let root = mounted_root();
        installed(&store, &slots, &layers, root.path());
        describe(root.path())
    }

    fn has_staged(layer: &Indexed) -> bool {
        layer.staged.lock().unwrap().is_some()
    }

    #[test]
    fn a_staged_install_matches_a_second_decode_without_reading_the_blobs() {
        let raws = image();
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let slots: Vec<_> = raws.iter().map(|raw| publish(&store, raw)).collect();
        let root = mounted_root();
        let area = area(root.path());
        let layers = staged(&store, &slots, Some(&area));
        assert!(layers.iter().all(|l| has_staged(l)));
        assert!(
            layers[0]
                .changes
                .users
                .as_deref()
                .unwrap()
                .contains("/bin/sh")
        );
        for slot in &slots {
            fs::remove_file(store.root.join(slot.layer.path().unwrap())).unwrap();
        }
        let state = installed(&store, &slots, &layers, root.path());
        area.close();
        drop(area);
        assert_eq!(describe(root.path()), decoded(&raws));
        let baseline = Snapshot::baseline(root.path(), &excluded()).unwrap();
        assert!(state == baseline);
    }

    #[test]
    fn staged_files_are_never_installed_after_a_command() {
        let raws = image();
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let slots: Vec<_> = raws.iter().map(|raw| publish(&store, raw)).collect();
        let root = mounted_root();
        let area = area(root.path());
        let layers = staged(&store, &slots, Some(&area));
        // What `RUN find / -type f -exec ...` in another stage would do.
        for entry in walkdir::WalkDir::new(area.dir.path()) {
            let entry = entry.unwrap();
            if entry.file_type().is_file() {
                fs::write(entry.path(), "tampered").unwrap();
            }
        }
        area.close();
        assert!(!area.dir.path().exists());
        assert!(Staged::new(&area).is_none());
        installed(&store, &slots, &layers, root.path());
        assert_eq!(describe(root.path()), decoded(&raws));
    }

    #[test]
    fn a_full_staging_area_falls_back_per_layer() {
        let raws = image();
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let slots: Vec<_> = raws.iter().map(|raw| publish(&store, raw)).collect();
        // Too small for the account file, then for a later file of the base.
        for room in [0, 100_000] {
            let root = mounted_root();
            let area = area(root.path());
            area.left.store(room, Ordering::Relaxed);
            let fresh: Vec<_> = raws.iter().map(|raw| publish(&store, raw)).collect();
            let layers = staged(&store, &fresh, Some(&area));
            assert!(!has_staged(layers[0]));
            assert!(
                layers[0]
                    .changes
                    .users
                    .as_deref()
                    .unwrap()
                    .contains("/bin/sh")
            );
            assert_eq!(has_staged(layers[2]), room > 0);
            installed(&store, &slots, &layers, root.path());
            drop(area);
            assert_eq!(describe(root.path()), decoded(&raws));
        }
    }

    #[test]
    fn a_wrong_layer_leaves_no_staged_file() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let mut slot = publish(&store, &image()[0]);
        slot.diff = format!("sha256:{}", "0".repeat(64));
        let root = mounted_root();
        let area = area(root.path());
        assert!(index(&store, &slot, &AtomicBool::new(false), Some(&area)).is_err());
        assert_eq!(fs::read_dir(area.dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn remote_layers_are_staged_while_they_download_once() {
        let raws = image();
        // A retry closes the stream, and the local blob then replaces it.
        for busy in [0, 1] {
            let server = crate::store::fixture::Registry::start(std::time::Duration::ZERO);
            let origin = tempfile::tempdir().unwrap();
            let origin = Store::locked_in(origin.path(), false).unwrap();
            let slots: Vec<_> = raws.iter().map(|raw| publish(&origin, raw)).collect();
            let temp = tempfile::tempdir().unwrap();
            let store = Store::locked_in(temp.path(), false).unwrap();
            for slot in &slots {
                let blob = fs::read(origin.root.join(slot.layer.path().unwrap())).unwrap();
                assert_eq!(server.blob(&slot.layer.media_type, &blob), slot.layer);
                store.remote(&slot.layer, &server.reference());
            }
            server.counters.busy.store(busy, Ordering::SeqCst);
            let root = mounted_root();
            let area = area(root.path());
            let layers = staged(&store, &slots, Some(&area));
            assert_eq!(server.downloads(), slots.len() + busy);
            assert!(slots.iter().all(|s| store.has(&s.layer).unwrap()));
            assert!(layers.iter().all(|l| has_staged(l)));
            installed(&store, &slots, &layers, root.path());
            drop(area);
            assert_eq!(describe(root.path()), decoded(&raws));
        }
    }

    #[test]
    fn a_corrupt_download_is_never_staged() {
        let server = crate::store::fixture::Registry::start(std::time::Duration::ZERO);
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let raw = &image()[0];
        let mut slot = publish(&store, raw);
        fs::remove_file(store.root.join(slot.layer.path().unwrap())).unwrap();
        // The uncompressed content is right, but not the blob digest.
        let served = server.blob(&slot.layer.media_type, raw);
        slot.layer.media_type = crate::store::LAYER.into();
        slot.layer.digest = served.digest;
        slot.layer.size = served.size + 1;
        store.remote(&slot.layer, &server.reference());
        let root = mounted_root();
        let area = area(root.path());
        assert!(index(&store, &slot, &AtomicBool::new(false), Some(&area)).is_err());
        assert!(!store.has(&slot.layer).unwrap());
        assert_eq!(fs::read_dir(area.dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn verified_legacy_tars_are_reused_and_stale_ones_removed() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let raws = image();
        let slots: Vec<_> = raws.iter().map(|raw| publish(&store, raw)).collect();
        let legacy = |slot: &Slot| {
            store
                .root
                .join("work")
                .join(format!("pod-{}", slot.layer.snapshot_id().unwrap()))
        };
        fs::write(legacy(&slots[0]), &raws[0]).unwrap();
        let mut stale = raws[1].clone();
        stale[600] ^= 1;
        fs::write(legacy(&slots[1]), &stale).unwrap();
        let layers = indexed(&store, &slots);
        assert!(layers[0].raw.is_some());
        assert!(layers[1].raw.is_none() && !legacy(&slots[1]).exists());
        // The verified tar is the only source of the base layer.
        fs::remove_file(store.root.join(slots[0].layer.path().unwrap())).unwrap();
        let root = mounted_root();
        let refs: Vec<&Slot> = slots.iter().collect();
        assert!(
            place(Some(&store), root.path(), &refs, &layers, &excluded())
                .unwrap()
                .is_some()
        );
        assert_eq!(
            fs::read(root.path().join("usr/bin/small")).unwrap(),
            b"small"
        );
    }

    #[test]
    fn indexing_rejects_wrong_digests_and_honours_cancellation() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let mut slot = publish(&store, &image()[0]);
        assert!(index(&store, &slot, &AtomicBool::new(true), None).is_err());
        slot.diff = format!("sha256:{}", "0".repeat(64));
        let error = index(&store, &slot, &AtomicBool::new(false), None)
            .err()
            .unwrap();
        assert!(error.to_string().contains("diff ID"), "{error}");
    }
}
