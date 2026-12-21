//! Select files without following symlinks out of the build context.
use crate::{
    metadata::{self, Attributes},
    permissions::Mode,
    rootfs::{
        ACCOUNT_LIMIT, Catalog, Changes, Digests, FileInfo, Node, clean, note_digest, resolve,
    },
    store::{Descriptor, DigestWriter, Image, Layer, LayerTar, Store, key},
};
use anyhow::{Context, Result, bail, ensure};
use globset::{GlobBuilder, GlobMatcher};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use walkdir::{WalkDir, os::unix::FileTypeExt as _};

#[cfg(test)]
mod ignore_tests;
#[cfg(test)]
mod source_tests;
mod stat_cache;
pub use stat_cache::Memo;
use stat_cache::{Stamp, StatCache};

fn regular(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "not a regular file: {}",
        path.display()
    );
    Ok(file)
}

// A cache lookup may retain up to this many source bytes for the tar pass.
// Larger files are checked against the lookup digest when reopened.
const COPY_BUFFER_LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Default)]
struct CopyInput {
    digest: String,
    bytes: Option<Vec<u8>>,
}

impl CopyInput {
    /// `strict` rejects a file whose stamp changed while it was hashed. A
    /// matching stamp lets the digest serve later COPY steps of this build.
    fn prepare(&mut self, item: &Item, strict: bool, memo: Option<&Memo>) -> Result<()> {
        self.digest = match &item.source {
            Source::File(p) => {
                #[cfg(test)]
                tests::HASHED.with(|n| n.set(n.get() + 1));
                let mut file = regular(p)?.take(item.size.saturating_add(1));
                let mut writer = DigestWriter::new(io::sink());
                let size = if let Some(data) = &mut self.bytes {
                    file.read_exact(data)?;
                    writer.write_all(data)?;
                    file.get_ref().metadata()?.len()
                } else {
                    io::copy(
                        &mut io::BufReader::with_capacity(128 * 1024, &mut file),
                        &mut writer,
                    )?
                };
                ensure!(size == item.size, "source changed: {}", p.display());
                let digest = writer.digest();
                if let Some(stamp) = &item.stamp {
                    let same = Stamp::of(&file.get_ref().metadata()?) == **stamp;
                    ensure!(same || !strict, "source changed: {}", p.display());
                    if same && let Some(memo) = memo {
                        memo.remember(stamp, &digest);
                    }
                }
                digest
            }
            other => key(other)?,
        };
        Ok(())
    }
}

fn append_file<W: Write>(
    tar: &mut tar::Builder<W>,
    changes: Option<&mut Changes>,
    header: &mut tar::Header,
    path: &Path,
    mut reader: impl Read,
) -> Result<()> {
    // Capture account databases from the bytes entering the tar even if the
    // context changes immediately afterwards. No other file needs buffering.
    if let Some(account) = changes.and_then(|c| c.account(path)) {
        let mut bytes = Vec::new();
        reader
            .by_ref()
            .take(ACCOUNT_LIMIT)
            .read_to_end(&mut bytes)?;
        *account = Some(String::from_utf8_lossy(&bytes).into_owned());
        tar.append_data(header, path, bytes.as_slice().chain(reader))?;
    } else {
        tar.append_data(header, path, reader)?;
    }
    Ok(())
}

// On a cache miss the file is opened a second time for tar. Check what
// actually went into the archive before recording it under the earlier key.
struct CheckedReader<R> {
    input: R,
    digest: DigestWriter<io::Sink>,
}
impl<R: Read> Read for CheckedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(buf)?;
        self.digest.write_all(&buf[..n])?;
        Ok(n)
    }
}

// A decompressor may return a short block anywhere. Feed the tar writer
// the same full reads as a regular file so gzip produces identical bytes.
struct ArtifactReader<'a>(io::Take<&'a mut dyn Read>);

impl Read for ArtifactReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.limit().min(buf.len() as u64) as usize;
        self.0.read_exact(&mut buf[..n])?;
        Ok(n)
    }
}

fn pattern(s: &str) -> Result<GlobMatcher> {
    Ok(GlobBuilder::new(s)
        .literal_separator(true)
        .backslash_escape(true)
        .build()?
        .compile_matcher())
}

#[derive(Default)]
pub struct Ignore(Vec<(regex::bytes::Regex, bool)>);
impl Ignore {
    pub fn load(root: &Path, file: &Path) -> Result<Self> {
        let mut path = file.as_os_str().to_owned();
        path.push(".dockerignore");
        let mut path = PathBuf::from(path);
        if !path.try_exists()? {
            path = root.join(".dockerignore");
        }
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        if let Ok(rel) = path.strip_prefix(root) {
            path = resolve(root, rel)?;
        }
        let mut text = String::new();
        regular(&path)?.read_to_string(&mut text)?;
        Self::parse(&text)
    }
    pub fn parse(text: &str) -> Result<Self> {
        Self::patterns(
            text.trim_start_matches('\u{feff}')
                .lines()
                .filter(|l| !l.starts_with('#')),
        )
    }

