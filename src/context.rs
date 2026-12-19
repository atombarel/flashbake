//! Select files without following symlinks out of the build context.
use crate::{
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
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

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
pub struct Ignore(Vec<(GlobMatcher, bool)>);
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
        Self::parse(&fs::read_to_string(path)?)
    }
    fn parse(text: &str) -> Result<Self> {
        let mut rules = Vec::new();
        for line in text.trim_start_matches('\u{feff}').lines() {
            if line.starts_with('#') {
                continue;
            }
            let raw = line.trim();
            let include = raw.starts_with('!');
            let rule = raw
                .strip_prefix('!')
                .unwrap_or(raw)
                .trim()
                .trim_matches('/')
                .trim_start_matches("./");
            if rule.is_empty() || rule == "." {
                continue;
            }
            rules.push((pattern(rule)?, include));
        }
        Ok(Self(rules))
    }
    fn excluded(&self, p: &Path) -> bool {
        self.0
            .iter()
            .rev()
            .find(|(pat, _)| {
                p.ancestors()
                    .filter(|a| !a.as_os_str().is_empty())
                    .any(|a| pat.is_match(a))
            })
            .is_some_and(|(_, include)| !include)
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
}

impl Item {
    pub fn dir(path: PathBuf, uid: u32, gid: u32) -> Self {
        Self {
            path,
            source: Source::Directory,
            mode: 0o755,
            uid,
            gid,
            size: 0,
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
        })
    }

    #[cfg(target_os = "linux")]
    pub fn append(&self, tar: &mut tar::Builder<&mut dyn Write>) -> Result<()> {
        self.append_checked(tar, None)
    }

    fn append_checked(
        &self,
        tar: &mut tar::Builder<&mut dyn Write>,
        expected: Option<&str>,
    ) -> Result<()> {
        let mut h = tar::Header::new_gnu();
        h.set_uid(self.uid as u64);
        h.set_gid(self.gid as u64);
        h.set_mode(self.mode);
        h.set_size(self.size);
        h.set_mtime(0);
        match &self.source {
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

#[derive(Default, Serialize)]
pub struct Copy {
    pub sources: Vec<String>,
    pub dest: String,
    pub owner: Option<String>,
    pub mode: Option<u32>,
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
        if src.contains(['*', '?', '[']) || src.is_empty() {
            return Ok(None);
        }
        let source = clean(Path::new(src))?;
        let Some(name) = source.file_name() else {
            return Ok(None);
        };
        crate::rootfs::with_stage_file(store, layer, &source, |header, contents| {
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
            // Match the permission mask used by tar::Entry::unpack_in.
            h.set_mode(self.mode.unwrap_or(header.mode()? & 0o777));
            h.set_mtime(0);
            h.set_size(header.size()?);
            store.make_layer(gzip_level, |tar| {
                for dir in parents.values() {
                    dir.append_checked(tar, None)?;
                }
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

pub struct ContextFiles<'a> {
    pub root: &'a Path,
    pub ignore: &'a Ignore,
    pub source_catalog: Option<&'a Catalog>,
    pub store: &'a Store,
}
impl ContextFiles<'_> {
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
    fn expand(&self, s: &str) -> Result<Vec<(PathBuf, PathBuf)>> {
        ensure!(!s.is_empty(), "empty COPY source");
        let rel = clean(Path::new(s))?;
        let mut matches = Vec::new();
        if s.contains(['*', '?', '[']) {
            let pat = pattern(rel.to_str().context("non-UTF8 glob")?)?;
            for e in self.walk(self.root) {
                let p = e?.into_path();
                let rel = p.strip_prefix(self.root)?;
                if !rel.as_os_str().is_empty() && pat.is_match(rel) && self.allowed(&p) {
                    let resolved = resolve(self.root, rel)?;
                    ensure!(
                        resolved.try_exists()? && self.allowed(&resolved),
                        "COPY {s}: file missing or ignored"
                    );
                    matches.push((p, resolved));
                }
            }
        } else {
            let original = self.root.join(&rel);
            ensure!(
                self.allowed(&original) || (original == self.root),
                "COPY {s}: excluded from build context"
            );
            let path = resolve(self.root, &rel)?;
            ensure!(
                path.try_exists()? && self.allowed(&path),
                "COPY {s}: file missing or ignored"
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
        let mut files = Vec::new();
        for source in &spec.sources {
            files.extend(self.expand(source)?);
        }
        ensure!(!files.is_empty(), "COPY requires at least one source");
        let empty = Catalog::default();
        let (view, dest, uid, gid) = spec.destination(self.store, image, cache, &empty)?;
        let as_dir = spec.dest.ends_with('/') || view.is_dir(&dest) || files.len() > 1;
        let mut items = BTreeMap::new();
        for (original, file) in files {
            let dir = file.is_dir();
            let target = if !dir && as_dir {
                dest.join(original.file_name().context("missing file name")?)
            } else {
                dest.clone()
            };
            for e in self.walk(&file) {
                let e = e?;
                if !self.allowed(e.path()) {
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
                let mode = spec.mode.or(if is_root { Some(0o755) } else { None });
                let item = Item::from_disk(e.path(), path.clone(), Some(owner), mode)?;
                items.insert(path, item);
            }
        }
        self.layer(items.into_values().collect(), gzip_level, no_cache)
    }

    pub fn layer(
        &self,
        items: Vec<Item>,
        gzip_level: Option<u8>,
        no_cache: bool,
    ) -> Result<(Layer, bool)> {
        // Hash bytes, not timestamps. Identical contexts in different checkouts share a cache.
        let mut inputs = Vec::new();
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
            inputs.push((&item.path, item.mode, item.uid, item.gid, source));
        }
        let id = key(("copy-v3", gzip_level, &inputs))?;
        if !no_cache && let Some(layer) = self.store.cached_step(&id)? {
            return Ok((layer, true));
        }
        let layer = self.store.make_layer(gzip_level, |tar| {
            for (item, (_, _, _, _, source)) in items.iter().zip(&inputs) {
                item.append_checked(tar, Some(source))?;
            }
            Ok(())
        })?;
        self.store.remember(&id, &layer)?;
        Ok((layer, false))
    }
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
