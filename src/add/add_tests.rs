//! ADD fetches URLs and Git repositories named by an untrusted Dockerfile.
//! Checksums must hold, host repositories must stay out of reach, and only
//! ADD (never COPY, never a remote URL without --unpack) extracts archives.
use super::*;
use crate::{
    sources::http_fixture::{Reply, Server},
    store::{Store, hash},
    testing::{RawTar, Sandbox},
};
use std::io::Read;

struct Fixture {
    sandbox: Sandbox,
    store: Store,
    ignore: Ignore,
}

impl Fixture {
    fn new() -> Self {
        let sandbox = Sandbox::new();
        let store = Store::locked_in(&sandbox.scratch("store"), false).unwrap();
        let root = &sandbox.root;
        fs::write(root.join("a.txt"), "a").unwrap();
        fs::write(root.join("b.txt"), "b").unwrap();
        fs::write(root.join("bundle.tar"), archive()).unwrap();
        Self {
            sandbox,
            store,
            ignore: Ignore::default(),
        }
    }

    /// Apply and return the regular files of the layer: path -> (mode, data).
    fn apply(&self, add: &Add, sources: &[&str], dest: &str) -> Result<Files> {
        let files = ContextFiles {
            root: &self.sandbox.root,
            ignore: &self.ignore,
            source_catalog: None,
            store: &self.store,
        };
        let image = Image::empty(&crate::platform::Platform::host().unwrap());
        let spec = Copy {
            sources: sources.iter().map(|s| s.to_string()).collect(),
            dest: dest.into(),
            ..Default::default()
        };
        let result = add.apply(&files, &image, &mut Catalog::default(), &spec, false, None);
        self.sandbox.check();
        let (layer, _) = result?;
        let blob = self.store.read(&layer.blob).unwrap();
        let mut tar = tar::Archive::new(&blob[..]);
        let mut out = Files::new();
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.header().entry_type() != tar::EntryType::Regular {
                continue;
            }
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            let mode = entry.header().mode().unwrap() & 0o7777;
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            out.insert(path, (mode, data));
        }
        Ok(out)
    }
}

type Files = BTreeMap<String, (u32, Vec<u8>)>;

fn archive() -> Vec<u8> {
    RawTar::build(|t| {
        t.dir("pkg").file_mode("pkg/bin", 0o755, b"binary");
    })
}

fn names(files: &Files) -> Vec<&str> {
    files.keys().map(String::as_str).collect()
}

fn message<T>(result: Result<T>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(e) => format!("{e:#}"),
    }
}

fn remote() -> Add {
    Add {
        remote: true,
        ..Default::default()
    }
}

fn pinned(data: &[u8]) -> Add {
    Add {
        checksum: Some(format!("sha256:{}", hash(data))),
        ..remote()
    }
}

#[test]
fn add_url_uses_the_last_path_segment_and_owner_only_mode() {
    let fixture = Fixture::new();
    let server = Server::start(|_| Reply::ok("#!/bin/sh\n"));
    let url = server.url("/releases/v1/tool.sh?token=abc");
    let files = fixture
        .apply(&pinned(b"#!/bin/sh\n"), &[&url], "/opt/")
        .unwrap();
    assert_eq!(
        files,
        Files::from([("opt/tool.sh".into(), (0o600, b"#!/bin/sh\n".to_vec()))])
    );
}

#[test]
fn add_url_with_a_wrong_checksum_adds_nothing() {
    let fixture = Fixture::new();
    let server = Server::start(|_| Reply::ok("tampered"));
    let url = server.url("/tool.sh");
    assert_eq!(
        message(fixture.apply(&pinned(b"original"), &[&url], "/opt/")),
        "ADD checksum mismatch"
    );
}

#[test]
fn add_url_without_a_filename_needs_a_file_destination() {
    let fixture = Fixture::new();
    let server = Server::start(|_| Reply::ok("index"));
    let url = server.url("/");
    assert_eq!(
        message(fixture.apply(&remote(), &[&url], "/dir/")),
        "cannot infer ADD filename from URL"
    );
    let files = fixture.apply(&remote(), &[&url], "/index.html").unwrap();
    assert_eq!(names(&files), ["index.html"]);
    assert_eq!(files["index.html"].1, b"index");
}