    fn patterns<'a>(lines: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        // Go decodes each invalid UTF-8 byte of a file name as one rune, so
        // Docker's wildcards match names that are not UTF-8. Match bytes too.
        const ANY: &str = "(?-u:.)*";
        const NAME: &str = "(?-u:[^/])*";
        const CHAR: &str = "(?:[^/]|(?-u:[\\x80-\\xff]))";
        let mut rules = Vec::new();
        for line in lines {
            let raw = line.trim();
            let include = raw.starts_with('!');
            let rule = raw.strip_prefix('!').unwrap_or(raw).trim();
            ensure!(
                !include || !rule.is_empty(),
                "invalid exclusion pattern '!'"
            );
            // Clean the rule like Go's filepath.Clean, then drop the leading
            // `/`: `..` never climbs above a rooted rule, so `/../x` is `x`.
            let rooted = rule.starts_with('/');
            let mut pieces = Vec::new();
            for component in rule.split('/') {
                match component {
                    "." | "" => {}
                    ".." if !pieces.is_empty() && pieces.last() != Some(&"..") => {
                        pieces.pop();
                    }
                    ".." if rooted => {}
                    _ => pieces.push(component),
                }
            }
            if pieces.is_empty() {
                continue;
            }
            let rule = pieces.join("/");
            let mut pattern = String::from(r"(?s)\A");
            let leading_suffix = rule.starts_with("**") && !rule.starts_with("**/");
            let mut chars = rule.chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    '*' if chars.next_if_eq(&'*').is_some() => {
                        let slash = chars.next_if_eq(&'/').is_some();
                        if chars.peek().is_none() {
                            pattern.push_str(ANY);
                        } else if slash || !leading_suffix {
                            pattern.push_str(&format!("(?:{ANY}/)?"));
                        } else {
                            pattern.push_str(ANY);
                        }
                    }
                    '*' => pattern.push_str(NAME),
                    '?' => pattern.push_str(CHAR),
                    '[' => {
                        pattern.push('[');
                        loop {
                            let c = chars
                                .next()
                                .context("unclosed character class in ignore pattern")?;
                            pattern.push(c);
                            if c == '\\' {
                                pattern.push(
                                    chars.next().context("missing escape in character class")?,
                                );
                            } else if c == ']' {
                                break;
                            }
                        }
                    }
                    '\\' => pattern.push_str(&regex::escape(
                        &chars
                            .next()
                            .context("trailing escape in ignore pattern")?
                            .to_string(),
                    )),
                    c => pattern.push_str(&regex::escape(&c.to_string())),
                }
            }
            pattern.push_str(r"\z");
            rules.push((regex::bytes::Regex::new(&pattern)?, include));
        }
        Ok(Self(rules))
    }
    pub(crate) fn excluded(&self, p: &Path) -> bool {
        if self.0.is_empty() {
            return false;
        }
        // A parent match belongs to its individual rule. A later exception
        // may re-include the directory, then exclude one of its children.
        let mut inherited = vec![false; self.0.len()];
        let mut excluded = false;
        for path in p
            .ancestors()
            .filter(|p| !p.as_os_str().is_empty())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            excluded = false;
            for (hit, (pattern, include)) in inherited.iter_mut().zip(&self.0) {
                if !*hit && *include == excluded {
                    *hit = pattern.is_match(path.as_os_str().as_encoded_bytes());
                }
                if *hit {
                    excluded = !include;
                }
            }
        }
        excluded
    }
    pub(crate) fn can_prune(&self, p: &Path) -> bool {
        self.excluded(p) && !self.has_exceptions()
    }
    pub(crate) fn has_exceptions(&self) -> bool {
        self.0.iter().any(|(_, include)| *include)
    }
}

#[derive(Clone, Debug, Serialize)]
enum Source {
    Directory,
    File(PathBuf),
    Link(PathBuf),
    Hardlink(PathBuf),
    Fifo,
    Device(metadata::Device),
    #[cfg(target_os = "linux")]
    Whiteout,
}
#[derive(Clone, Debug, Serialize)]
pub struct Item {
    path: PathBuf,
    source: Source,
    mode: u32,
    uid: u32,
    gid: u32,
    size: u64,
    attrs: Attributes,
    mtime: u64,
    #[serde(skip)]
    inode: Option<(u64, u64)>,
    #[serde(skip)]
    stamp: Option<Box<Stamp>>,
}

pub type Hardlinks = BTreeMap<((u64, u64), u32, u32, u32), PathBuf>;

