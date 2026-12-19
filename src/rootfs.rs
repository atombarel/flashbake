//! Image paths always resolve relative to the image, including absolute symlinks.
use crate::store::{Descriptor, Image, Store, atomic};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};
use tempfile::TempDir;

pub fn clean(path: &Path) -> Result<PathBuf> {
    let mut result = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(s) => result.push(s),
            Component::CurDir | Component::RootDir => {}
            _ => bail!("invalid path {}", path.display()),
        }
    }
    Ok(result)
}

pub fn absolute(cwd: &str, path: &str) -> Result<String> {
    let mut resolved = PathBuf::new();
    for c in Path::new(cwd).join(path).components() {
        match c {
            Component::Normal(p) => resolved.push(p),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            _ => bail!("unsupported path {path}"),
        }
    }
    Ok(format!("/{}", resolved.display()))
}

fn follow(path: &Path, mut link: impl FnMut(&Path) -> Result<Option<PathBuf>>) -> Result<PathBuf> {
    let mut parts: VecDeque<_> = path.iter().map(|s| s.to_owned()).collect();
    let mut out = PathBuf::new();
    let mut count = 0;
    while let Some(p) = parts.pop_front() {
        if p == "/" {
            out.clear();
            continue;
        }
        if p == "." {
            continue;
        }
        if p == ".." {
            out.pop();
            continue;
        }
        out.push(&p);
        if let Some(target) = link(&out)? {
            count += 1;
            ensure!(count <= 40, "too many symlinks at {}", path.display());
            out.pop();
            for s in target.iter().rev() {
                parts.push_front(s.to_owned());
            }
        }
    }
    Ok(out)
}

pub fn resolve(root: &Path, path: &Path) -> Result<PathBuf> {
    let rel = follow(path, |p| {
        let p = root.join(p);
        if p.is_symlink() {
            Ok(Some(fs::read_link(&p)?))
        } else {
            Ok(None)
        }
    })?;
    Ok(root.join(rel))
}

