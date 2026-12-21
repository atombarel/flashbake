//! Helpers shared by unit tests and fuzz harnesses.
//!
//! `RawTar` writes the hostile archives that `tar::Builder` refuses to build:
//! `..` components, absolute names and links, and arbitrary bytes. `Sandbox`
//! surrounds an extraction root with a canary directory and detects any write
//! outside the root, including hard links to files outside it.
#![cfg_attr(not(test), allow(dead_code))]
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
};
use tempfile::TempDir;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Hardlink,
    Fifo,
    CharDevice,
    BlockDevice,
}

impl Kind {
    fn entry_type(self) -> tar::EntryType {
        match self {
            Kind::File => tar::EntryType::Regular,
            Kind::Dir => tar::EntryType::Directory,
            Kind::Symlink => tar::EntryType::Symlink,
            Kind::Hardlink => tar::EntryType::Link,
            Kind::Fifo => tar::EntryType::Fifo,
            Kind::CharDevice => tar::EntryType::Char,
            Kind::BlockDevice => tar::EntryType::Block,
        }
    }
}

pub struct RawTar(tar::Builder<Vec<u8>>);

impl Default for RawTar {
    fn default() -> Self {
        Self(tar::Builder::new(Vec::new()))
    }
}

impl RawTar {
    /// Append an entry with exactly these name and link bytes. A name or link
    /// longer than the header field is written as a GNU long name record.
    pub fn entry(&mut self, kind: Kind, name: &[u8], link: &[u8], mode: u32, data: &[u8]) {
        const FIELD: usize = 100;
        if name.len() > FIELD {
            self.long(tar::EntryType::GNULongName, name);
        }
        if link.len() > FIELD {
            self.long(tar::EntryType::GNULongLink, link);
        }
        let mut header = tar::Header::new_gnu();
        let gnu = header.as_gnu_mut().unwrap();
        let n = name.len().min(FIELD);
        gnu.name[..n].copy_from_slice(&name[..n]);
        let n = link.len().min(FIELD);
        gnu.linkname[..n].copy_from_slice(&link[..n]);
        header.set_entry_type(kind.entry_type());
        header.set_mode(mode);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        let data = if kind == Kind::File { data } else { &[] };
        header.set_size(data.len() as u64);
        if matches!(kind, Kind::CharDevice | Kind::BlockDevice) {
            header.set_device_major(1).unwrap();
            header.set_device_minor(3).unwrap();
        }
        header.set_cksum();
        self.0.append(&header, data).unwrap();
    }

    fn long(&mut self, kind: tar::EntryType, value: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.as_gnu_mut().unwrap().name[..13].copy_from_slice(b"././@LongLink");
        header.set_entry_type(kind);
        header.set_mode(0o644);
        let mut data = value.to_vec();
        data.push(0);
        header.set_size(data.len() as u64);
        header.set_cksum();
        self.0.append(&header, &data[..]).unwrap();
    }

    /// Attach PAX extended attributes to the next entry, in one record.
    pub fn xattrs(&mut self, attrs: &[(&str, &[u8])]) {
        let keys: Vec<_> = attrs
            .iter()
            .map(|(name, _)| format!("SCHILY.xattr.{name}"))
            .collect();
        self.0
            .append_pax_extensions(keys.iter().zip(attrs).map(|(k, (_, v))| (k.as_str(), *v)))
            .unwrap();
    }

    pub fn file(&mut self, name: &str, data: &[u8]) -> &mut Self {
        self.entry(Kind::File, name.as_bytes(), b"", 0o644, data);
        self
    }

    pub fn file_mode(&mut self, name: &str, mode: u32, data: &[u8]) -> &mut Self {
        self.entry(Kind::File, name.as_bytes(), b"", mode, data);
        self
    }

    pub fn dir(&mut self, name: &str) -> &mut Self {
        self.entry(Kind::Dir, name.as_bytes(), b"", 0o755, b"");
        self
    }

    pub fn dir_mode(&mut self, name: &str, mode: u32) -> &mut Self {
        self.entry(Kind::Dir, name.as_bytes(), b"", mode, b"");
        self
    }

    pub fn symlink(&mut self, name: &str, target: impl AsRef<Path>) -> &mut Self {
        let target = target.as_ref().as_os_str().as_encoded_bytes().to_vec();
        self.entry(Kind::Symlink, name.as_bytes(), &target, 0o777, b"");
        self
    }

    pub fn hardlink(&mut self, name: &str, target: impl AsRef<Path>) -> &mut Self {
        let target = target.as_ref().as_os_str().as_encoded_bytes().to_vec();
        self.entry(Kind::Hardlink, name.as_bytes(), &target, 0o644, b"");
        self
    }

    pub fn special(&mut self, kind: Kind, name: &str) -> &mut Self {
        self.entry(kind, name.as_bytes(), b"", 0o644, b"");
        self
    }

