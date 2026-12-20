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
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub(crate) mod pod;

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

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub(crate) enum Node {
    #[serde(rename = "f", alias = "File")]
    File,
    #[serde(rename = "a")]
    FileAt(u64),
    #[serde(rename = "d", alias = "Dir")]
    Dir,
    #[serde(rename = "l", alias = "Link")]
    Link(PathBuf),
    #[serde(rename = "v", alias = "Device")]
    Device(crate::metadata::Device),
    #[serde(rename = "w", alias = "Whiteout")]
    Whiteout,
    #[serde(rename = "o", alias = "Opaque")]
    Opaque,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileInfo {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub mtime: u64,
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

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Changes {
    entries: Vec<(PathBuf, Node, FileInfo)>,
    users: Option<String>,
    groups: Option<String>,
    #[serde(default)]
    attrs: std::collections::BTreeMap<PathBuf, crate::metadata::Attributes>,
}

pub(crate) fn index_path(store: &Store, d: &Descriptor) -> Result<PathBuf> {
    Ok(store.root.join("indexes").join(d.snapshot_id()?))
}

/// A layer has path metadata without a scan: a local index, or a catalog
/// imported from a trusted registry cache.
pub(crate) fn indexed(store: &Store, d: &Descriptor) -> Result<bool> {
    Ok(index_path(store, d)?.try_exists()?
        || store
            .steps
            .catalogs
            .lock()
            .unwrap()
            .contains_key(&d.snapshot_id()?))
}

/// A recompressed copy of a layer has exactly the same entries. Offsets into
/// the plain tar mean nothing in a gzip stream, so the copy records files
/// without them and readers take the streaming path. Best effort: a missing
/// index is rebuilt from the blob on demand.
pub(crate) fn alias_index(store: &Store, from: &Descriptor, to: &Descriptor) -> Result<()> {
    let target = index_path(store, to)?;
    if target.try_exists()? {
        return Ok(());
    }
    let Some(mut changes) = fs::read(index_path(store, from)?)
        .ok()
        .and_then(|bytes| Changes::decode(&bytes))
    else {
        return Ok(());
    };
    for (_, node, _) in &mut changes.entries {
        if matches!(node, Node::FileAt(_)) {
            *node = Node::File;
        }
    }
    changes.save(&target)
}

#[cfg(target_os = "linux")]
pub fn needs_index(store: &Store, image: &Image) -> Result<bool> {
    for d in &image.layers {
        if !indexed(store, d)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub const ACCOUNT_LIMIT: u64 = 4 * 1024 * 1024;

impl Changes {
    // MessagePack tuples avoid JSON tokenization for every path. Keep reading
    // old v2 JSON caches and reconstruct damaged or unknown indexes from the blob.
    const MAGIC: &[u8] = b"FBI\x02";

    fn decode(bytes: &[u8]) -> Option<Self> {
        if let Some(data) = bytes.strip_prefix(Self::MAGIC) {
            rmp_serde::from_slice(data).ok()
        } else {
            serde_json::from_slice(bytes).ok()
        }
    }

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
            && let Some(index) = Self::decode(&bytes)
        {
            return Ok(index);
        }
        if let Some(bytes) = store.steps.catalogs.lock().unwrap().get(&d.snapshot_id()?)
            && let Some(index) = Self::decode(bytes)
        {
            return Ok(index);
        }
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "aarch64", target_arch = "x86_64")
        ))]
        if crate::runtime::use_pod()
            && let Some(changes) = pod::prepared(store, d)
        {
            changes.save(&path)?;
            return Ok(changes);
        }
        let mut changes = Self::default();
        let mut tar = tar::Archive::new(store.reader(d)?);
        for entry in tar.entries()? {
            let mut entry = entry?;
            let name = clean(&entry.path()?)?;
            if !d.internal_entry(&name) {
                let attrs = crate::metadata::pax(&mut entry)?;
                changes.record(name, &mut entry, None, attrs)?;
            }
        }
        std::io::copy(&mut tar.into_inner(), &mut std::io::sink())?;
        changes.save(&path)?;
        Ok(changes)
    }

    fn save(&self, path: &Path) -> Result<()> {
        let mut bytes = Self::MAGIC.to_vec();
        bytes.reserve(self.entries.len().saturating_mul(48));
        if rmp_serde::encode::write(&mut bytes, self).is_ok() {
            atomic(path, &bytes)?;
        }
        Ok(())
    }

    pub fn publish(&self, store: &Store, d: &Descriptor) -> Result<()> {
        let path = index_path(store, d)?;
        if !path.is_file() {
            self.save(&path)?;
        }
        Ok(())
    }

    pub fn add(
        &mut self,
        mut name: PathBuf,
        mut node: Node,
        info: FileInfo,
        attrs: &crate::metadata::Attributes,
    ) -> Result<()> {
        let Some(file) = name.file_name() else {
            return Ok(());
        };
        if !attrs.is_empty() {
            self.attrs.insert(name.clone(), attrs.clone());
        }
        if file == ".wh..wh..opq" {
            name.pop();
            node = Node::Opaque;
        } else if let Some(t) = file.to_str().and_then(|s| s.strip_prefix(".wh.")) {
            ensure!(!matches!(t, "" | "." | ".."), "invalid whiteout");
            name = name.with_file_name(t);
            node = Node::Whiteout;
        }
        self.entries.push((name, node, info));
        Ok(())
    }

    pub fn account(&mut self, name: &Path) -> Option<&mut Option<String>> {
        if name == Path::new("etc/passwd") {
            Some(&mut self.users)
        } else if name == Path::new("etc/group") {
            Some(&mut self.groups)
        } else {
            None
        }
    }

    // Called either by the metadata scanner, or by the extractor after
    // unpacking a regular file. In both paths the tar stream is read once.
    fn record<R: Read>(
        &mut self,
        name: PathBuf,
        entry: &mut tar::Entry<'_, R>,
        unpacked: Option<&Path>,
        attrs: crate::metadata::Attributes,
    ) -> Result<()> {
        let Some(_) = name.file_name() else {
            return Ok(());
        };
        let kind = entry.header().entry_type();
        let node = if kind.is_symlink() {
            Node::Link(entry.link_name()?.context("empty symlink")?.into_owned())
        } else if kind.is_dir() {
            Node::Dir
        } else if let Some(device) = crate::metadata::Device::from_header(entry.header())? {
            Node::Device(device)
        } else {
            if kind.is_file()
                && let Some(account) = self.account(&name)
            {
                let mut data = Vec::new();
                if let Some(path) = unpacked {
                    fs::File::open(path)?
                        .take(ACCOUNT_LIMIT)
                        .read_to_end(&mut data)?;
                } else {
                    entry.by_ref().take(ACCOUNT_LIMIT).read_to_end(&mut data)?;
                }
                *account = Some(String::from_utf8_lossy(&data).into_owned());
            }
            Node::File
        };
        let info = FileInfo::read(entry.header())?;
        self.add(name, node, info, &attrs)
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
        let pending = &image.layers[self.layers.len()..];
        // Only a layer without any path metadata is read. Download those in
        // parallel rather than one by one from the scan below.
        let mut unindexed = Vec::new();
        for d in pending {
            if store.is_remote(d) && !indexed(store, d)? {
                unindexed.push(d);
            }
        }
        store.materialize(unindexed)?;
        for layer in pending {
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

// Each extraction owns its tree. A directory is trusted only until a tar
// entry replaces it. Invalidate the entire subtree on such a replacement.
#[derive(Default)]
struct Directories(HashMap<PathBuf, Option<u64>>);

impl Directories {
    fn ensure_parent(&mut self, root: &Path, rel: &Path) -> Result<()> {
        let Some(parent) = rel.parent() else {
            return Ok(());
        };
        if parent.as_os_str().is_empty() || self.0.contains_key(parent) {
            return Ok(());
        }
        let mut dir = PathBuf::new();
        for part in parent.components() {
            ensure!(matches!(part, Component::Normal(_)), "invalid tar path");
            dir.push(part);
            if self.0.contains_key(&dir) {
                continue;
            }
            let path = root.join(&dir);
            match fs::symlink_metadata(&path) {
                Ok(m) => ensure!(
                    m.is_dir(),
                    "layer traverses non-directory {}",
                    dir.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::create_dir(&path)?,
                Err(e) => return Err(e.into()),
            }
            self.0.insert(dir.clone(), None);
        }
        Ok(())
    }

    fn invalidate(&mut self, rel: &Path) -> bool {
        if self.0.remove(rel).is_none() {
            return false;
        }
        self.0.retain(|p, _| !p.starts_with(rel));
        true
    }
}

// Match tar-rs, which restores a zero timestamp as one second after the epoch.
pub(crate) fn restore_time(path: &Path, seconds: u64) -> Result<()> {
    use nix::sys::{
        stat::{UtimensatFlags, utimensat},
        time::TimeSpec,
    };
    let time = TimeSpec::new(seconds.max(1) as _, 0);
    utimensat(
        nix::fcntl::AT_FDCWD,
        path,
        &time,
        &time,
        UtimensatFlags::NoFollowSymlink,
    )?;
    Ok(())
}

pub(crate) fn whiteout(path: &Path) -> Result<()> {
    fs::File::create_new(path)?;
    xattr::set(path, "user.overlay.whiteout", b"y")?;
    let parent = path.parent().context("missing whiteout parent")?;
    if xattr::get(parent, "user.overlay.opaque")?.is_none() {
        xattr::set(parent, "user.overlay.opaque", b"x")?;
    }
    Ok(())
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
    // First layer on a wiped root has no lower files to white out.
    PodBase,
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

/// Stage a layer in a private directory while the parent receives it.
/// Even on ENOSPC, drain exactly this frame before accepting more requests.
/// Only publish the index after the parent has verified all compressed bytes.
#[cfg(target_os = "linux")]
pub fn stream_layer(
    store: &Store,
    desc: &Descriptor,
    root: &Path,
    input: &mut impl Read,
) -> Result<()> {
    let mut frame = input.by_ref().take(desc.size);
    let result = if desc.media_type.ends_with("gzip") {
        unpack(
            store,
            desc,
            root,
            Extraction::Overlay,
            flate2::read::MultiGzDecoder::new(&mut frame),
        )
    } else if desc.media_type.ends_with("zstd") {
        zstd::Decoder::new(&mut frame)
            .map_err(anyhow::Error::from)
            .and_then(|reader| unpack(store, desc, root, Extraction::Overlay, reader))
    } else if desc.media_type.ends_with(".tar") {
        unpack(store, desc, root, Extraction::Overlay, &mut frame)
    } else {
        Err(anyhow::anyhow!(
            "unsupported layer format {}",
            desc.media_type
        ))
    };
    std::io::copy(&mut frame, &mut std::io::sink())?;
    ensure!(frame.limit() == 0, "truncated layer");
    let mut verified = [0];
    input.read_exact(&mut verified)?;
    ensure!(verified == [1], "unverified layer");
    if let Some(changes) = result? {
        changes.save(&index_path(store, desc)?)?;
    }
    Ok(())
}

// A single executable in a base layer can exceed 100 MiB. Read full blocks
// instead of forwarding thousands of short decompressor reads to write(2).
// Leave replacement semantics, special records and small files to tar-rs.
fn unpack_large(
    entry: &mut tar::Entry<'_, impl Read>,
    path: &Path,
    buffer: &mut Vec<u8>,
) -> Result<bool> {
    use std::{io::Write, os::unix::fs::PermissionsExt};
    const BLOCK: usize = 128 * 1024;
    if entry.size() < BLOCK as u64
        || !entry.header().entry_type().is_file()
        || entry.path_bytes().ends_with(b"/")
    {
        return Ok(false);
    }
    let mut file = match fs::File::create_new(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    buffer.resize(BLOCK, 0);
    let mut remaining = entry.size();
    while remaining > 0 {
        let n = remaining.min(BLOCK as u64) as usize;
        entry.read_exact(&mut buffer[..n])?;
        file.write_all(&buffer[..n])?;
        remaining -= n as u64;
    }
    if let Ok(seconds) = entry.header().mtime() {
        restore_time(path, seconds)?;
    }
    if let Ok(mode) = entry.header().mode() {
        file.set_permissions(fs::Permissions::from_mode(mode & 0o7777))?;
    }
    Ok(true)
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
    unpack_filtered(store, desc, root, mode, reader, &[], None)
}

// An opaque directory or whiteout may cover a mount several levels below it.
// Never descend through a symlink, including ones from an earlier layer.
pub(crate) fn remove_filtered(root: &Path, rel: &Path, excluded: &[PathBuf]) -> Result<()> {
    if excluded.iter().any(|e| rel.starts_with(e)) {
        return Ok(());
    }
    let path = root.join(rel);
    if !excluded.iter().any(|e| e.starts_with(rel)) {
        return remove(&path);
    }
    match fs::symlink_metadata(&path) {
        Ok(m) if m.is_dir() => {
            for child in fs::read_dir(path)? {
                remove_filtered(root, &rel.join(child?.file_name()), excluded)?;
            }
        }
        Ok(_) => bail!("non-directory above protected path {}", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(crate) fn extract_pod(
    store: &Store,
    desc: &Descriptor,
    excluded: &[PathBuf],
    first: bool,
) -> Result<()> {
    let mode = if first {
        Extraction::PodBase
    } else {
        Extraction::Seed
    };
    if let Some(changes) = unpack_filtered(
        store,
        desc,
        Path::new("/"),
        mode,
        layer_reader(store, desc, true)?,
        excluded,
        None,
    )? {
        changes.publish(store, desc)?;
    }
    Ok(())
}

// Restore only subtrees touched by discarded layers. Unknown or large
// rollbacks are cheaper to reconstruct from scratch.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub(crate) fn rollback(
    store: &Store,
    image: &Image,
    common: usize,
    removed: &[Descriptor],
    excluded: &[PathBuf],
) -> Result<bool> {
    let mut prefix = image.clone();
    prefix.layers.truncate(common);
    let catalog = Catalog::load(store, &prefix)?;
    let mut touched = std::collections::HashSet::new();
    for d in removed {
        for (name, _, _) in Changes::scan(store, d)?.entries {
            let mut path = clean(&name)?;
            while let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && !catalog.is_dir(parent)
            {
                path = parent.to_owned();
            }
            touched.insert(path);
        }
    }
    let affected = |path: &Path| path.ancestors().any(|a| touched.contains(a));
    let count = catalog.nodes.keys().filter(|p| affected(p)).count();
    if count.max(touched.len()) > catalog.nodes.len() / 2 {
        return Ok(false);
    }
    let root = Path::new("/");
    for path in &touched {
        if path.ancestors().skip(1).any(|p| touched.contains(p))
            || excluded.iter().any(|p| path.starts_with(p))
        {
            continue;
        }
        checked_path(root, path)?;
        remove_filtered(root, path, excluded)?;
    }
    if count > 0 {
        for d in &prefix.layers {
            if Changes::scan(store, d)?
                .entries
                .iter()
                .any(|(p, _, _)| affected(p))
            {
                unpack_filtered(
                    store,
                    d,
                    root,
                    Extraction::Seed,
                    layer_reader(store, d, true)?,
                    excluded,
                    Some(&affected),
                )?;
            }
        }
    }
    Ok(true)
}

fn unpack_filtered(
    store: &Store,
    desc: &Descriptor,
    root: &Path,
    mode: Extraction,
    reader: impl Read,
    excluded: &[PathBuf],
    selected: Option<&dyn Fn(&Path) -> bool>,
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
    let first = mode == Extraction::PodBase;
    let mut changes =
        ((overlay || first) && !index_path(store, desc)?.try_exists()?).then(Changes::default);
    let mut tar = tar::Archive::new(reader);
    tar.set_preserve_permissions(worker);

    tar.set_unpack_xattrs(false);
    if !overlay && !first {
        // Whiteouts apply only to previous layers, independently of tar order.
        let changes = Changes::scan(store, desc)?;
        let changes = if windows { changes.windows() } else { changes };
        for (name, node, ..) in changes.entries {
            if !matches!(node, Node::Opaque | Node::Whiteout) {
                continue;
            }
            let rel = clean(&name)?;
            if selected.is_some_and(|keep| !keep(&rel))
                || excluded.iter().any(|e| rel.starts_with(e))
            {
                continue;
            }
            let target = checked_path(root, &rel)?;
            if matches!(node, Node::Opaque) {
                if !target.is_symlink() && target.is_dir() {
                    for entry in fs::read_dir(target)? {
                        remove_filtered(root, &rel.join(entry?.file_name()), excluded)?;
                    }
                }
            } else {
                ensure!(!rel.as_os_str().is_empty(), "invalid whiteout");
                remove_filtered(root, &rel, excluded)?;
            }
        }
    }
    let mut dirs = Directories::default();
    let mut buffer = Vec::new();
    for entry in tar.entries()? {
        let mut entry = entry?;
        let rel = clean(&entry.path()?)?;
        if selected.is_some_and(|keep| !keep(&rel)) || desc.internal_entry(&rel) {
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
        if excluded.iter().any(|e| {
            rel.starts_with(e) || (!entry.header().entry_type().is_dir() && e.starts_with(&rel))
        }) {
            if let Some(changes) = &mut changes {
                let attrs = crate::metadata::pax(&mut entry)?;
                changes.record(rel.clone(), &mut entry, None, attrs)?;
            }
            crate::cli::status(format_args!(
                "[flashbake] skipping protected /{}",
                rel.display()
            ));
            continue;
        }
        let path = root.join(&rel);
        if let Some(t) = file.to_str().and_then(|s| s.strip_prefix(".wh.")) {
            if let Some(changes) = &mut changes {
                let attrs = crate::metadata::pax(&mut entry)?;
                changes.record(rel.clone(), &mut entry, None, attrs)?;
            }
            if overlay {
                dirs.ensure_parent(root, &rel)?;
                let parent = path.parent().unwrap();
                if t == ".wh..opq" {
                    xattr::set(parent, "user.overlay.opaque", b"y")?;
                } else {
                    ensure!(!matches!(t, "" | "." | ".."), "invalid whiteout");
                    whiteout(&parent.join(t))?;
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
        dirs.ensure_parent(root, &rel)?;
        let replaced_dir = !kind.is_dir() && dirs.invalidate(&rel);
        if kind.is_hard_link() {
            if let Some(changes) = &mut changes {
                let attrs = crate::metadata::pax(&mut entry)?;
                changes.record(rel.clone(), &mut entry, None, attrs)?;
            }
            let source = clean(&entry.link_name()?.context("empty hard link")?)?;
            let source = if windows {
                crate::winlayers::logical(&source).context("Windows hard link outside Files")?
            } else {
                source
            };
            ensure!(
                !excluded.iter().any(|e| source.starts_with(e)),
                "hardlink into protected path"
            );
            let link = checked_path(root, &source)?;
            ensure!(
                fs::symlink_metadata(&link)?.is_file(),
                "hard link target is not a regular file"
            );
            remove(&path)?;
            fs::hard_link(link, path)?;
            continue;
        }
        // A fresh overlay tree has no directories outside the set above.
        // tar creates files with create_new and unlinks duplicate leaves.
        if replaced_dir {
            fs::remove_dir_all(&path)?;
        } else if (!overlay || kind.is_dir())
            && let Ok(m) = fs::symlink_metadata(&path)
            && (m.is_dir() != kind.is_dir() || m.is_symlink())
        {
            remove(&path)?;
        }
        let attrs = crate::metadata::pax(&mut entry)?;
        if kind.is_fifo() || kind.is_character_special() || kind.is_block_special() {
            crate::metadata::special(&path, entry.header(), worker || mode == Extraction::Local)?;
        } else if kind.is_dir() && !worker {
            // A later entry or layer can write beneath a read-only directory.
            // Keep private staging paths accessible until final publication.
            // Catalog retains the original permissions and timestamps.
            fs::create_dir_all(&path)?;
        } else if (!overlay && excluded.is_empty())
            || !unpack_large(&mut entry, &path, &mut buffer)
                .with_context(|| format!("unpacking {}", rel.display()))?
        {
            entry
                .unpack(&path)
                .with_context(|| format!("unpacking {}", rel.display()))?;
            if !worker && kind.is_file() && entry.header().mode()? & 0o400 == 0 {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            }
        }
        if kind.is_dir() {
            dirs.0.insert(rel.clone(), entry.header().mtime().ok());
        }
        if worker {
            let uid = u32::try_from(entry.header().uid()?)?;
            let gid = u32::try_from(entry.header().gid()?)?;
            // Most rootfs entries are already owned by namespace root.
            if uid != 0 || gid != 0 || (!excluded.is_empty() && kind.is_dir()) {
                std::os::unix::fs::lchown(&path, Some(uid), Some(gid))?;
                if !kind.is_symlink() && entry.header().mode()? & 0o6000 != 0 {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&path, fs::Permissions::from_mode(entry.header().mode()?))?;
                }
            }
        }
        crate::metadata::restore(&path, &attrs, worker)?;
        if let Some(changes) = &mut changes {
            changes.record(rel, &mut entry, Some(&path), attrs)?;
        }
    }
    // The tar end marker can precede the gzip trailer. Surface decompression
    // errors before making a snapshot reusable.
    std::io::copy(&mut tar.into_inner(), &mut std::io::sink())?;
    // Creating children changes a directory's mtime. Restore only directories
    // still present after the entire layer (including replacements) is applied.
    if worker {
        for (name, mtime) in dirs.0 {
            if let Some(time) = mtime {
                restore_time(&root.join(name), time)?;
            }
        }
    }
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
    // Every layer is read in order. Fetch remote ones in parallel first.
    store.materialize(&image.layers)?;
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
    if layer.media_type.ends_with(".tar") {
        use std::io::{Seek, SeekFrom};
        let mut file = fs::File::open(store.path(layer)?)?;
        // Offsets are hints. Validate the real header, type and full path.
        // Old indexes have no offsets and still skip payloads via seek.
        if index_path(store, layer)?.is_file() {
            let changes = Changes::scan(store, layer)?;
            match changes.entries.iter().find(|(p, ..)| p == path) {
                Some((_, Node::FileAt(offset), ..)) if *offset < layer.size => {
                    file.seek(SeekFrom::Start(*offset))?;
                    let mut archive = tar::Archive::new(&mut file);
                    if let Some(Ok(mut entry)) = archive.entries()?.next()
                        && entry.header().entry_type().is_file()
                        && clean(&entry.path()?)? == path
                    {
                        let header = entry.header().clone();
                        let attrs = crate::metadata::pax(&mut entry)?;
                        return Ok(Some(copy(&header, &attrs, &mut entry)?));
                    }
                    file.rewind()?;
                }
                Some((_, Node::File | Node::FileAt(_), ..)) => {}
                _ => return Ok(None),
            }
        }
        let mut archive = tar::Archive::new(file);
        for entry in archive.entries_with_seek()? {
            let mut entry = entry?;
            let name = clean(&entry.path()?)?;
            if layer.internal_entry(&name) {
                continue;
            }
            if entry.header().entry_type().is_file() && name == path {
                let header = entry.header().clone();
                let attrs = crate::metadata::pax(&mut entry)?;
                return Ok(Some(copy(&header, &attrs, &mut entry)?));
            }
        }
        return Ok(None);
    }
    let index = index_path(store, layer)?;
    let mut changes = if index.try_exists()? {
        if !Changes::scan(store, layer)?
            .entries
            .iter()
            .any(|(p, n, ..)| p == path && matches!(n, Node::File | Node::FileAt(_)))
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
            let attrs = crate::metadata::pax(&mut entry)?;
            changes.record(name, &mut entry, None, attrs)?;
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
                if !matches!(node, Node::File | Node::FileAt(_)) {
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
    blocks: std::sync::mpsc::Receiver<std::io::Result<(Vec<u8>, usize)>>,
    spare: std::sync::mpsc::SyncSender<Vec<u8>>,
    current: Vec<u8>,
    filled: std::ops::Range<usize>,
    eof: bool,
}
impl ReadAhead {
    fn new(mut reader: Box<dyn Read + Send>) -> Self {
        let (send, blocks) = std::sync::mpsc::sync_channel(8);
        let (spare, recycle) = std::sync::mpsc::sync_channel(8);
        std::thread::spawn(move || {
            loop {
                let mut buf = recycle.try_recv().unwrap_or_else(|_| vec![0u8; 128 * 1024]);
                match reader.read(&mut buf) {
                    Ok(n) => {
                        if send.send(Ok((buf, n))).is_err() || n == 0 {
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
            spare,
            current: Vec::new(),
            filled: 0..0,
            eof: false,
        }
    }
}
impl Read for ReadAhead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.eof || buf.is_empty() {
            return Ok(0);
        }
        if self.filled.is_empty() {
            if !self.current.is_empty() {
                let _ = self.spare.try_send(std::mem::take(&mut self.current));
            }
            let (block, n) = self.blocks.recv().map_err(std::io::Error::other)??;
            self.current = block;
            self.filled = 0..n;
            self.eof = n == 0;
        }
        let n = (&self.current[self.filled.clone()]).read(buf)?;
        self.filled.start += n;
        Ok(n)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn test_store(root: &Path) -> Store {
        Store::locked_in(root, false).unwrap()
    }

    #[test]
    fn recompressed_layers_inherit_an_index_without_offsets() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(tmp.path(), false).unwrap();
        let blob = |c: char, media: &str| Descriptor {
            digest: format!("sha256:{}", c.to_string().repeat(64)),
            media_type: media.into(),
            size: 1,
            extra: Default::default(),
        };
        let plain = blob('a', crate::store::LAYER);
        let packed = blob('b', &format!("{}+gzip", crate::store::LAYER));
        let info = FileInfo {
            uid: 0,
            gid: 0,
            mode: 0o644,
            mtime: 0,
        };
        let changes = Changes {
            entries: vec![
                ("bin".into(), Node::Dir, info),
                ("bin/app".into(), Node::FileAt(512), info),
            ],
            ..Default::default()
        };
        changes.save(&index_path(&store, &plain).unwrap()).unwrap();
        alias_index(&store, &plain, &packed).unwrap();
        let copy =
            Changes::decode(&fs::read(index_path(&store, &packed).unwrap()).unwrap()).unwrap();
        assert_eq!(copy.entries[0].1, Node::Dir);
        assert_eq!(copy.entries[1].1, Node::File);
        // Without a source index there is nothing to alias.
        let other = blob('c', crate::store::LAYER);
        alias_index(&store, &other, &blob('d', crate::store::LAYER)).unwrap();
        assert!(!index_path(&store, &blob('d', "")).unwrap().exists());
    }

    #[test]
    fn legacy_and_compact_indexes_agree() {
        let info = r#"{"uid":0,"gid":0,"mode":493,"mtime":0}"#;
        let data = format!(
            r#"{{"entries":[["etc","Dir",{info}],["etc/a",{{"Link":"b"}},{info}],["etc/b","File",{info}],["old","Whiteout",{info}],["dir","Opaque",{info}]],"users":"user","groups":null,"attrs":{{}}}}"#
        );
        let old = Changes::decode(data.as_bytes()).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index");
        old.save(&path).unwrap();
        let bytes = fs::read(path).unwrap();
        assert!(bytes.starts_with(Changes::MAGIC) && bytes.len() < data.len());
        let new = Changes::decode(&bytes).unwrap();
        assert_eq!(new.entries, old.entries);
        assert_eq!(new.users, old.users);
        assert!(Changes::decode(&bytes[..bytes.len() - 1]).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn large_file_extraction_checks_size_modes_and_replaced_symlinks() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let store = test_store(temp.path());
        let d = Descriptor {
            digest: format!("sha256:{}", "0".repeat(64)),
            media_type: crate::store::LAYER.into(),
            size: 0,
            extra: Default::default(),
        };
        let outside = temp.path().join("outside");
        fs::write(&outside, "unchanged").unwrap();
        let mut archive = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_uid(0);
        h.set_gid(0);
        h.set_mode(0o751);
        h.set_mtime(712);
        let mut link = h.clone();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        archive.append_link(&mut link, "alias", &outside).unwrap();
        let data = vec![47; 256 * 1024 + 19];
        h.set_size(data.len() as u64);
        for name in ["file", "alias"] {
            archive.append_data(&mut h, name, data.as_slice()).unwrap();
        }
        let tar = archive.into_inner().unwrap();
        let out = tempfile::tempdir().unwrap();
        unpack(&store, &d, out.path(), Extraction::Overlay, tar.as_slice()).unwrap();
        for name in ["file", "alias"] {
            let path = out.path().join(name);
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(meta.is_file());
            assert_eq!(meta.mode() & 0o777, 0o751);
            assert_eq!(meta.mtime(), 712);
            assert_eq!(fs::read(path).unwrap(), data);
        }
        assert_eq!(fs::read_to_string(&outside).unwrap(), "unchanged");
        let truncated = tempfile::tempdir().unwrap();
        assert!(
            unpack(
                &store,
                &d,
                truncated.path(),
                Extraction::Overlay,
                &tar[..160 * 1024]
            )
            .is_err()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replacing_an_ancestor_invalidates_all_cached_descendants() {
        let temp = tempfile::tempdir().unwrap();
        let store = test_store(temp.path());
        let root = tempfile::tempdir().unwrap();
        let d = Descriptor {
            digest: format!("sha256:{}", "0".repeat(64)),
            media_type: crate::store::LAYER.into(),
            size: 0,
            extra: Default::default(),
        };
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(outside.path().join("child")).unwrap();
        let mut archive = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(0);
        h.set_mode(0o644);
        h.set_mtime(1);
        h.set_uid(0);
        h.set_gid(0);
        archive
            .append_data(&mut h, "a/child/first", std::io::empty())
            .unwrap();
        let mut link = h.clone();
        link.set_entry_type(tar::EntryType::Symlink);
        archive.append_link(&mut link, "a", outside.path()).unwrap();
        archive
            .append_data(&mut h, "a/child/escaped", std::io::empty())
            .unwrap();
        let bytes = archive.into_inner().unwrap();
        let result = unpack(&store, &d, root.path(), Extraction::Overlay, &bytes[..]);
        assert!(result.is_err());
        assert!(root.path().join("a").is_symlink());
        assert!(!outside.path().join("child/escaped").exists());
    }
}