#[test]
fn add_url_with_dot_dot_segments_stays_inside_the_destination() {
    let fixture = Fixture::new();
    let server = Server::start(|_| Reply::ok("x"));
    let url = server.url("/a/%2e%2e/%2E%2E/passwd");
    let files = fixture.apply(&remote(), &[&url], "/dst/").unwrap();
    assert_eq!(names(&files), ["dst/passwd"]);
}

#[test]
fn remote_archives_are_extracted_only_with_unpack() {
    let fixture = Fixture::new();
    let server = Server::start(|r| {
        if r.path() == "/pkg.tar" {
            Reply::ok(archive())
        } else {
            Reply::ok("plain")
        }
    });
    let url = server.url("/pkg.tar");
    let kept = fixture.apply(&remote(), &[&url], "/dl/").unwrap();
    assert_eq!(
        kept,
        Files::from([("dl/pkg.tar".into(), (0o600, archive()))])
    );
    let unpack = Add {
        unpack: Some(true),
        ..remote()
    };
    let extracted = fixture.apply(&unpack, &[&url], "/dl/").unwrap();
    assert_eq!(
        extracted,
        Files::from([("dl/pkg/bin".into(), (0o755, b"binary".to_vec()))])
    );
    assert_eq!(
        message(fixture.apply(&unpack, &[&server.url("/notes.txt")], "/dl/")),
        "remote ADD --unpack requires a tar archive"
    );
}

#[test]
fn checksum_and_keep_git_dir_need_a_single_remote_source() {
    let fixture = Fixture::new();
    let server = Server::start(|_| Reply::ok("x"));
    let url = server.url("/x");
    let with_checksum = pinned(b"x");
    assert_eq!(
        message(fixture.apply(&with_checksum, &[&url, &url], "/d/")),
        "--checksum requires a single source"
    );
    assert_eq!(
        message(fixture.apply(&with_checksum, &["a.txt"], "/d/")),
        "--checksum requires a remote source"
    );
    let inline = Add {
        inline: BTreeMap::from([(0, ("s.sh".to_owned(), "echo".to_owned()))]),
        ..pinned(b"echo")
    };
    assert_eq!(
        message(fixture.apply(&inline, &["<<s.sh"], "/d/")),
        "--checksum requires a remote source"
    );
    let keep = Add {
        keep_git: true,
        ..remote()
    };
    assert_eq!(
        message(fixture.apply(&keep, &["a.txt"], "/d/")),
        "--keep-git-dir requires a Git source"
    );
    assert_eq!(server.count(), 0);
}

#[test]
fn dockerfile_add_cannot_clone_host_repositories() {
    let fixture = Fixture::new();
    let repo = format!("file://{}/repo.git", fixture.sandbox.outside.display());
    assert_eq!(
        message(fixture.apply(&remote(), &[&repo], "/src/")),
        "Dockerfile Git sources cannot select host files"
    );
    // Not a Git URL for ADD: looked up in the context, where it is missing.
    let prefixed = format!("git+{repo}");
    assert!(
        message(fixture.apply(&remote(), &[&prefixed], "/src/")).contains("file missing"),
        "{prefixed}"
    );
}

#[test]
fn inline_heredoc_files_are_world_readable_and_join_other_sources() {
    let fixture = Fixture::new();
    let add = Add {
        inline: BTreeMap::from([(0, ("run.sh".to_owned(), "echo hi\n".to_owned()))]),
        ..Default::default()
    };
    // Several sources turn a destination without a slash into a directory.
    let files = fixture.apply(&add, &["<<run.sh", "a.txt"], "/out").unwrap();
    assert_eq!(names(&files), ["out/a.txt", "out/run.sh"]);
    assert_eq!(files["out/run.sh"], (0o644, b"echo hi\n".to_vec()));
}

