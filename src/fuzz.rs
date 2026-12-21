//! Fuzz harnesses for the code that reads untrusted input: archives, layer
//! and context paths, symlinks, and `.dockerignore` rules.
//!
//! Each harness takes arbitrary bytes and panics only when an invariant
//! breaks: a write outside the extraction root, a privileged file on the
//! host, a path that escapes the context, an exclusion that does not hold.
//! Errors are expected: hostile input must be rejected, not accepted.
//!
//! `fuzz/` drives these functions with libFuzzer (see `fuzz/README.md`). The
//! tests at the end run them on deterministic pseudo-random input, so a plain
//! `cargo test` on stable Rust checks the same invariants.
use crate::{
    archive::decoded,
    context::{ContextFiles, Ignore},
    rootfs::{
        Extraction, absolute, checked_path, clean, extract, merge_files, resolve, unpack_files,
    },
    store::{LAYER, Store},
    testing::{Kind, RawTar, Sandbox},
};
use std::{
    ffi::OsStr,
    fs,
    io::Read,
    os::unix::{ffi::OsStrExt, fs::symlink},
    path::{Component, Path, PathBuf},
};

/// Reads structured choices from fuzz input. Past the end, every read
/// returns zero, so every input decodes to something.
struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn byte(&mut self) -> u8 {
        let (first, rest) = self.0.split_first().unwrap_or((&0, &[]));
        self.0 = rest;
        *first
    }

    fn below(&mut self, n: usize) -> usize {
        self.byte() as usize % n
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }

    fn take(&mut self, max: usize) -> &'a [u8] {
        let n = self.below(max + 1).min(self.0.len());
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        head
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Path components that matter to extraction and resolution.
const COMPONENTS: &[&str] = &[
    "a",
    "b",
    "dir",
    "link",
    "secret",
    "etc",
    "..",
    ".",
    "",
    ".wh.a",
    ".wh.link",
    ".wh..wh..opq",
    ".wh..",
    "outside",
    "*",
    "?",
];

/// Names for a build context, where `..` and whiteouts mean nothing special.
const CONTEXT_COMPONENTS: &[&str] = &["a", "b", "dir", "link", "secret", "*", "?"];

/// A path built from `components`, the absolute path of the sandbox's
/// outside directory, or a name longer than a tar header field.
fn path(input: &mut Input, outside: &Path, components: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    match input.below(16) {
        0 => out.extend_from_slice(outside.as_os_str().as_bytes()),
        1 => out.extend(std::iter::repeat_n(b'x', 120)),
        2 => out.push(b'/'),
        _ => {}
    }
    for i in 0..=input.below(4) {
        if i > 0 || !out.is_empty() {
            out.push(b'/');
        }
        out.extend_from_slice(input.pick(components).as_bytes());
    }
    if input.below(8) == 0 {
        out.push(b'/');
    }
    out
}

const MODES: &[u32] = &[0o644, 0o755, 0o000, 0o4755, 0o2755, 0o1777, 0o500, 0o200];

/// Names already used by earlier entries, layers or files on disk. Attacks
/// need two related entries, such as a symlink and a file below it, so new
/// names often extend an earlier one.
struct Names(Vec<Vec<u8>>, &'static [&'static str]);

impl Names {
    fn archive() -> Self {
        Self(Vec::new(), COMPONENTS)
    }

    fn context() -> Self {
        Self(Vec::new(), CONTEXT_COMPONENTS)
    }

    fn name(&mut self, input: &mut Input, outside: &Path) -> Vec<u8> {
        let name = if !self.0.is_empty() && input.below(2) == 0 {
            let mut name = self.0[input.below(self.0.len())].clone();
            name.push(b'/');
            name.extend_from_slice(input.pick(self.1).as_bytes());
            name
        } else {
            path(input, outside, self.1)
        };
        self.0.push(name.clone());
        name
    }

    /// An earlier name, or a new path.
    fn existing(&mut self, input: &mut Input, outside: &Path) -> Vec<u8> {
        match self.0.len() {
            0 => self.name(input, outside),
            n => self.0[input.below(n)].clone(),
        }
    }