#[derive(Serialize, Deserialize)]
enum Node {
    File,
    Dir,
    Link(PathBuf),
    Device(crate::metadata::Device),
    Whiteout,
    Opaque,
}
#[derive(Clone, Copy, Serialize, Deserialize)]
struct FileInfo {
    uid: u32,
    gid: u32,
    mode: u32,
    mtime: u64,
}
impl FileInfo {
    fn read(header: &tar::Header) -> Result<Self> {
        Ok(Self {
            uid: header.uid()?.try_into()?,
            gid: header.gid()?.try_into()?,
            mode: header.mode()? & 0o7777,
            mtime: header.mtime()?,
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Changes {
    entries: Vec<(PathBuf, Node, FileInfo)>,
    users: Option<String>,
    groups: Option<String>,
    #[serde(default)]
    attrs: std::collections::BTreeMap<PathBuf, crate::metadata::Attributes>,
}

fn index_path(store: &Store, d: &Descriptor) -> Result<PathBuf> {
    Ok(store.root.join("indexes").join(d.snapshot_id()?))
}

#[cfg(target_os = "linux")]
pub fn needs_index(store: &Store, image: &Image) -> Result<bool> {
    for d in &image.layers {
        if !index_path(store, d)?.try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Changes {
    fn windows(mut self) -> Self {
        self.entries.retain_mut(|(p, _, _)| {
            if let Some(name) = crate::winlayers::logical(p) {
                *p = name;
                !p.as_os_str().is_empty()
            } else {
                false
            }
        });
        self.attrs = self
            .attrs
            .into_iter()
            .filter_map(|(p, a)| Some((crate::winlayers::logical(&p)?, a)))
            .collect();
        self.users = None;
        self.groups = None;
        self
    }

    fn scan(store: &Store, d: &Descriptor) -> Result<Self> {
        let path = index_path(store, d)?;
        if let Ok(bytes) = fs::read(&path)
            && let Ok(index) = serde_json::from_slice(&bytes)
        {
            return Ok(index);
        }
        let mut changes = Self::default();
        let mut tar = tar::Archive::new(store.reader(d)?);
        for entry in tar.entries()? {
            let mut entry = entry?;
            let name = clean(&entry.path()?)?;
            if !d.internal_entry(&name) {
                changes.record(name, &mut entry, None)?;
            }
        }
        std::io::copy(&mut tar.into_inner(), &mut std::io::sink())?;
        changes.save(&path)?;
        Ok(changes)
    }

    fn save(&self, path: &Path) -> Result<()> {
        if let Ok(bytes) = serde_json::to_vec(self) {
            atomic(path, &bytes)?;
        }
        Ok(())
    }

    // Called either by the metadata scanner, or by the extractor after
    // unpacking a regular file. In both paths the tar stream is read once.
    fn record<R: Read>(
        &mut self,
        mut name: PathBuf,
        entry: &mut tar::Entry<'_, R>,
        unpacked: Option<&Path>,
    ) -> Result<()> {
        let Some(file) = name.file_name() else {
            return Ok(());
        };
        let kind = entry.header().entry_type();
        let attrs = crate::metadata::pax(entry)?;
        if !attrs.is_empty() {
            self.attrs.insert(name.clone(), attrs);
        }
        let node = if file == ".wh..wh..opq" {
            name.pop();
            Node::Opaque
        } else if let Some(t) = file.to_str().and_then(|s| s.strip_prefix(".wh.")) {
            ensure!(!matches!(t, "" | "." | ".."), "invalid whiteout");
            name = name.with_file_name(t);
            Node::Whiteout
        } else if kind.is_symlink() {
            Node::Link(entry.link_name()?.context("empty symlink")?.into_owned())
        } else if kind.is_dir() {
            Node::Dir
        } else if let Some(device) = crate::metadata::Device::from_header(entry.header())? {
            Node::Device(device)
        } else {
            if kind.is_file() && (name == Path::new("etc/passwd") || name == Path::new("etc/group"))
            {
                let mut data = Vec::new();
                if let Some(path) = unpacked {
                    fs::File::open(path)?
                        .take(4 * 1024 * 1024)
                        .read_to_end(&mut data)?;
                } else {
                    entry
                        .by_ref()
                        .take(4 * 1024 * 1024)
                        .read_to_end(&mut data)?;
                }
                let value = String::from_utf8_lossy(&data).into_owned();
                if name == Path::new("etc/passwd") {
                    self.users = Some(value)
                } else {
                    self.groups = Some(value)
                }
            }
            Node::File
        };
        self.entries
            .push((name, node, FileInfo::read(entry.header())?));
        Ok(())
    }
}

/// A metadata-only view lets normal COPY follow symlinks and detect directories
/// without unpacking a root filesystem. COPY --link doesn't need this view.
#[derive(Default)]
pub struct Catalog {
    layers: Vec<Descriptor>,
    nodes: HashMap<PathBuf, (Node, FileInfo)>,
    users: String,
    groups: String,
    attrs: HashMap<PathBuf, crate::metadata::Attributes>,
}

impl Catalog {
    pub fn load(store: &Store, image: &Image) -> Result<Self> {
        let mut result = Self::default();
        result.update(store, image)?;
        Ok(result)
    }

    /// Retain the stage's path table and apply only the newly added layers.
    pub fn update(&mut self, store: &Store, image: &Image) -> Result<()> {
        if !image.layers.starts_with(&self.layers) {
            *self = Self::default();
        }
        let _elapsed = crate::timing::start("index layer metadata");
        for layer in &image.layers[self.layers.len()..] {
            let changes = Changes::scan(store, layer)?;
            let changes = if image.windows() {
                changes.windows()
            } else {
                changes
            };
            for (p, n, ..) in &changes.entries {
                if matches!(n, Node::Opaque | Node::Whiteout) {
                    self.nodes.retain(|name, _| {
                        !name.starts_with(p) || (name == p && matches!(n, Node::Opaque))
                    });
                    self.attrs.retain(|name, _| {
                        !name.starts_with(p) || (name == p && matches!(n, Node::Opaque))
                    });
                    if Path::new("etc/passwd").starts_with(p) {
                        self.users.clear();
                    }
                    if Path::new("etc/group").starts_with(p) {
                        self.groups.clear();
                    }
                }
            }
            if let Some(u) = changes.users {
                self.users = u
            }
            if let Some(g) = changes.groups {
                self.groups = g
            }
            for (p, n, info) in changes.entries {
                if matches!(n, Node::Whiteout | Node::Opaque) {
                    continue;
                }
                for parent in p.ancestors().skip(1) {
                    if parent.as_os_str().is_empty() || self.nodes.contains_key(parent) {
                        break;
                    }
                    self.nodes.insert(
                        parent.to_owned(),
                        (
                            Node::Dir,
                            FileInfo {
                                uid: 0,
                                gid: 0,
                                mode: 0o755,
                                mtime: 0,
                            },
                        ),
                    );
                }
                self.attrs.remove(&p);
                self.nodes.insert(p, (n, info));
            }
            self.attrs.extend(changes.attrs);
            self.layers.push(layer.clone());
        }
        Ok(())
    }

    pub fn destination(&self, path: &str) -> Result<PathBuf> {
        follow(Path::new(path), |p| {
            Ok(match self.nodes.get(p) {
                Some((Node::Link(t), ..)) => Some(t.clone()),
                _ => None,
            })
        })
    }
    pub fn is_dir(&self, p: &Path) -> bool {
        p.as_os_str().is_empty() || matches!(self.nodes.get(p), Some((Node::Dir, ..)))
    }
    pub fn exists(&self, p: &Path) -> bool {
        self.nodes.contains_key(p)
    }
    pub fn attrs(&self, path: &Path) -> Option<&crate::metadata::Attributes> {
        self.attrs.get(path)
    }

    pub fn device(&self, path: &Path) -> Option<crate::metadata::Device> {
        match self.nodes.get(path) {
            Some((Node::Device(device), _)) => Some(*device),
            _ => None,
        }
    }

    pub fn ids(&self, path: &Path) -> Option<(u32, u32)> {
        self.nodes.get(path).map(|(_, info)| (info.uid, info.gid))
    }
    pub fn mode_time(&self, path: &Path) -> Option<(u32, u64)> {
        self.nodes
            .get(path)
            .map(|(_, info)| (info.mode, info.mtime))
    }
    pub fn normalize_context_owners(&mut self) {
        for (_, info) in self.nodes.values_mut() {
            info.uid = 0;
            info.gid = 0;
        }
    }

    pub fn owner(&self, user: &str, copy: bool) -> Result<(u32, u32, String)> {
        if user.is_empty() {
            return Ok((0, 0, "/root".into()));
        }
        let (u, g) = user
            .split_once(':')
            .map_or((user, None), |(u, g)| (u, Some(g)));
        let record = self
            .users
            .lines()
            .map(|s| s.split(':').collect::<Vec<_>>())
            .find(|fields| fields.len() >= 7 && (fields[0] == u || fields[2] == u));
        let uid = match u.parse::<u32>() {
            Ok(n) => n,
            Err(_) => record
                .as_ref()
                .with_context(|| format!("unknown user {u}"))?[2]
                .parse()?,
        };
        let gid = match g {
            Some(s) if !s.is_empty() => match s.parse::<u32>() {
                Ok(n) => n,
                Err(_) => self
                    .groups
                    .lines()
                    .find(|line| line.split(':').next() == Some(s))
                    .and_then(|line| line.split(':').nth(2))
                    .with_context(|| format!("unknown group {s}"))?
                    .parse()?,
            },
            _ if copy && u.parse::<u32>().is_ok() => uid,
            _ => record.as_ref().and_then(|f| f[3].parse().ok()).unwrap_or(0),
        };
        let home = record
            .as_ref()
            .map(|f| f[5])
            .unwrap_or(if uid == 0 { "/root" } else { "/" });
        Ok((uid, gid, home.to_owned()))
    }
}

pub fn checked_path(root: &Path, relative: &Path) -> Result<PathBuf> {
    let mut parent = root.to_owned();
    if let Some(p) = relative.parent() {
        for c in p.components() {
            ensure!(matches!(c, Component::Normal(_)), "invalid tar path");
            parent.push(c);
            ensure!(
                !parent.is_symlink(),
                "layer traverses symlink {}",
                p.display()
            );
        }
    }
    Ok(root.join(relative))
}

pub fn remove(p: &Path) -> Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p)?,
        Ok(_) => fs::remove_file(p)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn layer_reader(store: &Store, desc: &Descriptor, ahead: bool) -> Result<Box<dyn Read>> {
    let reader = store.reader(desc)?;
    if ahead && desc.size >= 512 * 1024 {
        Ok(Box::new(ReadAhead::new(reader)))
    } else {
        Ok(reader)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Extraction {
    Portable,
    Local,
    Windows,
    #[cfg(target_os = "linux")]
    Seed,
    #[cfg(target_os = "linux")]
    Overlay,
}

pub fn extract(store: &Store, desc: &Descriptor, root: &Path, mode: Extraction) -> Result<()> {
    let reader = layer_reader(
        store,
        desc,
        !matches!(mode, Extraction::Portable | Extraction::Windows),
    )?;
    if let Some(changes) = unpack(store, desc, root, mode, reader)? {
        changes.save(&index_path(store, desc)?)?;
    }
    Ok(())
}

/// Stage a gzip layer in a private directory while the Docker client receives
/// it. Even on ENOSPC, drain exactly this frame before accepting more requests.
/// Only publish the index after the parent has verified all compressed bytes.
#[cfg(target_os = "linux")]
pub fn stream_gzip(
    store: &Store,
    desc: &Descriptor,
    root: &Path,
    input: &mut impl Read,
) -> Result<()> {
    let mut frame = input.by_ref().take(desc.size);
    let reader = flate2::read::MultiGzDecoder::new(&mut frame);
    let result = unpack(store, desc, root, Extraction::Overlay, reader);
    std::io::copy(&mut frame, &mut std::io::sink())?;
    ensure!(frame.limit() == 0, "truncated Docker layer");
    let mut verified = [0];
    input.read_exact(&mut verified)?;
    ensure!(verified == [1], "unverified Docker layer");
    if let Some(changes) = result? {
        changes.save(&index_path(store, desc)?)?;
    }
    Ok(())
}

/// A private, flattened seed used only inside the Linux worker. It needs
/// real ownership and permissions, unlike a portable extraction on the host.
#[cfg(target_os = "linux")]
pub fn extract_mount(store: &Store, desc: &Descriptor, root: &Path) -> Result<()> {
    extract(store, desc, root, Extraction::Seed)
}

fn unpack(
    store: &Store,
    desc: &Descriptor,
    root: &Path,
    mode: Extraction,
    reader: impl Read,
) -> Result<Option<Changes>> {
    let windows = mode == Extraction::Windows;
    #[cfg(target_os = "linux")]
    let overlay = mode == Extraction::Overlay;
    #[cfg(not(target_os = "linux"))]
    let overlay = false;
    let worker = !matches!(
        mode,
        Extraction::Portable | Extraction::Local | Extraction::Windows
    );
    let mut changes = (overlay && !index_path(store, desc)?.try_exists()?).then(Changes::default);
    let mut tar = tar::Archive::new(reader);
    tar.set_preserve_permissions(worker);

    tar.set_unpack_xattrs(false);
    if !overlay {
        // Whiteouts apply only to previous layers, independently of tar order.
        let changes = Changes::scan(store, desc)?;
        let changes = if windows { changes.windows() } else { changes };
        for (name, node, ..) in changes.entries {
            if !matches!(node, Node::Opaque | Node::Whiteout) {
                continue;
            }
            let rel = clean(&name)?;
            let target = checked_path(root, &rel)?;
            if matches!(node, Node::Opaque) {
                if !target.is_symlink() && target.is_dir() {
                    for entry in fs::read_dir(target)? {
                        remove(&entry?.path())?;
                    }
                }
            } else {
                ensure!(!rel.as_os_str().is_empty(), "invalid whiteout");
                remove(&target)?;
            }
        }
    }
    for entry in tar.entries()? {
        let mut entry = entry?;
        let rel = clean(&entry.path()?)?;
        if desc.internal_entry(&rel) {
            continue;
        }
        let rel = if windows {
            let Some(name) = crate::winlayers::logical(&rel) else {
                continue;
            };
            name
        } else {
            rel
        };
        let Some(file) = rel.file_name() else {
            continue;
        };
        let path = checked_path(root, &rel)?;
        if let Some(t) = file.to_str().and_then(|s| s.strip_prefix(".wh.")) {
            if let Some(changes) = &mut changes {
                changes.record(rel.clone(), &mut entry, None)?;
            }
            if overlay {
                let parent = path.parent().unwrap();
                fs::create_dir_all(parent)?;
                if t == ".wh..opq" {
                    xattr::set(parent, "user.overlay.opaque", b"y")?;
                } else {
                    ensure!(!matches!(t, "" | "." | ".."), "invalid whiteout");
                    let tombstone = parent.join(t);
                    fs::File::create_new(&tombstone)?;
                    xattr::set(&tombstone, "user.overlay.whiteout", b"y")?;
                    if xattr::get(parent, "user.overlay.opaque")?.is_none() {
                        xattr::set(parent, "user.overlay.opaque", b"x")?;
                    }
                }
            }
            continue;
        }
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() || kind.is_pax_local_extensions() {
            continue;
        }
        ensure!(
            kind.is_file()
                || kind.is_dir()
                || kind.is_symlink()
                || kind.is_hard_link()
                || kind.is_fifo()
                || kind.is_character_special()
                || kind.is_block_special(),
            "unsupported special file {}",
            rel.display()
        );
        if kind.is_hard_link() {
            if let Some(changes) = &mut changes {
                changes.record(rel.clone(), &mut entry, None)?;
            }
            let source = clean(&entry.link_name()?.context("empty hard link")?)?;
            let source = if windows {
                crate::winlayers::logical(&source).context("Windows hard link outside Files")?
            } else {
                source
            };
            let link = checked_path(root, &source)?;
            ensure!(
                fs::symlink_metadata(&link)?.is_file(),
                "hard link target is not a regular file"
            );
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?
            }
            remove(&path)?;
            fs::hard_link(link, path)?;
            continue;
        }
        if let Ok(m) = fs::symlink_metadata(&path)
            && (!m.is_dir() || !kind.is_dir())
        {
            remove(&path)?;
        }
        // This is a private, freshly allocated tree. Paths were normalized and
        // every ancestor checked above. Hard links have their own bounded path
        // handling. Avoid canonicalizing the entire cache prefix for every file.
        if let Some(parent) = path.parent()
            && !parent.is_dir()
        {
            fs::create_dir_all(parent)?;
        }
        let attrs = crate::metadata::pax(&mut entry)?;
        if kind.is_fifo() || kind.is_character_special() || kind.is_block_special() {
            crate::metadata::special(&path, entry.header(), worker || mode == Extraction::Local)?;
        } else if kind.is_dir() && !worker {
            // A later entry or layer can write beneath a read-only directory.
            // Keep private staging paths accessible until final publication.
            // Catalog retains the original permissions and timestamps.
            fs::create_dir_all(&path)?;
        } else {
            entry
                .unpack(&path)
                .with_context(|| format!("unpacking {}", rel.display()))?;
            if !worker && kind.is_file() && entry.header().mode()? & 0o400 == 0 {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            }
        }
        if let Some(changes) = &mut changes {
            changes.record(rel, &mut entry, Some(&path))?;
        }
        if worker {
            let uid = u32::try_from(entry.header().uid()?)?;
            let gid = u32::try_from(entry.header().gid()?)?;
            // Most rootfs entries are already owned by namespace root.
            if uid != 0 || gid != 0 {
                std::os::unix::fs::lchown(&path, Some(uid), Some(gid))?;
                if !kind.is_symlink() && entry.header().mode()? & 0o6000 != 0 {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&path, fs::Permissions::from_mode(entry.header().mode()?))?;
                }
            }
        }
        crate::metadata::restore(&path, &attrs, worker)?;
    }
    // The tar end marker can precede the gzip trailer. Surface decompression
    // errors before making a snapshot reusable.
    std::io::copy(&mut tar.into_inner(), &mut std::io::sink())?;
    Ok(changes)
}

/// Portable, flattened rootfs for cross-stage reads and local/tar output.
pub fn flattened(store: &Store, image: &Image) -> Result<TempDir> {
    flattened_in(store, image, &store.root.join("work"), Extraction::Portable)
}

pub fn flattened_in(
    store: &Store,
    image: &Image,
    parent: &Path,
    mode: Extraction,
) -> Result<TempDir> {
    let dir = tempfile::tempdir_in(parent)?;
    let mode = if image.windows() {
        Extraction::Windows
    } else {
        mode
    };
    for layer in &image.layers {
        extract(store, layer, dir.path(), mode)
            .with_context(|| format!("extracting {}", layer.digest))?;
    }
    Ok(dir)
}

// A directory may span several layers and include deletions. Apply those
// layers in order, skipping e.g. the entire SDK below /app/dist. If the
// source traverses a link, its actual target can be anywhere in the image.
fn stage_directories(
    store: &Store,
    image: &Image,
    roots: &std::collections::BTreeSet<PathBuf>,
) -> Result<TempDir> {
    let _elapsed = crate::timing::start("select stage directories");
    let dir = tempfile::tempdir_in(store.root.join("work"))?;
    for layer in &image.layers {
        let changes = Changes::scan(store, layer)?;
        let mut selected = false;
        for (path, node, ..) in &changes.entries {
            for root in roots {
                if root.starts_with(path) && !matches!(node, Node::Dir) {
                    return flattened(store, image);
                }
                selected |= path.starts_with(root);
            }
        }
        // A selected layer can itself refer to an earlier layer, for
        // example via a hard link. Resolve those cases with the full tree.
        if selected && extract(store, layer, dir.path(), Extraction::Portable).is_err() {
            return flattened(store, image);
        }
    }
    Ok(dir)
}

/// Flashbake writes each path once in a native RUN or COPY layer. If that
/// layer contains the requested regular file, its header is authoritative.
/// Imported layers can contain duplicate entries and need the general path.
pub fn with_stage_file<T>(
    store: &Store,
    layer: &Descriptor,
    path: &Path,
    copy: impl FnOnce(&tar::Header, &crate::metadata::Attributes, &mut dyn Read) -> Result<T>,
) -> Result<Option<T>> {
    let index = index_path(store, layer)?;
    let mut changes = if index.try_exists()? {
        if !Changes::scan(store, layer)?
            .entries
            .iter()
            .any(|(p, n, ..)| p == path && matches!(n, Node::File))
        {
            return Ok(None);
        }
        None
    } else {
        Some(Changes::default())
    };
    let mut archive = tar::Archive::new(layer_reader(store, layer, true)?);
    let mut output = None;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = clean(&entry.path()?)?;
        if layer.internal_entry(&name) {
            continue;
        }
        if name == path && entry.header().entry_type().is_file() {
            let header = entry.header().clone();
            let attrs = crate::metadata::pax(&mut entry)?;
            output = Some(copy(&header, &attrs, &mut entry)?);
            break;
        }
        if let Some(changes) = &mut changes {
            changes.record(name, &mut entry, None)?;
        }
    }
    // A gzip checksum error must not publish a reusable COPY cache entry.
    std::io::copy(&mut archive.into_inner(), &mut std::io::sink())?;
    // The fallback needs this index to look in earlier layers. Avoid
    // decompressing the whole top layer a second time on a miss.
    if output.is_none()
        && let Some(changes) = changes
    {
        changes.save(&index)?;
    }
    Ok(output)
}

/// Resolve exact artifacts from newest layer to oldest. A common multi-stage
/// image copies one freshly built binary and never needs to extract the SDK.
pub fn stage_files(store: &Store, image: &Image, sources: &[String]) -> Result<TempDir> {
    if image.windows() {
        return flattened(store, image);
    }
    let mut needed = std::collections::BTreeSet::new();
    for src in sources {
        if src.contains(['*', '[', '?']) {
            return flattened(store, image);
        }
        let name = clean(Path::new(src))?;
        if name.as_os_str().is_empty() {
            return flattened(store, image);
        }
        needed.insert(name);
    }
    let roots = needed.clone();
    let dir = tempfile::tempdir_in(store.root.join("work"))?;
    for layer in image.layers.iter().rev() {
        let changes = Changes::scan(store, layer)?;
        let mut take = std::collections::BTreeSet::new();
        for (p, node, ..) in changes.entries.iter().rev() {
            if needed.contains(p) {
                if matches!(node, Node::Dir) {
                    return stage_directories(store, image, &roots);
                }
                if !matches!(node, Node::File) {
                    return flattened(store, image);
                }
                take.insert(p.clone());
                needed.remove(p);
            } else if !matches!(node, Node::Dir) && needed.iter().any(|f| f.starts_with(p)) {
                return flattened(store, image);
            }
        }
        if !take.is_empty() {
            for entry in tar::Archive::new(store.reader(layer)?).entries()? {
                let mut entry = entry?;
                let rel = clean(&entry.path()?)?;
                if take.contains(&rel) {
                    if !entry.header().entry_type().is_file() {
                        return flattened(store, image);
                    }
                    let attrs = crate::metadata::pax(&mut entry)?;
                    ensure!(entry.unpack_in(dir.path())?, "file outside image");
                    if entry.header().mode()? & 0o400 == 0 {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(
                            dir.path().join(&rel),
                            fs::Permissions::from_mode(0o600),
                        )?;
                    }
                    crate::metadata::restore(&dir.path().join(&rel), &attrs, false)?;
                }
            }
        }
        if needed.is_empty() {
            return Ok(dir);
        }
    }
    flattened(store, image)
}

/// Overlap decompression of large layers and metadata-heavy filesystem writes.
/// Backpressure bounds in-flight data even when a layer expands to gigabytes.
struct ReadAhead {
    blocks: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    current: std::io::Cursor<Vec<u8>>,
    eof: bool,
}
impl ReadAhead {
    fn new(mut reader: Box<dyn Read + Send>) -> Self {
        let (send, blocks) = std::sync::mpsc::sync_channel(48);
        std::thread::spawn(move || {
            loop {
                let mut buf = vec![0u8; 128 * 1024];
                match reader.read(&mut buf) {
                    Ok(n) => {
                        buf.truncate(n);
                        if send.send(Ok(buf)).is_err() || n == 0 {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = send.send(Err(e));
                        break;
                    }
                }
            }
        });
        Self {
            blocks,
            current: std::io::Cursor::default(),
            eof: false,
        }
    }
}
impl Read for ReadAhead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.eof || buf.is_empty() {
            return Ok(0);
        }
        if self.current.position() as usize == self.current.get_ref().len() {
            self.current =
                std::io::Cursor::new(self.blocks.recv().map_err(std::io::Error::other)??);
            self.eof = self.current.get_ref().is_empty();
        }
        self.current.read(buf)
    }
}

/// Keep private input trees accessible while their real modes are held in the
/// catalog. Later COPY and ADD operations still need to read these files.
pub fn unpack_files(input: impl Read, root: &Path) -> Result<Catalog> {
    unpack_tar(input, root, false)
}

pub fn merge_files(input: impl Read, root: &Path) -> Result<()> {
    unpack_tar(input, root, true).map(drop)
}

// A repeat export may encounter the previous output's read-only directories.
// Restore them on failure, even if a directory was subsequently renamed.
struct DirectoryMode(fs::File, fs::Permissions);
impl Drop for DirectoryMode {
    fn drop(&mut self) {
        let _ = self.0.set_permissions(self.1.clone());
    }
}

/// Never interpret OCI whiteouts or follow an archive link into the host.
/// Preserve ownership in the catalog without chowning files in a user's tree.
fn unpack_tar(input: impl Read, root: &Path, publish: bool) -> Result<Catalog> {
    use std::{collections::BTreeMap, os::unix::fs::PermissionsExt};
    let mut tar = tar::Archive::new(input);
    tar.set_unpack_xattrs(false);
    let mut catalog = Catalog::default();
    let mut directories = BTreeMap::new();
    let mut temporary_modes = BTreeMap::new();
    for entry in tar.entries()? {
        let mut entry = entry?;
        let rel = clean(&entry.path()?)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let path = checked_path(root, &rel)?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() || kind.is_pax_local_extensions() {
            continue;
        }
        let attrs = crate::metadata::pax(&mut entry)?;
        let info = FileInfo::read(entry.header())?;
        fs::create_dir_all(path.parent().unwrap())?;
        if !kind.is_dir() || path.is_symlink() || !path.is_dir() {
            // The local exporter may be writing to a populated directory.
            // Never recursively delete unrelated work for a file collision.
            if path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                fs::remove_dir(&path).with_context(|| {
                    format!("refusing to replace non-empty directory {}", path.display())
                })?;
            } else {
                remove(&path)?;
            }
        }
        let node = if kind.is_hard_link() {
            let name = clean(&entry.link_name()?.context("empty archive link")?)?;
            let src = checked_path(root, &name)?;
            ensure!(
                catalog.exists(&name) && fs::symlink_metadata(&src)?.is_file(),
                "hard link outside archive or target missing"
            );
            fs::hard_link(src, &path)?;
            Node::File
        } else if kind.is_fifo() || kind.is_character_special() || kind.is_block_special() {
            crate::metadata::special(&path, entry.header(), publish)?;
            crate::metadata::Device::from_header(entry.header())?.map_or(Node::File, Node::Device)
        } else if kind.is_dir() {
            fs::create_dir_all(&path)?;
            if publish {
                let current = fs::symlink_metadata(&path)?.permissions();
                if current.mode() & 0o700 != 0o700 {
                    let dir = fs::File::open(&path)?;
                    dir.set_permissions(fs::Permissions::from_mode(current.mode() | 0o700))?;
                    temporary_modes.insert(rel.clone(), DirectoryMode(dir, current));
                }
                directories.insert(rel.clone(), (info.mode & 0o777, info.mtime));
            }
            Node::Dir
        } else {
            ensure!(
                kind.is_file() || kind.is_symlink(),
                "invalid archive file {}",
                rel.display()
            );
            entry.unpack(&path)?;
            if kind.is_symlink() {
                Node::Link(fs::read_link(&path)?)
            } else {
                if !publish && info.mode & 0o400 == 0 {
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
                }
                Node::File
            }
        };
        crate::metadata::restore(&path, &attrs, false)?;
        if !attrs.is_empty() {
            catalog.attrs.insert(rel.clone(), attrs);
        }
        catalog.nodes.insert(rel, (node, info));
    }
    std::io::copy(&mut tar.into_inner(), &mut std::io::sink())?;
    for (rel, (mode, seconds)) in directories.into_iter().rev() {
        // A later archive entry can replace an earlier directory.
        let path = checked_path(root, &rel)?;
        if !path.is_symlink() && path.is_dir() {
            let time = std::time::UNIX_EPOCH
                .checked_add(std::time::Duration::from_secs(seconds))
                .context("out-of-range directory timestamp")?;
            let dir = fs::File::open(&path)?;
            dir.set_modified(time)?;
            drop(temporary_modes.remove(&rel));
            dir.set_permissions(fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(catalog)
}