    pub fn finish(self) -> Vec<u8> {
        self.0.into_inner().unwrap()
    }

    pub fn build(f: impl FnOnce(&mut Self)) -> Vec<u8> {
        let mut tar = Self::default();
        f(&mut tar);
        tar.finish()
    }
}

/// What a tree looks like from the outside: kind, mode, link count and
/// contents (or link target) of every path, without following symlinks.
pub type Tree = BTreeMap<PathBuf, String>;

pub fn tree(dir: &Path) -> Tree {
    let mut out = Tree::new();
    for entry in walkdir::WalkDir::new(dir).follow_links(false) {
        let entry = entry.unwrap();
        let meta = entry.path().symlink_metadata().unwrap();
        let rel = entry.path().strip_prefix(dir).unwrap().to_owned();
        let kind = meta.file_type();
        let what = if kind.is_symlink() {
            format!("link {:?}", fs::read_link(entry.path()).unwrap())
        } else if kind.is_dir() {
            format!("dir {:o}", meta.mode() & 0o7777)
        } else if kind.is_file() {
            format!(
                "file {:o} nlink={} {:?}",
                meta.mode() & 0o7777,
                meta.nlink(),
                fs::read(entry.path()).unwrap()
            )
        } else {
            format!("special {:o}", meta.mode())
        };
        out.insert(rel, what);
    }
    out
}

/// An extraction root next to a canary directory. Symlinks and hard links in
/// hostile archives point at `outside`. `check` fails if anything outside the
/// root changed, or if the root holds something a host tree must never get.
pub struct Sandbox {
    dir: TempDir,
    pub root: PathBuf,
    pub outside: PathBuf,
    before: Tree,
}

impl Default for Sandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Sandbox {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // macOS puts temporary directories behind /var -> /private/var.
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(outside.join("dir")).unwrap();
        fs::write(outside.join("secret"), "canary").unwrap();
        fs::write(outside.join("dir/file"), "canary").unwrap();
        symlink("secret", outside.join("link")).unwrap();
        let before = tree(&outside);
        Self {
            dir,
            root,
            outside,
            before,
        }
    }

    /// A store or other scratch directory beside the root. `check` ignores it.
    pub fn scratch(&self, name: &str) -> PathBuf {
        let path = self
            .dir
            .path()
            .canonicalize()
            .unwrap()
            .join(format!("scratch-{name}"));
        fs::create_dir_all(&path).unwrap();
        path
    }

    /// Panic if an extraction escaped the root.
    pub fn check(&self) {
        let after = tree(&self.outside);
        assert_eq!(self.before, after, "a write escaped the extraction root");
        for entry in fs::read_dir(self.dir.path()).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                name == "root"
                    || name == "outside"
                    || name.to_string_lossy().starts_with("scratch"),
                "unexpected {name:?} beside the extraction root"
            );
        }
    }

    /// Panic if a host tree holds a setuid, setgid or device file. Builds
    /// must never hand the user's machine a privilege it did not have.
    pub fn check_host_safe(&self) {
        self.check_privileges(false);
    }

    /// A local export may hold device nodes when the user runs as root, but
    /// never a setuid or setgid file.
    pub fn check_no_setid(&self) {
        self.check_privileges(true);
    }

    fn check_privileges(&self, devices: bool) {
        // Look inside directories the archive made unreadable, too.
        unlock(&self.root);
        for entry in walkdir::WalkDir::new(&self.root).follow_links(false) {
            let entry = entry.unwrap();
            let meta = entry.path().symlink_metadata().unwrap();
            let kind = meta.file_type();
            assert!(
                devices || (!kind.is_block_device() && !kind.is_char_device()),
                "device node {}",
                entry.path().display()
            );
            if !kind.is_symlink() {
                assert_eq!(
                    meta.permissions().mode() & 0o6000,
                    0,
                    "setuid or setgid bit on {}",
                    entry.path().display()
                );
            }
        }
    }
}

impl Drop for Sandbox {
    // Archives can leave directories without write or search permission.
    // Restore them, or the temporary directory leaks on every fuzz input.
    fn drop(&mut self) {
        unlock(self.dir.path());
    }
}

/// Give the owner full access to `dir` and every directory below it.
fn unlock(dir: &Path) {
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        // Keep the other bits: a check must still see a setgid directory.
        if let Ok(meta) = dir.symlink_metadata() {
            let mode = meta.permissions().mode() | 0o700;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(mode));
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(entry.path());
            }
        }
    }
}

/// A small, deterministic pseudo-random generator. Unit tests use it to run
/// the fuzz harnesses on stable Rust with reproducible inputs.
pub struct XorShift(u64);

impl XorShift {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    pub fn bytes(&mut self, max: usize) -> Vec<u8> {
        let len = (self.next_u64() as usize) % (max + 1);
        (0..len).map(|_| self.next_u64() as u8).collect()
    }
}