    /// A link target: outside the root, at an earlier name, or anywhere.
    fn target(&mut self, input: &mut Input, outside: &Path) -> Vec<u8> {
        let mut target = match input.below(5) {
            0 => outside.as_os_str().as_bytes().to_vec(),
            1 => b"../outside".to_vec(),
            // Rooted, so the target is the same from any directory.
            2 if !self.0.is_empty() => [b"/", &self.0[input.below(self.0.len())][..]].concat(),
            _ => return path(input, outside, self.1),
        };
        if input.below(2) == 0 {
            target.push(b'/');
            target.extend_from_slice(input.pick(&["secret", "dir", "link", "x"]).as_bytes());
        }
        target
    }
}

/// A tar archive: raw input bytes, or entries built from the input with any
/// name, link target, type and mode, including what tar-rs refuses to write.
fn archive(input: &mut Input, outside: &Path, names: &mut Names) -> Vec<u8> {
    if input.below(16) == 0 {
        return std::mem::take(&mut input.0).to_vec();
    }
    let mut tar = RawTar::default();
    for _ in 0..1 + input.below(12) {
        let kind = input.pick(&[
            Some(Kind::File),
            Some(Kind::File),
            Some(Kind::Dir),
            Some(Kind::Symlink),
            Some(Kind::Symlink),
            Some(Kind::Hardlink),
            Some(Kind::Fifo),
            Some(Kind::CharDevice),
            Some(Kind::BlockDevice),
            None,
        ]);
        let Some(kind) = kind else {
            let name = input.pick(&[
                "user.test",
                "user.overlay.opaque",
                "security.capability",
                "trusted.overlay.redirect",
            ]);
            tar.xattrs(&[(name, b"y")]);
            continue;
        };
        let name = names.name(input, outside);
        let link = names.target(input, outside);
        let mode = input.pick(MODES);
        let data = input.take(16);
        tar.entry(kind, &name, &link, mode, data);
        if input.is_empty() {
            break;
        }
    }
    tar.finish()
}

/// `clean` and `absolute` never produce a path that leaves its root.
pub fn paths(data: &[u8]) {
    let path = Path::new(OsStr::from_bytes(data));
    match clean(path) {
        Ok(cleaned) => {
            assert!(
                cleaned
                    .components()
                    .all(|c| matches!(c, Component::Normal(_))),
                "{cleaned:?}"
            );
            assert_eq!(clean(&cleaned).unwrap(), cleaned);
        }
        Err(_) => assert!(path.components().any(|c| c == Component::ParentDir)),
    }
    let text = String::from_utf8_lossy(data);
    let (cwd, rel) = text.split_once('\n').unwrap_or(("/", &text));
    if let Ok(resolved) = absolute(cwd, rel) {
        assert!(resolved.starts_with('/'), "{resolved:?}");
        assert!(
            Path::new(&resolved)
                .components()
                .all(|c| matches!(c, Component::RootDir | Component::Normal(_))),
            "{resolved:?}"
        );
        assert_eq!(absolute("/", &resolved).unwrap(), resolved);
    }
}

