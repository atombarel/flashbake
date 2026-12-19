//! Select files without following symlinks out of the build context.
use crate::{
    metadata::{self, Attributes},
    permissions::Mode,
    rootfs::{Catalog, clean, resolve},
    store::{Descriptor, DigestWriter, Image, Layer, Store, key},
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
        let mut rules = Vec::new();
        for line in lines {
            let raw = line.trim();
            let include = raw.starts_with('!');
            let rule = raw.strip_prefix('!').unwrap_or(raw).trim();
            ensure!(
                !include || !rule.is_empty(),
                "invalid exclusion pattern '!'"
            );
            let mut pieces = Vec::new();
            for component in rule.split('/') {
                match component {
                    "." | "" => {}
                    ".." if !pieces.is_empty() && pieces.last() != Some(&"..") => {
                        pieces.pop();
                    }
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
                            pattern.push_str(".*");
                        } else if slash || !leading_suffix {
                            pattern.push_str("(?:.*/)?");
                        } else {
                            pattern.push_str(".*");
                        }
                    }
                    '*' => pattern.push_str("[^/]*"),
                    '?' => pattern.push_str("[^/]"),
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
    fn excluded(&self, p: &Path) -> bool {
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
    fn can_prune(&self, p: &Path) -> bool {
        self.excluded(p) && self.0.iter().all(|(_, include)| !include)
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
}

pub type Hardlinks = BTreeMap<((u64, u64), u32, u32, u32), PathBuf>;

impl Item {
    pub fn dir(path: PathBuf, uid: u32, gid: u32) -> Self {
        Self {
            path,
            source: Source::Directory,
            mode: 0o755,
            uid,
            gid,
            size: 0,
            attrs: Attributes::new(),
            mtime: 0,
            inode: None,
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
        }
    }
    pub fn from_disk(
        src: &Path,
        path: PathBuf,
        owner: Option<(u32, u32)>,
        mode: Option<u32>,
    ) -> Result<Self> {
        let meta = fs::symlink_metadata(src)?;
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
    pub fn append(&self, tar: &mut tar::Builder<&mut dyn Write>) -> Result<()> {
        self.append_checked(tar, None, false)
    }

    fn append_checked(
        &self,
        tar: &mut tar::Builder<&mut dyn Write>,
        expected: Option<&str>,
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
                let mut file = regular(p)?.take(self.size);
                if let Some(expected) = expected {
                    let mut reader = CheckedReader {
                        input: &mut file,
                        digest: DigestWriter::new(io::sink()),
                    };
                    tar.append_data(&mut h, &self.path, &mut reader)?;
                    ensure!(
                        reader.digest.digest() == expected,
                        "{} changed during build",
                        p.display()
                    );
                } else {
                    tar.append_data(&mut h, &self.path, &mut file)?;
                }
                ensure!(
                    file.limit() == 0 && file.into_inner().metadata()?.len() == self.size,
                    "{} changed during build",
                    p.display()
                );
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
        let catalog = if !self.link || named {
            cache.update(store, image)?;
            &*cache
        } else {
            empty
        };
        let (uid, gid, _) = catalog.owner(self.owner.as_deref().unwrap_or(""), true)?;
        let view = if self.link { empty } else { catalog };
        let dest = view.destination(&self.dest)?;
        Ok((view, dest, uid, gid))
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
            if self.dest.ends_with('/') || view.is_dir(&target) {
                target.push(name);
            }
            let mut parents = BTreeMap::new();
            add_parents(&mut parents, view, &target, uid, gid)?;
            let mut h = tar::Header::new_gnu();
            if self.owner.is_some() {
                h.set_uid(uid.into());
                h.set_gid(gid.into());
            } else {
                h.set_uid(header.uid()?);
                h.set_gid(header.gid()?);
            }
            let original = header.mode()? & 0o7777;
            h.set_mode(
                self.mode
                    .as_ref()
                    .map_or(Ok(original), |m| m.apply(original, false))?,
            );
            h.set_mtime(0);
            h.set_size(header.size()?);
            store.make_layer(gzip_level, |tar| {
                for dir in parents.values() {
                    dir.append_checked(tar, None, false)?;
                }
                metadata::emit(tar, attrs)?;
                let input = ArtifactReader(contents.take(header.size()?));
                tar.append_data(&mut h, &target, input)?;
                Ok(())
            })
        })
    }
}

fn add_parents(
    items: &mut BTreeMap<PathBuf, Item>,
    view: &Catalog,
    path: &Path,
    uid: u32,
    gid: u32,
) -> Result<()> {
    ensure!(
        !path
            .iter()
            .any(|c| c.as_encoded_bytes().starts_with(b".wh.")),
        "COPY destination reserved for OCI whiteouts"
    );
    for parent in path.ancestors().skip(1) {
        if parent.as_os_str().is_empty() || items.contains_key(parent) || view.is_dir(parent) {
            break;
        }
        ensure!(
            !view.exists(parent),
            "COPY cannot create a directory over {}",
            parent.display()
        );
        items.insert(parent.to_owned(), Item::dir(parent.to_owned(), uid, gid));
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
    fn walk(&self, p: &Path) -> impl Iterator<Item = Result<walkdir::DirEntry, walkdir::Error>> {
        WalkDir::new(p)
            .follow_links(false)
            .follow_root_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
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
        ensure!(!matches.is_empty(), "COPY {s}: no files matched");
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
        let items = self.collect(image, cache, spec)?;
        self.layer(
            items.into_values().collect(),
            gzip_level,
            no_cache,
            image.windows(),
        )
    }

    pub fn collect(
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
        ensure!(!files.is_empty(), "COPY requires at least one source");
        let empty = Catalog::default();
        let (view, dest, uid, gid) = spec.destination(self.store, image, cache, &empty)?;
        let as_dir = spec.dest.ends_with('/') || view.is_dir(&dest) || files.len() > 1;
        let mut items = BTreeMap::new();
        for (original, file, parents) in files {
            let dir = file.is_dir();
            let target = if let Some(parents) = parents {
                dest.join(parents)
            } else if !dir && as_dir {
                dest.join(original.file_name().context("missing file name")?)
            } else {
                dest.clone()
            };
            for e in self.walk(&file) {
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
                        if target.as_os_str().is_empty() || view.is_dir(&target) {
                            continue;
                        }
                        target.clone()
                    } else {
                        target.join(child)
                    }
                } else {
                    target.clone()
                };
                add_parents(&mut items, view, &path, uid, gid)?;
                let is_root = dir && e.path() == file;
                let owner = if is_root || spec.owner.is_some() {
                    (uid, gid)
                } else {
                    let rel = e.path().strip_prefix(self.root)?;
                    self.source_catalog
                        .and_then(|catalog| catalog.ids(rel))
                        .unwrap_or((uid, gid))
                };
                let mut item = Item::from_disk(
                    e.path(),
                    path.clone(),
                    Some(owner),
                    is_root.then_some(0o755),
                )?;
                if let Some(catalog) = self.source_catalog {
                    let rel = e.path().strip_prefix(self.root)?;
                    if let Some(device) = catalog.device(rel) {
                        item.source = Source::Device(device);
                    }
                    if let Some(attrs) = catalog.attrs(rel) {
                        item.attrs.clone_from(attrs);
                    }
                    if !is_root && let Some((mode, _)) = catalog.mode_time(rel) {
                        item.mode = mode;
                    }
                }
                if let Some(mode) = &spec.mode
                    && !e.file_type().is_symlink()
                {
                    item.mode = mode.apply(item.mode, e.file_type().is_dir())?;
                }
                items.insert(path, item);
            }
        }
        Ok(items)
    }

    pub fn layer(
        &self,
        mut items: Vec<Item>,
        gzip_level: Option<u8>,
        no_cache: bool,
        windows: bool,
    ) -> Result<(Layer, bool)> {
        // Hash bytes, not timestamps. Identical contexts in different checkouts share a cache.
        let mut inputs = Vec::new();
        let mut links = Hardlinks::new();
        for item in &mut items {
            if windows {
                item.path = Path::new("Files").join(&item.path);
            }
            item.deduplicate(&mut links);
        }
        for item in &items {
            let source = match &item.source {
                Source::File(p) => {
                    let mut writer = DigestWriter::new(io::sink());
                    let size = io::copy(&mut regular(p)?, &mut writer)?;
                    ensure!(size == item.size, "source changed: {}", p.display());
                    writer.digest()
                }
                other => key(other)?,
            };
            inputs.push((
                &item.path,
                item.mode,
                item.uid,
                item.gid,
                item.mtime,
                &item.attrs,
                source,
            ));
        }
        let id = key((
            if windows {
                "copy-windows-v1"
            } else {
                "copy-v4"
            },
            gzip_level,
            &inputs,
        ))?;
        if !no_cache && let Some(layer) = self.store.cached_step(&id)? {
            return Ok((layer, true));
        }
        let layer = self.store.make_layer(gzip_level, |tar| {
            if windows {
                crate::winlayers::roots(tar)?;
            }
            for (item, (_, _, _, _, _, _, source)) in items.iter().zip(&inputs) {
                item.append_checked(tar, Some(source), windows)?;
            }
            Ok(())
        })?;
        self.store.remember(&id, &layer)?;
        Ok((layer, false))
    }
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
        item.append_checked(tar, None, false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