#[test]
fn add_extracts_local_archives_but_copy_does_not() {
    let fixture = Fixture::new();
    let extracted = fixture.apply(&remote(), &["bundle.tar"], "/x/").unwrap();
    assert_eq!(
        extracted,
        Files::from([("x/pkg/bin".into(), (0o755, b"binary".to_vec()))])
    );
    let no_unpack = Add {
        unpack: Some(false),
        ..remote()
    };
    let kept = fixture.apply(&no_unpack, &["bundle.tar"], "/x/").unwrap();
    assert_eq!(names(&kept), ["x/bundle.tar"]);
    assert_eq!(kept["x/bundle.tar"].1, archive());
    let copied = fixture
        .apply(&Add::default(), &["bundle.tar"], "/x/")
        .unwrap();
    assert_eq!(names(&copied), ["x/bundle.tar"]);
}

#[test]
fn add_of_a_directory_copies_archives_inside_it_unextracted() {
    let fixture = Fixture::new();
    let files = fixture.apply(&remote(), &["."], "/ctx/").unwrap();
    assert_eq!(names(&files), ["ctx/a.txt", "ctx/b.txt", "ctx/bundle.tar"]);
}

#[test]
fn add_globs_must_match_and_many_matches_make_a_directory() {
    let fixture = Fixture::new();
    assert_eq!(
        message(fixture.apply(&remote(), &["*.zip"], "/out")),
        "ADD *.zip: no files matched"
    );
    let files = fixture.apply(&remote(), &["*.txt"], "/out").unwrap();
    assert_eq!(names(&files), ["out/a.txt", "out/b.txt"]);
    let single = fixture.apply(&remote(), &["a.*"], "/renamed").unwrap();
    assert_eq!(names(&single), ["renamed"]);
}

/// Owners of every entry of the layer: path -> (uid, gid).
fn owners(fixture: &Fixture, owner: Option<&str>) -> BTreeMap<String, (u64, u64)> {
    let files = ContextFiles {
        root: &fixture.sandbox.root,
        ignore: &fixture.ignore,
        source_catalog: None,
        store: &fixture.store,
    };
    let image = Image::empty(&crate::platform::Platform::host().unwrap());
    let spec = Copy {
        sources: vec!["implied.tar".into()],
        dest: "/x/".into(),
        owner: owner.map(str::to_owned),
        ..Default::default()
    };
    let (layer, _) = remote()
        .apply(&files, &image, &mut Catalog::default(), &spec, false, None)
        .unwrap();
    let blob = fixture.store.read(&layer.blob).unwrap();
    tar::Archive::new(&blob[..])
        .entries()
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let path = e.path().unwrap().to_string_lossy().into_owned();
            (path, (e.header().uid().unwrap(), e.header().gid().unwrap()))
        })
        .collect()
}

#[test]
fn add_chown_leaves_directories_implied_by_an_archive_root_owned() {
    let fixture = Fixture::new();
    // `deep/a/b` has no entry of its own. BuildKit: `/x 7:8`, `/x/deep 0:0`,
    // `/x/deep/a/b 0:0`, `/x/deep/a/b/f 7:8`, and `/x/pkg 7:8`.
    let tar = RawTar::build(|t| {
        t.dir("pkg").file("pkg/tool", b"t").file("deep/a/b/f", b"f");
    });
    fs::write(fixture.sandbox.root.join("implied.tar"), tar).unwrap();
    let chowned = owners(&fixture, Some("7:8"));
    for (path, owner) in [
        ("x/deep", (0, 0)),
        ("x/deep/a", (0, 0)),
        ("x/deep/a/b", (0, 0)),
        ("x/deep/a/b/f", (7, 8)),
        ("x/pkg", (7, 8)),
        ("x/pkg/tool", (7, 8)),
    ] {
        let found = chowned
            .iter()
            .find(|(p, _)| p.trim_end_matches('/') == path)
            .unwrap_or_else(|| panic!("{path} in {chowned:?}"));
        assert_eq!(*found.1, owner, "{path}");
    }
    // Without --chown, archive entries keep their own owner.
    let kept = owners(&fixture, None);
    assert!(kept.values().all(|o| *o == (0, 0)), "{kept:?}");
}