/// Symlinks in a build context resolve inside it, and a selected COPY
/// source is never excluded by `.dockerignore`.
pub fn context(data: &[u8]) {
    let mut input = Input(data);
    let sandbox = Sandbox::new();
    let root = &sandbox.root;
    let mut names = Names::context();
    for _ in 0..input.below(12) {
        let name = names.name(&mut input, &sandbox.outside);
        let target = PathBuf::from(OsStr::from_bytes(
            &names.target(&mut input, &sandbox.outside),
        ));
        let op = input.below(3);
        // Build the tree without following its own symlinks out of the root.
        let Ok(rel) = clean(Path::new(OsStr::from_bytes(&name))) else {
            continue;
        };
        let Ok(name) = checked_path(root, &rel) else {
            continue;
        };
        if rel.as_os_str().is_empty() || name.is_symlink() {
            continue;
        }
        let parent = name.parent().unwrap();
        let _ = match op {
            0 => fs::create_dir_all(&name),
            1 => fs::create_dir_all(parent).and_then(|_| symlink(&target, &name)),
            _ => fs::create_dir_all(parent).and_then(|_| fs::write(&name, "context")),
        };
    }
    sandbox.check();
    let rules = if input.below(4) == 0 {
        String::from_utf8_lossy(input.take(64)).into_owned()
    } else {
        // Rules about the names in the tree are the ones worth breaking.
        let mut rules = String::new();
        for _ in 0..1 + input.below(3) {
            if input.below(4) == 0 {
                rules.push('!');
            }
            let name = match names.0.len() {
                0 => input.pick(CONTEXT_COMPONENTS).as_bytes().to_vec(),
                n => names.0[input.below(n)].clone(),
            };
            rules.push_str(&String::from_utf8_lossy(&name));
            rules.push_str(input.pick(&["", "", "/", "*", "/**"]));
            rules.push('\n');
        }
        rules
    };
    let Ok(ignore) = Ignore::parse(&rules) else {
        return;
    };
    let store = Store::locked_in(&sandbox.scratch("store"), false).unwrap();
    let files = ContextFiles {
        root,
        ignore: &ignore,
        source_catalog: None,
        store: &store,
    };
    for _ in 0..4 {
        let query = if input.below(2) == 0 {
            names.existing(&mut input, &sandbox.outside)
        } else {
            names.name(&mut input, &sandbox.outside)
        };
        let query = Path::new(OsStr::from_bytes(&query));
        if let Ok(resolved) = resolve(root, query) {
            assert!(resolved.starts_with(root), "{query:?} -> {resolved:?}");
            let mut prefix = root.clone();
            for c in resolved.strip_prefix(root).unwrap().components() {
                prefix.push(c);
                assert!(!prefix.is_symlink(), "{query:?} -> {resolved:?}");
            }
        }
        let Some(source) = query.to_str() else {
            continue;
        };
        if let Ok(matches) = files.expand(source) {
            for (original, resolved) in matches {
                assert!(original.starts_with(root), "{source:?} -> {original:?}");
                assert!(resolved.starts_with(root), "{source:?} -> {resolved:?}");
                if !ignore.has_exceptions() {
                    for path in [&original, &resolved] {
                        let rel = path.strip_prefix(root).unwrap();
                        assert!(!ignore.excluded(rel), "{rules:?} {source:?} -> {rel:?}");
                    }
                }
            }
        }
    }
    sandbox.check();
}

/// `.dockerignore` parsing never panics, and pruning a directory is sound:
/// it only happens when nothing below it can be included.
pub fn dockerignore(data: &[u8]) {
    let split = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    let rules = String::from_utf8_lossy(&data[..split]);
    let Ok(ignore) = Ignore::parse(&rules) else {
        return;
    };
    let paths: Vec<_> = data[split..]
        .split(|&b| b == b'\n' || b == 0)
        .filter_map(|p| clean(Path::new(OsStr::from_bytes(p))).ok())
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    for path in &paths {
        let excluded = ignore.excluded(path);
        for child in &paths {
            let below = path.join(child);
            if ignore.can_prune(path) {
                assert!(
                    ignore.excluded(&below),
                    "{rules:?}: pruned {path:?}, kept {below:?}"
                );
            }
            if excluded && !ignore.has_exceptions() {
                assert!(
                    ignore.excluded(&below),
                    "{rules:?}: {path:?} but not {below:?}"
                );
            }
        }
    }
}

/// ADD archives and local exports stay inside their root and never leave a
/// setuid, setgid or device file on the host.
pub fn unpack(data: &[u8]) {
    let mut input = Input(data);
    let merge = input.below(2) == 0;
    let sandbox = Sandbox::new();
    let mut names = Names::archive();
    if merge {
        names.0 = vec![b"dir".to_vec(), b"link".to_vec()];
    }
    let archive = archive(&mut input, &sandbox.outside, &mut names);
    if merge {
        // A local export can target a directory that already has content.
        fs::create_dir(sandbox.root.join("dir")).unwrap();
        fs::write(sandbox.root.join("dir/file"), "user").unwrap();
        symlink(&sandbox.outside, sandbox.root.join("link")).unwrap();
        let _ = merge_files(&archive[..], &sandbox.root);
        sandbox.check_no_setid();
    } else {
        let _ = unpack_files(&archive[..], &sandbox.root);
        sandbox.check_host_safe();
    }
    sandbox.check();
}