impl Item {
    pub fn payload(items: &[Self]) -> u64 {
        items
            .iter()
            .fold(0, |sum, item| sum.saturating_add(item.size))
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
    pub fn dir(path: PathBuf, uid: u32, gid: u32) -> Self {
        Self::dir_with_mode(path, uid, gid, 0o755)
    }

    pub fn dir_with_mode(path: PathBuf, uid: u32, gid: u32, mode: u32) -> Self {
        Self {
            path,
            source: Source::Directory,
            mode,
            uid,
            gid,
            size: 0,
            attrs: Attributes::new(),
            mtime: 0,
            inode: None,
            stamp: None,
        }
    }
    #[cfg(target_os = "linux")]
    pub fn whiteout(path: PathBuf) -> Self {
        Self {
            path,
            source: Source::Whiteout,
            mode: 0,
            uid: 0,
            gid: 0,
            size: 0,
            attrs: Attributes::new(),
            mtime: 0,
            inode: None,
            stamp: None,
        }
    }
    pub fn from_disk(
        src: &Path,
        path: PathBuf,
        owner: Option<(u32, u32)>,
        mode: Option<u32>,
    ) -> Result<Self> {
        let meta = fs::symlink_metadata(src)?;
        Self::with_metadata(src, path, owner, mode, &meta)
    }

    pub fn with_metadata(
        src: &Path,
        path: PathBuf,
        owner: Option<(u32, u32)>,
        mode: Option<u32>,
        meta: &fs::Metadata,
    ) -> Result<Self> {
        let (uid, gid) = owner.unwrap_or((meta.uid(), meta.gid()));
        let source = if meta.is_symlink() {
            Source::Link(fs::read_link(src)?)
        } else if meta.is_dir() {
            Source::Directory
        } else if meta.is_file() {
            Source::File(src.to_owned())
        } else if meta.file_type().is_fifo() {
            Source::Fifo
        } else if meta.file_type().is_char_device() || meta.file_type().is_block_device() {
            let (major, minor) = metadata::device_numbers(meta.rdev());
            ensure!(major != 0 || minor != 0, "0:0 is reserved for whiteouts");
            Source::Device(metadata::Device {
                block: meta.file_type().is_block_device(),
                major,
                minor,
            })
        } else {
            bail!("unsupported special file {}", src.display())
        };
        Ok(Self {
            path,
            source,
            mode: mode.unwrap_or(meta.mode() & 0o7777),
            uid,
            gid,
            size: if meta.is_file() { meta.len() } else { 0 },
            attrs: metadata::attributes(src)?,
            mtime: 0,
            inode: (meta.is_file() && meta.nlink() > 1).then_some((meta.dev(), meta.ino())),
            stamp: None,
        })
    }

    pub fn deduplicate(&mut self, links: &mut Hardlinks) {
        if let Some(inode) = self.inode {
            let key = (inode, self.uid, self.gid, self.mode);
            if let Some(first) = links.get(&key) {
                self.source = Source::Hardlink(first.clone());
                self.size = 0;
            } else {
                links.insert(key, self.path.clone());
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub fn append(&self, tar: &mut LayerTar<'_>, changes: &mut Changes) -> Result<()> {
        self.append_layer(tar, changes, None, false)
    }

    fn append_layer(
        &self,
        tar: &mut LayerTar<'_>,
        changes: &mut Changes,
        input: Option<&mut CopyInput>,
        windows: bool,
    ) -> Result<()> {
        self.append_tracked(tar, changes, input, windows, None)
    }

    /// Also record what this entry means for content digests of the layer.
    fn append_tracked(
        &self,
        tar: &mut LayerTar<'_>,
        changes: &mut Changes,
        mut input: Option<&mut CopyInput>,
        windows: bool,
        digests: Option<&mut Digests>,
    ) -> Result<()> {
        let offset = tar.get_ref().offset();
        self.append_to(tar, Some(changes), input.as_deref_mut(), windows)?;
        if let Some(digests) = digests {
            match &self.source {
                Source::File(_) => {
                    let digest = input.map(|i| i.digest.clone()).filter(|d| !d.is_empty());
                    note_digest(digests, &self.path, digest, None);
                }
                Source::Hardlink(target) => note_digest(digests, &self.path, None, Some(target)),
                _ => note_digest(digests, &self.path, None, None),
            }
        }
        let node = match &self.source {
            Source::Directory => Node::Dir,
            Source::Link(dest) => Node::Link(dest.clone()),
            Source::Device(dev) => Node::Device(*dev),
            Source::File(_) => offset.map_or(Node::File, Node::FileAt),
            Source::Hardlink(_) | Source::Fifo => Node::File,
            #[cfg(target_os = "linux")]
            Source::Whiteout => Node::File,
        };
        let info = FileInfo {
            uid: self.uid,
            gid: self.gid,
            mode: self.mode & 0o7777,
            mtime: self.mtime,
        };
        changes.add(self.path.clone(), node, info, &self.attrs)
    }

    fn append_to<W: Write>(
        &self,
        tar: &mut tar::Builder<W>,
        changes: Option<&mut Changes>,
        input: Option<&mut CopyInput>,
        windows: bool,
    ) -> Result<()> {
        let mut h = tar::Header::new_gnu();
        h.set_uid(self.uid as u64);
        h.set_gid(self.gid as u64);
        h.set_mode(self.mode);
        h.set_size(self.size);
        h.set_mtime(self.mtime);
        if windows {
            let dir = matches!(self.source, Source::Directory);
            ensure!(
                dir || matches!(
                    self.source,
                    Source::File(_) | Source::Hardlink(_) | Source::Link(_)
                ),
                "unsupported Windows special file {}",
                self.path.display()
            );
            crate::winlayers::header(
                tar,
                &mut h,
                dir,
                dir || matches!(self.source, Source::File(_)),
            )?;
        } else {
            metadata::emit(tar, &self.attrs)?;
        }
        match &self.source {
            Source::Hardlink(dest) => {
                h.set_entry_type(tar::EntryType::Link);
                tar.append_link(&mut h, &self.path, dest)?;
            }
            Source::Fifo => {
                h.set_entry_type(tar::EntryType::Fifo);
                tar.append_data(&mut h, &self.path, io::empty())?;
            }
            Source::Device(metadata::Device {
                block,
                major,
                minor,
            }) => {
                h.set_entry_type(if *block {
                    tar::EntryType::Block
                } else {
                    tar::EntryType::Char
                });
                h.set_device_major(*major)?;
                h.set_device_minor(*minor)?;
                tar.append_data(&mut h, &self.path, io::empty())?;
            }
            Source::Link(dest) => {
                h.set_entry_type(tar::EntryType::Symlink);
                tar.append_link(&mut h, &self.path, dest)?;
            }
            Source::Directory => {
                h.set_entry_type(tar::EntryType::Directory);
                tar.append_data(&mut h, &self.path, io::empty())?;
            }
            Source::File(p) => {
                if let Some(bytes) = input.as_ref().and_then(|i| i.bytes.as_deref()) {
                    append_file(tar, changes, &mut h, &self.path, bytes)?;
                } else {
                    let mut file = regular(p)?.take(self.size);
                    if let Some(input) = input {
                        let mut reader = CheckedReader {
                            input: io::BufReader::with_capacity(128 * 1024, &mut file),
                            digest: DigestWriter::new(io::sink()),
                        };
                        append_file(tar, changes, &mut h, &self.path, &mut reader)?;
                        let digest = reader.digest.digest();
                        if input.digest.is_empty() {
                            input.digest = digest;
                        } else {
                            ensure!(
                                digest == input.digest,
                                "{} changed during build",
                                p.display()
                            );
                        }
                    } else {
                        let mut reader = io::BufReader::with_capacity(128 * 1024, &mut file);
                        append_file(tar, changes, &mut h, &self.path, &mut reader)?;
                    }
                    ensure!(
                        file.limit() == 0 && file.into_inner().metadata()?.len() == self.size,
                        "{} changed during build",
                        p.display()
                    );
                }
            }
            #[cfg(target_os = "linux")]
            Source::Whiteout => {
                tar.append_data(&mut h, &self.path, io::empty())?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Default, Serialize)]
pub struct Copy {
    pub sources: Vec<String>,
    pub dest: String,
    pub owner: Option<String>,
    pub mode: Option<Mode>,
    pub exclude: Vec<String>,
    pub parents: bool,
    pub link: bool,
    pub from: Option<String>,
}

impl Copy {
    fn destination<'a>(
        &self,
        store: &Store,
        image: &Image,
        cache: &'a mut Catalog,
        empty: &'a Catalog,
    ) -> Result<(&'a Catalog, PathBuf, u32, u32)> {
        let named = self
            .owner
            .as_ref()
            .is_some_and(|s| s.split(':').any(|v| v.parse::<u32>().is_err()));
        // With --link, BuildKit preserves existing ancestor modes/owners
        // when --chmod is set. --chown alone still builds a detached tree.
        let preserve_dirs = self.mode.is_some() && self.dest.trim_matches('/').contains('/');
        let catalog = if !self.link || named || preserve_dirs {
            cache.update(store, image)?;
            &*cache
        } else {
            empty
        };
        let (uid, gid, _) = catalog.owner(self.owner.as_deref().unwrap_or(""), true)?;
        let view = if self.link { empty } else { catalog };
        let dest = view.destination(&self.dest)?;
        Ok((if preserve_dirs { catalog } else { view }, dest, uid, gid))
    }

    /// Stream one exact artifact directly into the destination tar. No
    /// temporary file, source image catalog, or second decompression pass.
    pub fn stream_file(
        &self,
        store: &Store,
        layer: &Descriptor,
        image: &Image,
        cache: &mut Catalog,
        gzip_level: Option<u8>,
    ) -> Result<Option<Layer>> {
        let [src] = self.sources.as_slice() else {
            return Ok(None);
        };
        if self.parents
            || !self.exclude.is_empty()
            || src.contains(['*', '?', '['])
            || src.is_empty()
        {
            return Ok(None);
        }
        let source = clean(Path::new(src))?;
        let Some(name) = source.file_name() else {
            return Ok(None);
        };
        crate::rootfs::with_stage_file(store, layer, &source, |header, attrs, contents| {
            let _elapsed = crate::timing::start("stream stage file");
            let empty = Catalog::default();
            let (view, mut target, uid, gid) = self.destination(store, image, cache, &empty)?;
            if self.dest.ends_with('/') || (!self.link && view.is_dir(&target)) {
                target.push(name);
            }
            let mut parents = BTreeMap::new();
            add_parents(&mut parents, view, &target, uid, gid, self)?;
            let mut h = tar::Header::new_gnu();
            let (target_uid, target_gid) = if self.owner.is_some() {
                (uid, gid)
            } else {
                (header.uid()?.try_into()?, header.gid()?.try_into()?)
            };
            h.set_uid(target_uid.into());
            h.set_gid(target_gid.into());
            let original = header.mode()? & 0o7777;
            let mode = self
                .mode
                .as_ref()
                .map_or(Ok(original), |m| m.apply(original, false))?;
            h.set_mode(mode);
            h.set_mtime(0);
            let size = header.size()?;
            h.set_size(size);
            let mut changes = Changes::default();
            let layer = store.make_layer(gzip_level, size, |tar| {
                for dir in parents.values() {
                    dir.append_layer(tar, &mut changes, None, false)?;
                }
                let offset = tar.get_ref().offset();
                metadata::emit(tar, attrs)?;
                let input = ArtifactReader(contents.take(size));
                append_file(tar, Some(&mut changes), &mut h, &target, input)?;
                changes.add(
                    target.clone(),
                    offset.map_or(Node::File, Node::FileAt),
                    FileInfo {
                        uid: target_uid,
                        gid: target_gid,
                        mode: mode & 0o7777,
                        mtime: 0,
                    },
                    attrs,
                )
            })?;
            changes.publish(store, &layer.blob)?;
            Ok(layer)
        })
    }
}

/// The entry a layer must repeat for an existing directory above its
/// changes. Each tar is unpacked separately for OverlayFS, so an implicit
/// parent would shadow the lower directory as root:root 0755.
pub(crate) fn existing_parent(view: &Catalog, parent: &Path) -> Result<Option<Item>> {
    let (uid, gid) = view.ids(parent).context("missing parent owner")?;
    let (mode, mtime) = view.mode_time(parent).context("missing parent mode")?;
    let attrs = view.attrs(parent);
    if (uid, gid, mode) == (0, 0, 0o755) && attrs.is_none() {
        return Ok(None);
    }
    let mut dir = Item::dir_with_mode(parent.to_owned(), uid, gid, mode);
    dir.mtime = mtime;
    dir.attrs = attrs.cloned().unwrap_or_default();
    Ok(Some(dir))
}

/// The group of the nearest existing directory above `path`, if that
/// directory is setgid. A new directory below it inherits both, like mkdir.
fn setgid_group(items: &BTreeMap<PathBuf, Item>, view: &Catalog, path: &Path) -> Option<u32> {
    for p in path.ancestors().skip(1) {
        if let Some(item) = items.get(p) {
            return (item.mode & 0o2000 != 0).then_some(item.gid);
        }
        if p.as_os_str().is_empty() {
            return None;
        }
        if view.is_dir(p) {
            return view
                .mode_time(p)
                .filter(|(m, _)| m & 0o2000 != 0)
                .and(view.ids(p))
                .map(|(_, g)| g);
        }
    }
    None
}

impl Item {
    /// BuildKit creates new directories with mkdir and chowns them only for
    /// --chown, so they keep the setgid bit and otherwise the group.
    fn inherit_setgid(&mut self, group: Option<u32>, spec: &Copy) {
        if let Some(group) = group {
            self.mode |= 0o2000;
            if spec.owner.is_none() {
                self.gid = group;
            }
        }
    }
}

fn add_parents(
    items: &mut BTreeMap<PathBuf, Item>,
    view: &Catalog,
    path: &Path,
    uid: u32,
    gid: u32,
    spec: &Copy,
) -> Result<()> {
    ensure!(
        !path
            .iter()
            .any(|c| c.as_encoded_bytes().starts_with(b".wh.")),
        "COPY destination reserved for OCI whiteouts"
    );
    let setgid_group = setgid_group(items, view, path);
    for parent in path.ancestors().skip(1) {
        if parent.as_os_str().is_empty() || items.contains_key(parent) {
            break;
        }
        if view.is_dir(parent) {
            if let Some(dir) = existing_parent(view, parent)? {
                items.insert(parent.to_owned(), dir);
            }
            continue;
        }
        ensure!(
            spec.link || !view.exists(parent),
            "COPY cannot create a directory over {}",
            parent.display()
        );
        let mut dir = Item::dir(parent.to_owned(), uid, gid);
        dir.inherit_setgid(setgid_group, spec);
        // BuildKit uses numeric --chmod for newly created ancestors too.
        if let Some(Mode::Octal(bits)) = &spec.mode {
            dir.mode = *bits;
        }
        items.insert(parent.to_owned(), dir);
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub struct ContextFiles<'a> {
    pub root: &'a Path,
    pub ignore: &'a Ignore,
    pub source_catalog: Option<&'a Catalog>,
    pub store: &'a Store,
}
impl ContextFiles<'_> {
    /// Only check literal context paths. Globs, parameters and remote sources
    /// are resolved later, with the arguments of the selected build stage.
    pub fn ignored_literal(&self, raw: &str) -> Result<bool> {
        if self.ignore.0.is_empty() || raw.contains(['$', '*', '?', '[']) || raw.contains("://") {
            return Ok(false);
        }
        let Ok(rel) = clean(Path::new(raw)) else {
            return Ok(false);
        };
        if !self.ignore.excluded(&rel) {
            return Ok(false);
        }
        Ok(!self.selectable(&self.root.join(&rel), &resolve(self.root, &rel)?)?)
    }

    fn allowed(&self, p: &Path) -> bool {
        (!p.starts_with(&self.store.root) || self.root.starts_with(&self.store.root))
            && !self.ignore.excluded(p.strip_prefix(self.root).unwrap())
    }
    fn walk<'a>(
        &'a self,
        p: &'a Path,
    ) -> impl Iterator<Item = Result<walkdir::DirEntry, walkdir::Error>> + 'a {
        self.walk_filtered(p, None)
    }
    fn walk_filtered<'a>(
        &'a self,
        p: &'a Path,
        excludes: Option<&'a Ignore>,
    ) -> impl Iterator<Item = Result<walkdir::DirEntry, walkdir::Error>> + 'a {
        WalkDir::new(p)
            .follow_links(false)
            .follow_root_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(move |e| {
                if e.depth() > 0
                    && excludes.is_some_and(|x| x.can_prune(e.path().strip_prefix(p).unwrap()))
                {
                    return false;
                }
                (!e.path().starts_with(&self.store.root) || self.root.starts_with(&self.store.root))
                    && !self
                        .ignore
                        .can_prune(e.path().strip_prefix(self.root).unwrap())
            })
    }
    // BuildKit materializes excluded parents when an exception keeps a
    // descendant. They can be selected explicitly or as a glob match, but
    // their other children must still be filtered by the original rules.
    fn selectable(&self, original: &Path, resolved: &Path) -> Result<bool> {
        if self.allowed(original) && self.allowed(resolved) {
            return Ok(true);
        }
        if original != resolved
            || !self.ignore.0.iter().any(|(_, include)| *include)
            || !resolved.is_dir()
        {
            return Ok(false);
        }
        for entry in self.walk(resolved).skip(1) {
            if self.allowed(entry?.path()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn expand(&self, s: &str) -> Result<Vec<(PathBuf, PathBuf)>> {
        ensure!(!s.is_empty(), "empty COPY source");
        let rel = clean(Path::new(s))?;
        let mut matches = Vec::new();
        if s.contains(['*', '?', '[']) {
            let pat = pattern(rel.to_str().context("non-UTF8 glob")?)?;
            for e in self.walk(self.root) {
                let p = e?.into_path();
                let rel = p.strip_prefix(self.root)?;
                if !rel.as_os_str().is_empty() && pat.is_match(rel) {
                    let resolved = resolve(self.root, rel)?;
                    if !self.selectable(&p, &resolved)? {
                        ensure!(!self.allowed(&p), "COPY {s}: file missing or ignored");
                        continue;
                    }
                    ensure!(resolved.try_exists()?, "COPY {s}: missing file");
                    matches.push((p, resolved));
                }
            }
        } else {
            let original = self.root.join(&rel);
            let path = resolve(self.root, &rel)?;
            ensure!(
                path.try_exists()? && self.selectable(&original, &path)?,
                "COPY {s}: file missing or excluded from build context"
            );
            matches.push((original, path));
        }
        Ok(matches)
    }

    pub fn copy(
        &self,
        image: &Image,
        cache: &mut Catalog,
        spec: &Copy,
        no_cache: bool,
        gzip_level: Option<u8>,
    ) -> Result<(Layer, bool)> {
        let stats = (!no_cache && self.source_catalog.is_none())
            .then(|| StatCache::open(self, &spec.sources))
            .flatten();
        let items = self.collect_inner(image, cache, spec)?;
        // COPY --link must not deduplicate source entries. Windows layers
        // carry their own metadata files and are never deduplicated.
        let base = (!spec.link && !image.windows()).then_some(cache);
        self.layer_with_cache(
            items.into_values().collect(),
            gzip_level,
            no_cache,
            image.windows(),
            stats,
            base,
            self.memo(),
        )
    }

    // Digests of files in the real build context can serve every COPY of
    // this build. Stage outputs and archives live in temporary trees.
    fn memo(&self) -> Option<&Memo> {
        (self.source_catalog.is_none() && !self.root.starts_with(&self.store.root))
            .then_some(&*self.store.hashes)
    }

    pub fn collect(
        &self,
        image: &Image,
        cache: &mut Catalog,
        spec: &Copy,
    ) -> Result<BTreeMap<PathBuf, Item>> {
        self.collect_inner(image, cache, spec)
    }

    fn collect_inner(
        &self,
        image: &Image,
        cache: &mut Catalog,
        spec: &Copy,
    ) -> Result<BTreeMap<PathBuf, Item>> {
        let mut files = Vec::new();
        let excludes = Ignore::patterns(spec.exclude.iter().map(String::as_str))?;
        for source in &spec.sources {
            let pivot = if spec.parents {
                source
                    .split_once("/./")
                    .map(|(prefix, _)| clean(Path::new(prefix)))
                    .transpose()?
            } else {
                None
            };
            for (original, path) in self.expand(source)? {
                let parents = if spec.parents {
                    let rel = original.strip_prefix(self.root)?;
                    Some(
                        rel.strip_prefix(pivot.as_deref().unwrap_or(Path::new("")))?
                            .to_path_buf(),
                    )
                } else {
                    None
                };
                files.push((original, path, parents));
            }
        }
        // A multi-source COPY can have optional globs, e.g. Grafana release layouts.
        ensure!(!files.is_empty(), "COPY: no files matched");
        let empty = Catalog::default();
        let (view, dest, uid, gid) = spec.destination(self.store, image, cache, &empty)?;
        let as_dir =
            spec.dest.ends_with('/') || (!spec.link && view.is_dir(&dest)) || files.len() > 1;
        // The walk itself only reads directories, in layer order. Reading
        // metadata and extended attributes per entry is the expensive part.
        let mut found = Vec::new();
        for (original, file, parents) in files {
            let dir = file.is_dir();
            let target = if let Some(parents) = parents {
                dest.join(parents)
            } else if !dir && as_dir {
                dest.join(original.file_name().context("missing file name")?)
            } else {
                dest.clone()
            };
            for e in self.walk_filtered(&file, Some(&excludes)) {
                let e = e?;
                let relative = if dir {
                    e.path().strip_prefix(&file)?
                } else {
                    Path::new(original.file_name().context("missing file name")?)
                };
                if !self.allowed(e.path())
                    || excludes.excluded(relative)
                    || e.file_type().is_socket()
                {
                    continue;
                }
                let path = if dir {
                    let child = e.path().strip_prefix(&file)?;
                    if child.as_os_str().is_empty() {
                        if target.as_os_str().is_empty() || (!spec.link && view.is_dir(&target)) {
                            continue;
                        }
                        target.clone()
                    } else {
                        target.join(child)
                    }
                } else {
                    target.clone()
                };
                let is_root = dir && e.path() == file;
                let rel = e.path().strip_prefix(self.root)?;
                // An extracted archive can imply parent directories it has
                // no entry for. Like BuildKit, they stay root-owned, even
                // with --chown.
                let implied = self
                    .source_catalog
                    .is_some_and(|catalog| !catalog.exists(rel) && e.file_type().is_dir());
                let owner = if is_root {
                    (uid, gid)
                } else if implied {
                    (0, 0)
                } else if spec.owner.is_some() {
                    (uid, gid)
                } else {
                    self.source_catalog
                        .and_then(|catalog| catalog.ids(rel))
                        .unwrap_or((uid, gid))
                };
                found.push(Found {
                    symlink: e.file_type().is_symlink(),
                    dir: e.file_type().is_dir(),
                    source: e.into_path(),
                    path,
                    is_root,
                    owner,
                });
            }
        }
        let read = |f: &Found| -> Result<Item> {
            let meta = fs::symlink_metadata(&f.source)?;
            let mut item = Item::with_metadata(
                &f.source,
                f.path.clone(),
                Some(f.owner),
                f.is_root.then_some(0o755),
                &meta,
            )?;
            if meta.is_file() {
                item.stamp = Some(Box::new(Stamp::of(&meta)));
            }
            if let Some(catalog) = self.source_catalog {
                let rel = f.source.strip_prefix(self.root)?;
                if let Some(device) = catalog.device(rel) {
                    item.source = Source::Device(device);
                }
                if let Some(attrs) = catalog.attrs(rel) {
                    item.attrs.clone_from(attrs);
                }
                if !f.is_root
                    && let Some((mode, _)) = catalog.mode_time(rel)
                {
                    item.mode = mode;
                }
            }
            if let Some(mode) = &spec.mode
                && !f.symlink
            {
                item.mode = mode.apply(item.mode, f.dir)?;
            }
            Ok(item)
        };
        const CHUNK: usize = 256;
        let threads = if found.len() >= 8 * CHUNK {
            crate::parallel::cores().min(8)
        } else {
            1
        };
        let mut read_items: Vec<Option<Item>> = vec![None; found.len()];
        crate::parallel::try_for_each(
            found.chunks(CHUNK).zip(read_items.chunks_mut(CHUNK)),
            threads,
            |(entries, slots)| {
                for (f, slot) in entries.iter().zip(slots) {
                    *slot = Some(read(f)?);
                }
                Ok(())
            },
        )?;
        let mut items = BTreeMap::new();
        for (f, item) in found.into_iter().zip(read_items) {
            add_parents(&mut items, view, &f.path, uid, gid, spec)?;
            let mut item = item.context("unread COPY entry")?;
            if f.is_root && spec.mode.is_none() {
                item.inherit_setgid(setgid_group(&items, view, &f.path), spec);
            }
            items.insert(f.path, item);
        }
        Ok(items)
    }

    pub fn layer(
        &self,
        items: Vec<Item>,
        gzip_level: Option<u8>,
        no_cache: bool,
        windows: bool,
    ) -> Result<(Layer, bool)> {
        self.layer_with_cache(items, gzip_level, no_cache, windows, None, None, None)
    }

    /// `base` is the catalog of the image that receives this layer. Entries
    /// it already shows identically are left out of the layer.
    #[allow(clippy::too_many_arguments)]
    fn layer_with_cache(
        &self,
        mut items: Vec<Item>,
        gzip_level: Option<u8>,
        no_cache: bool,
        windows: bool,
        stats: Option<StatCache>,
        base: Option<&mut Catalog>,
        memo: Option<&Memo>,
    ) -> Result<(Layer, bool)> {
        let mut links = Hardlinks::new();
        for item in &mut items {
            if windows {
                item.path = Path::new("Files").join(&item.path);
            }
            item.deduplicate(&mut links);
        }
        let (mut skip, candidates) = match base.as_deref() {
            Some(base) => redundant(base, &items),
            None => (vec![false; items.len()], Vec::new()),
        };
        // The layer is a function of the entries it contains, so the key
        // names exactly those. Skipped entries are listed separately: a hit
        // only happens after the same decisions against the current parent.
        let cache_id = |inputs: &[CopyInput], skip: &[bool]| {
            let keys: Vec<_> = items
                .iter()
                .zip(inputs)
                .zip(skip)
                .map(|((item, input), skipped)| {
                    (
                        &item.path,
                        item.mode,
                        item.uid,
                        item.gid,
                        item.mtime,
                        &item.attrs,
                        &input.digest,
                        skipped,
                    )
                })
                .collect();
            key((
                if windows {
                    "copy-windows-v2"
                } else {
                    "copy-v5"
                },
                gzip_level,
                keys,
            ))
        };
        let memo = memo.filter(|_| !no_cache);
        let strict = stats.is_some();
        // On a push-only solve favor small files over large sequential
        // reads. Keep the second pass off high-latency storage where possible.
        let (mut budget, per_file) = if self.store.lazy_push && items.len() >= 4096 {
            (128 << 20, 256 << 10)
        } else {
            (COPY_BUFFER_LIMIT, 1 << 20)
        };
        let mut inputs: Vec<_> = items
            .iter()
            .map(|item| {
                let mut input = CopyInput::default();
                if let Some(digest) = stats
                    .as_ref()
                    .and_then(|s| s.lookup(item))
                    .or_else(|| memo.and_then(|m| m.lookup(item)))
                {
                    input.digest = digest;
                } else if !no_cache
                    && matches!(item.source, Source::File(_))
                    && item.size <= budget.min(per_file)
                {
                    budget -= item.size;
                    input.bytes = Some(vec![0; item.size as usize]);
                }
                input
            })
            .collect();
        // Without a cache only possibly redundant files are hashed up front.
        let mut wanted = vec![!no_cache; items.len()];
        for &i in &candidates {
            wanted[i] = true;
        }
        let mut pending = Vec::new();
        for ((item, input), wanted) in items.iter().zip(&mut inputs).zip(wanted) {
            if wanted && input.digest.is_empty() {
                pending.push((item, input));
            }
        }
        let dirty = stats.is_some() && pending.iter().any(|(item, _)| item.stamp.is_some());
        let threads =
            if pending.len() >= 64 || pending.len() > 1 && Item::payload(&items) >= 1024 * 1024 {
                crate::parallel::cores().min(8)
            } else {
                1
            };
        crate::parallel::try_for_each(pending.into_iter(), threads, |(item, input)| {
            input.prepare(item, strict, memo)
        })?;
        if dirty && let Some(cache) = &stats {
            // A missing or unwritable sidecar only costs another hash next time.
            let _ = cache.save(&items, &inputs);
        }
        if let Some(base) = base {
            let _elapsed = crate::timing::start("compare COPY with parent");
            for i in candidates {
                // An unreadable parent layer only costs a larger layer.
                if let Ok(Some(digest)) = base.file_digest(self.store, &items[i].path) {
                    skip[i] = digest == inputs[i].digest;
                }
            }
        }
        let id = if no_cache {
            None
        } else {
            let id = cache_id(&inputs, &skip)?;
            if let Some(layer) = self.store.cached_step(&id)? {
                return Ok((layer, true));
            }
            Some(id)
        };
        let payload = items
            .iter()
            .zip(&skip)
            .filter(|(_, skipped)| !**skipped)
            .fold(0u64, |sum, (item, _)| sum.saturating_add(item.size));
        let mut changes = Changes::default();
        let mut digests = Digests::new();
        let layer = self.store.make_layer(gzip_level, payload, |tar| {
            if windows {
                crate::winlayers::roots(tar)?;
            }
            for ((item, input), skipped) in items.iter().zip(&mut inputs).zip(&skip) {
                if no_cache && !matches!(item.source, Source::File(_)) {
                    input.prepare(item, strict, None)?;
                }
                if *skipped {
                    continue;
                }
                let digests = if windows { None } else { Some(&mut digests) };
                item.append_tracked(tar, &mut changes, Some(input), windows, digests)?;
            }
            Ok(())
        })?;
        if !windows {
            changes.set_digests(digests);
        }
        changes.publish(self.store, &layer.blob)?;
        let id = match id {
            Some(id) => id,
            None => cache_id(&inputs, &skip)?,
        };
        self.store.remember(&id, &layer)?;
        Ok((layer, false))
    }
}

struct Found {
    source: PathBuf,
    path: PathBuf,
    is_root: bool,
    owner: (u32, u32),
    symlink: bool,
    dir: bool,
}

/// Mark the entries that would not change the parent image: same type,
/// target, ownership, mode, timestamp and extended attributes, below real
/// directories. Regular files are only candidates until their contents are
/// compared. Shared inodes are written as hard links and always kept.
fn redundant(base: &Catalog, items: &[Item]) -> (Vec<bool>, Vec<usize>) {
    let mut skip = vec![false; items.len()];
    let mut candidates = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let node = match &item.source {
            Source::Directory => Node::Dir,
            Source::Link(target) => Node::Link(target.clone()),
            Source::File(_) if item.inode.is_none() => Node::File,
            _ => continue,
        };
        let info = FileInfo {
            uid: item.uid,
            gid: item.gid,
            mode: item.mode & 0o7777,
            mtime: item.mtime,
        };
        if base.same_entry(&item.path, &node, &info, &item.attrs) {
            if node == Node::File {
                candidates.push(i);
            } else {
                // Keep non-default parent metadata for overlay lowerdirs.
                skip[i] = node != Node::Dir
                    || ((info.uid, info.gid, info.mode) == (0, 0, 0o755) && item.attrs.is_empty());
            }
        }
    }
    (skip, candidates)
}

/// Emit a flattened image with the same hardlink and PAX rules as a layer.
pub fn append_tree(
    store: &Store,
    image: &Image,
    root: &Path,
    prefix: &Path,
    epoch: Option<u64>,
    tar: &mut tar::Builder<&mut dyn Write>,
) -> Result<()> {
    let catalog = Catalog::load(store, image)?;
    let mut links = Hardlinks::new();
    for entry in WalkDir::new(root)
        .min_depth(1)
        .sort_by_file_name()
        .follow_links(false)
    {
        let entry = entry?;
        let relative = entry.path().strip_prefix(root)?;
        let ids = catalog.ids(relative).unwrap_or_default();
        let mut item = Item::from_disk(entry.path(), prefix.join(relative), Some(ids), None)?;
        if let Some(device) = catalog.device(relative) {
            item.source = Source::Device(device);
        }
        if let Some(attrs) = catalog.attrs(relative) {
            item.attrs.clone_from(attrs);
        }
        // Safe, portable extraction strips privileged mode bits. Reapply
        // the catalog's original metadata only when serializing the tar.
        if let Some((mode, mtime)) = catalog.mode_time(relative) {
            item.mode = mode;
            item.mtime = mtime;
        }
        if let Some(epoch) = epoch {
            item.mtime = epoch;
        }
        item.deduplicate(&mut links);
        item.append_to(tar, None, None, false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static HASHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn entries(store: &Store, layer: &Layer) -> Vec<String> {
        let mut names = Vec::new();
        let mut tar = tar::Archive::new(store.reader(&layer.blob).unwrap());
        for entry in tar.entries().unwrap() {
            names.push(entry.unwrap().path().unwrap().display().to_string());
        }
        names
    }

    #[test]
    fn numeric_chmod_applies_only_to_new_copy_parents() {
        let mut items = BTreeMap::new();
        items.insert(PathBuf::from("a"), Item::dir("a".into(), 0, 0));
        add_parents(
            &mut items,
            &Catalog::default(),
            Path::new("a/b/c/file"),
            42,
            17,
            &Copy {
                mode: Some(Mode::Octal(0o640)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(items[Path::new("a")].mode, 0o755);
        for path in ["a/b", "a/b/c"] {
            let item = &items[Path::new(path)];
            assert_eq!((item.mode, item.uid, item.gid), (0o640, 42, 17));
        }
    }

    #[test]
    fn new_copy_parents_inherit_a_setgid_directory() {
        let parents = |owner: Option<&str>, uid, gid| {
            let mut items = BTreeMap::new();
            items.insert(
                PathBuf::from("a"),
                Item::dir_with_mode("a".into(), 0, 7, 0o2775),
            );
            let spec = Copy {
                owner: owner.map(str::to_owned),
                ..Default::default()
            };
            add_parents(
                &mut items,
                &Catalog::default(),
                Path::new("a/b/c/file"),
                uid,
                gid,
                &spec,
            )
            .unwrap();
            ["a/b", "a/b/c"].map(|p| (items[Path::new(p)].mode, items[Path::new(p)].gid))
        };
        // BuildKit chowns new ancestors only for --chown. mkdir keeps the
        // setgid bit and, without --chown, the group of the parent.
        assert_eq!(parents(None, 0, 0), [(0o2755, 7); 2]);
        assert_eq!(parents(Some("1:2"), 1, 2), [(0o2755, 2); 2]);
    }

    #[test]
    fn copy_memoizes_digests_and_skips_what_the_parent_has() {
        let context = tempfile::tempdir().unwrap();
        let ctx = context.path();
        fs::create_dir_all(ctx.join("a")).unwrap();
        fs::write(ctx.join("a/x"), "x").unwrap();
        fs::write(ctx.join("a/y"), "y").unwrap();
        fs::write(ctx.join("a/h1"), "shared").unwrap();
        fs::hard_link(ctx.join("a/h1"), ctx.join("a/h2")).unwrap();
        std::os::unix::fs::symlink("x", ctx.join("a/s")).unwrap();
        fs::write(ctx.join("b"), "b").unwrap();
        // Only files changed safely before the hash are remembered.
        std::thread::sleep(std::time::Duration::from_millis(3100));
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let ignore = Ignore::default();
        let files = ContextFiles {
            root: &ctx.canonicalize().unwrap(),
            ignore: &ignore,
            source_catalog: None,
            store: &store,
        };
        let mut image = Image::empty(&crate::platform::Platform::host().unwrap());
        let mut catalog = Catalog::default();
        let spec = |sources: &str, dest: &str, link: bool| Copy {
            sources: vec![sources.into()],
            dest: dest.into(),
            link,
            ..Default::default()
        };
        HASHED.with(|n| n.set(0));
        let (first, hit) = files
            .copy(&image, &mut catalog, &spec("a", "a", false), false, None)
            .unwrap();
        assert!(!hit);
        // a/h2 is written as a hard link to a/h1.
        assert_eq!(HASHED.with(|n| n.get()), 3);
        assert_eq!(store.hashes.len(), 3);
        // Creation and a later scan of the blob apply the same digest rule.
        let recorded = Changes::recorded_digests(&store, &first.blob).unwrap();
        assert_eq!(recorded, Changes::hashed_digests(&store, &first.blob));
        assert_eq!(recorded[Path::new("a/h1")], "");
        assert!(!recorded.contains_key(Path::new("a/h2")));
        image.append(&first);

        HASHED.with(|n| n.set(0));
        let (second, _) = files
            .copy(&image, &mut catalog, &spec(".", ".", false), false, None)
            .unwrap();
        assert_eq!(HASHED.with(|n| n.get()), 1, "only b is new");
        let names = entries(&store, &second);
        for kept in ["b", "a/h1", "a/h2"] {
            assert!(names.iter().any(|n| n == kept), "{kept} in {names:?}");
        }
        for skipped in ["a/x", "a/y", "a/s"] {
            assert!(
                !names.iter().any(|n| n == skipped),
                "{skipped} in {names:?}"
            );
        }

        // The same entries on a parent without `a` must not hit that layer.
        let (alone, hit) = files
            .copy(
                &Image::empty(&crate::platform::Platform::host().unwrap()),
                &mut Catalog::default(),
                &spec(".", ".", false),
                false,
                None,
            )
            .unwrap();
        assert!(!hit);
        assert_ne!(alone.blob.digest, second.blob.digest);
        assert!(entries(&store, &alone).iter().any(|n| n == "a/x"));

        // COPY --link never depends on the parent.
        let (linked, _) = files
            .copy(&image, &mut catalog, &spec(".", ".", true), false, None)
            .unwrap();
        assert_eq!(linked.diff_id, alone.diff_id);

        // Without a cache, the result is the same layer.
        let (uncached, hit) = files
            .copy(&image, &mut catalog, &spec(".", ".", false), true, None)
            .unwrap();
        assert!(!hit);
        assert_eq!(uncached.diff_id, second.diff_id);
    }
    #[test]
    fn ignore_patterns() {
        let rules =
            Ignore::parse("#root\n/logs/\n**/*.secret\n!test/public.secret\n*.tmp\n").unwrap();
        for s in [
            "logs/access",
            "logs",
            "a/b/x.secret",
            "x.secret",
            "stuff.tmp",
        ] {
            assert!(rules.excluded(Path::new(s)), "{s}");
        }
        for s in ["app/logs/access", "test/public.secret", "a/b/stuff.tmp"] {
            assert!(!rules.excluded(Path::new(s)), "{s}");
        }
    }
}