/// Portable layer extraction stays inside its root, across layers, and never
/// leaves a setuid, setgid or device file on the host.
pub fn layers(data: &[u8]) {
    let mut input = Input(data);
    let sandbox = Sandbox::new();
    let store = Store::locked_in(&sandbox.scratch("store"), false).unwrap();
    let mut names = Names::archive();
    for _ in 0..1 + input.below(3) {
        let layer = archive(&mut input, &sandbox.outside, &mut names);
        let Ok(d) = store.put(LAYER, &layer) else {
            break;
        };
        if extract(&store, &d, &sandbox.root, Extraction::Portable).is_err() {
            break;
        }
    }
    sandbox.check_host_safe();
    sandbox.check();
}

/// `docker load` and OCI archive imports only write content-addressed blobs.
pub fn import(data: &[u8]) {
    let mut input = Input(data);
    let sandbox = Sandbox::new();
    let store = Store::locked_in(&sandbox.scratch("store"), false).unwrap();
    let archive = if input.below(2) == 0 {
        input.0.to_vec()
    } else {
        let mut tar = RawTar::default();
        while !input.is_empty() {
            let name = input.pick(&[
                "index.json",
                "manifest.json",
                "oci-layout",
                "blobs/sha256/e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                "blobs/sha256/../../../outside/x",
                "../index.json",
                "config.json",
                "layer.tar",
            ]);
            let data = input.take(96);
            tar.entry(Kind::File, name.as_bytes(), b"", 0o644, data);
        }
        tar.finish()
    };
    let _ = store.import(&archive[..], None);
    assert_eq!(fs::read_dir(&sandbox.root).unwrap().count(), 0);
    sandbox.check();
}

/// Compression detection and decoding never panic on hostile streams.
pub fn decompress(data: &[u8]) {
    if let Ok(reader) = decoded(data) {
        let _ = std::io::copy(&mut reader.take(64 << 20), &mut std::io::sink());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::XorShift;

    /// Run a harness on fixed seeds, then on deterministic random input.
    fn run(harness: fn(&[u8]), seeds: &[&[u8]], iterations: usize) {
        for seed in seeds {
            harness(seed);
        }
        let mut rng = XorShift::new(0x5eed_f1a5_bbac_e000);
        for _ in 0..iterations {
            harness(&rng.bytes(256));
        }
    }

    #[test]
    fn paths_never_escape() {
        run(
            paths,
            &[
                b"",
                b"/",
                b"..",
                b"a/../..",
                b"/app\n../../etc",
                b"\xff/\xfe",
                b"a\n/b/../../c",
            ],
            5000,
        );
    }

    #[test]
    fn context_symlinks_and_ignores_hold() {
        run(context, &[b"", &[1; 64], &[0x41; 128]], 300);
    }

    #[test]
    fn dockerignore_pruning_is_sound() {
        run(
            dockerignore,
            &[
                b"secret\0secret\nsecret/x",
                b"*\n!src\0src\nsrc/a\nother",
                b"a/**/b\n!a/x\0a\na/x\nb\na/x/b",
                b"/../x\0x\nx/y",
            ],
            5000,
        );
    }

    #[test]
    fn unpacked_archives_stay_inside_the_root() {
        run(unpack, &[b"", &[0; 32], &[3; 64]], 400);
    }

    #[test]
    fn extracted_layers_stay_inside_the_root() {
        run(layers, &[b"", &[0; 32], &[3; 64]], 300);
    }

    #[test]
    fn imports_only_write_blobs() {
        run(import, &[b"", &[1; 32]], 300);
    }

    #[test]
    fn decompression_never_panics() {
        run(
            decompress,
            &[
                b"\x1f\x8b",
                b"BZh9",
                b"\xfd7zXZ\0\0",
                b"\x28\xb5\x2f\xfd\0\0",
            ],
            2000,
        );
    }
}
