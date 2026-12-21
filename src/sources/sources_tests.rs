//! Remote build inputs come from servers and repositories the build does not
//! control. Downloads must match their checksum before anything is stored,
//! Git references must never become git options or refspecs, and Dockerfile
//! sources must never select host repositories or leave their checkout.
use super::*;
use crate::{
    cli::{Action, Cli},
    sources::http_fixture::{Reply, Server},
    testing::RawTar,
};
use clap::Parser;
use std::{
    os::unix::fs::symlink,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

fn store() -> (TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::locked_in(&dir.path().join("store"), false).unwrap();
    (dir, store)
}

fn digest(data: &[u8]) -> String {
    format!("sha256:{}", hash(data))
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn message<T>(result: Result<T>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(e) => format!("{e:#}"),
    }
}

#[test]
fn urls_are_classified_by_scheme_and_repository_suffix() {
    for url in ["https://h/x", "http://h/x"] {
        assert!(http(url), "{url}");
    }
    for url in ["ftp://h/x", "file:///x", "https:/h", "h/x", "//h/x"] {
        assert!(!http(url), "{url}");
    }
    for url in [
        "git@github.com:org/repo",
        "git://h/repo",
        "ssh://git@h/repo",
        "git+https://h/repo",
        "git+http://h/repo",
        "https://h/repo.git",
        "https://h/repo.git/",
        "https://h/repo.git#main:sub",
        "https://h/repo.git?ref=main",
        "file:///srv/repo.git",
    ] {
        assert!(is_git(url), "{url}");
    }
    for url in [
        "https://h/archive.tar.gz",
        "https://h/repo.git.tar",
        // The suffix must be on the path, not in a query or fragment.
        "https://h/download?name=repo.git",
        "https://h/file#x.git",
        "file:///srv/repo",
        "ftp://h/repo.git",
        "/srv/repo.git",
    ] {
        assert!(!is_git(url), "{url}");
    }
}

#[test]
fn display_source_drops_credentials_signatures_and_fragments() {
    for (src, shown) in [
        (
            "https://user:s3cret@h.test/a.tar?X-Amz-Signature=abc&X-Amz-Credential=AKID#frag",
            "https://h.test/a.tar",
        ),
        (
            "https://ghp_token@github.com/org/repo.git#main:sub",
            "https://github.com/org/repo.git",
        ),
        (
            "git+https://x-access-token:ghs_t@github.com/o/r#v1",
            "git+https://github.com/o/r",
        ),
        ("ssh://git@h.test/repo", "ssh://h.test/repo"),
        ("http://h.test/plain", "http://h.test/plain"),
    ] {
        assert_eq!(display_source(src), shown, "{src}");
    }
    // Neither URLs nor secrets: shown as written.
    for src in [
        "app/src",
        "git@github.com:org/repo.git",
        "docker-image://alpine",
    ] {
        assert_eq!(display_source(src), src);
    }
}

#[test]
fn download_rejects_non_http_urls_and_malformed_checksums_before_any_request() {
    let (_dir, store) = store();
    let server = Server::start(|_| Reply::ok("data"));
    assert_eq!(
        message(download(&store, "file:///etc/passwd", None, false)),
        "expected an HTTP(S) URL"
    );
    for checksum in [
        "md5:d41d8cd98f00b204e9800998ecf8427e",
        "sha256:abc",
        &format!("sha256:{}", "g".repeat(64)),
        &hash(b"data"),
    ] {
        assert!(
            download(&store, &server.url("/f"), Some(checksum), false).is_err(),
            "{checksum}"
        );
    }
    assert_eq!(server.count(), 0);
}

#[test]
fn download_verifies_the_checksum_and_reuses_the_cached_blob() {
    let (_dir, store) = store();
    let server = Server::start(|_| Reply::ok("hello"));
    let url = server.url("/file.txt");
    let sum = digest(b"hello");
    let path = download(&store, &url, Some(&sum), false).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"hello");
    assert!(path.starts_with(store.root.join("blobs/sha256")));
    let record: Download =
        serde_json::from_slice(&fs::read(store.root.join("http").join(hash(&url))).unwrap())
            .unwrap();
    assert_eq!(record.blob.digest, sum);
    assert_eq!(record.blob.size, 5);
    // A pinned checksum that is already stored needs no request.
    assert_eq!(download(&store, &url, Some(&sum), false).unwrap(), path);
    assert_eq!(server.count(), 1);
    // no_cache always asks the server again.
    assert_eq!(download(&store, &url, Some(&sum), true).unwrap(), path);
    assert_eq!(server.count(), 2);
}

#[test]
fn download_with_a_wrong_checksum_stores_nothing() {
    let (_dir, store) = store();
    let server = Server::start(|_| Reply::ok("tampered"));
    let url = server.url("/file.txt");
    assert_eq!(
        message(download(&store, &url, Some(&digest(b"expected")), false)),
        "ADD checksum mismatch"
    );
    assert_eq!(entries(&store.root.join("http")), Vec::<String>::new());
    assert!(
        !store
            .root
            .join("blobs/sha256")
            .join(hash("tampered"))
            .exists()
    );
    assert_eq!(entries(&store.root.join("work")), Vec::<String>::new());
}

#[test]
fn download_uppercase_checksum_is_not_accepted() {
    let (_dir, store) = store();
    let server = Server::start(|_| Reply::ok("hello"));
    let upper = format!("sha256:{}", hash(b"hello").to_ascii_uppercase());
    assert!(download(&store, &server.url("/f"), Some(&upper), false).is_err());
    assert_eq!(entries(&store.root.join("http")), Vec::<String>::new());
}

#[test]
fn a_new_checksum_is_verified_against_fresh_content() {
    let (_dir, store) = store();
    let server = Server::start(|_| Reply::ok("v1"));
    let url = server.url("/f");
    download(&store, &url, None, false).unwrap();
    download(&store, &url, Some(&digest(b"v1")), false).unwrap();
    assert_eq!(server.count(), 1, "cached digest matched the pin");
    assert_eq!(
        message(download(&store, &url, Some(&digest(b"v2")), false)),
        "ADD checksum mismatch"
    );
    assert_eq!(server.count(), 2);
}

#[test]
fn download_revalidates_with_etag_and_last_modified() {
    let (_dir, store) = store();
    let server = Server::start(|r| {
        if r.header("if-none-match").is_some() {
            Reply::status(304)
        } else {
            Reply::ok("body")
                .header("etag", "\"v1\"")
                .header("last-modified", "Wed, 21 Oct 2015 07:28:00 GMT")
        }
    });
    let url = server.url("/f");
    let first = download(&store, &url, None, false).unwrap();
    let second = download(&store, &url, None, false).unwrap();
    assert_eq!(first, second);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].header("if-none-match"), None);
    assert_eq!(requests[1].header("if-none-match"), Some("\"v1\""));
    assert_eq!(
        requests[1].header("if-modified-since"),
        Some("Wed, 21 Oct 2015 07:28:00 GMT")
    );
}

#[test]
fn no_cache_downloads_without_revalidation_headers() {
    let (_dir, store) = store();
    let count = Arc::new(AtomicUsize::new(0));
    let n = count.clone();
    let server = Server::start(move |_| {
        let body = format!("v{}", n.fetch_add(1, Ordering::SeqCst));
        Reply::ok(body).header("etag", "\"tag\"")
    });
    let url = server.url("/f");
    download(&store, &url, None, false).unwrap();
    let path = download(&store, &url, None, true).unwrap();
    assert_eq!(fs::read(path).unwrap(), b"v1");
    assert_eq!(server.requests()[1].header("if-none-match"), None);
}

#[test]
fn not_modified_without_cached_content_is_an_error() {
    let (_dir, store) = store();
    let server = Server::start(|_| Reply::status(304));
    assert_eq!(
        message(download(&store, &server.url("/f"), None, false)),
        "HTTP 304 without cached content"
    );
}

#[test]
fn not_modified_cannot_satisfy_a_different_checksum() {
    let (_dir, store) = store();
    let calls = Arc::new(AtomicUsize::new(0));
    let n = calls.clone();
    // A hostile server answers 304 to a request that had no validators.
    let server = Server::start(move |_| {
        if n.fetch_add(1, Ordering::SeqCst) == 0 {
            Reply::ok("v1")
        } else {
            Reply::status(304)
        }
    });
    let url = server.url("/f");
    download(&store, &url, None, false).unwrap();
    assert_eq!(
        message(download(&store, &url, Some(&digest(b"v2")), false)),
        "ADD checksum mismatch"
    );
    assert_eq!(server.requests()[1].header("if-none-match"), None);
}

#[test]
fn only_200_responses_are_stored() {
    let (_dir, store) = store();
    let server = Server::start(|_| Reply::status(204));
    assert_eq!(
        message(download(&store, &server.url("/f"), None, false)),
        "unexpected HTTP source status 204 No Content"
    );
    assert_eq!(entries(&store.root.join("http")), Vec::<String>::new());
}

#[test]
fn http_errors_do_not_reveal_credentials_or_signed_queries() {
    let (_dir, store) = store();
    for reply in [|| Reply::status(404), || Reply::status(500), Reply::hang_up] {
        let server = Server::start(move |_| reply());
        let url = format!(
            "http://user:pa55word@{}/f?X-Amz-Signature=deadbeef",
            server.addr
        );
        let text = message(download(&store, &url, None, false));
        assert!(!text.contains("pa55word"), "{text}");
        assert!(!text.contains("deadbeef"), "{text}");
    }
}

#[test]
fn redirects_to_another_host_do_not_forward_url_credentials() {
    let (_dir, store) = store();
    let other = Server::start(|_| Reply::ok("moved"));
    let target = other.url("/moved");
    let origin = Server::start(move |_| Reply::status(302).header("location", &target));
    let url = format!("http://user:pa55word@{}/f", origin.addr);
    let path = download(&store, &url, None, false).unwrap();
    assert_eq!(fs::read(path).unwrap(), b"moved");
    let sent = origin.requests()[0]
        .header("authorization")
        .map(str::to_owned);
    assert!(sent.is_some_and(|v| v.starts_with("Basic ")));
    let forwarded = &other.requests()[0];
    assert_eq!(forwarded.header("authorization"), None);
    assert!(!forwarded.raw().contains("pa55word"));
}

#[test]
fn unreadable_cache_records_are_replaced() {
    let (_dir, store) = store();
    let server = Server::start(|_| Reply::ok("fresh"));
    let url = server.url("/f");
    let record = store.root.join("http").join(hash(&url));
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::write(&record, "{not json").unwrap();
    let path = download(&store, &url, None, false).unwrap();
    assert_eq!(fs::read(path).unwrap(), b"fresh");
    let parsed: Download = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert_eq!(parsed.blob.digest, digest(b"fresh"));
    assert_eq!(server.requests()[0].header("if-none-match"), None);
}

fn write(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, data).unwrap();
    path
}

fn read_all(reader: Option<Box<dyn Read>>) -> Option<Vec<u8>> {
    reader.map(|mut r| {
        let mut data = Vec::new();
        r.read_to_end(&mut data).unwrap();
        data
    })
}

#[test]
fn tar_reader_detects_archives_by_header_checksum() {
    let dir = tempfile::tempdir().unwrap();
    let tar = RawTar::build(|t| {
        t.file("a", b"alpha");
    });
    // The whole stream is returned, including the probed header block.
    let plain = write(dir.path(), "data.bin", &tar);
    assert_eq!(read_all(tar_reader(&plain).unwrap()).unwrap(), tar);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    let gzipped = write(dir.path(), "x.txt", &gz.finish().unwrap());
    assert_eq!(read_all(tar_reader(&gzipped).unwrap()).unwrap(), tar);
    // An end-of-archive block is an empty archive.
    let zeros = write(dir.path(), "zeros", &[0; 1024]);
    assert!(tar_reader(&zeros).unwrap().is_some());
}

#[test]
fn tar_reader_treats_other_content_as_a_plain_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut corrupt = RawTar::build(|t| {
        t.file("a", b"alpha");
    });
    corrupt[0] ^= 1;
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&[b'x'; 600]).unwrap();
    for (name, data) in [
        ("empty", Vec::new()),
        ("short", b"FROM scratch\n".to_vec()),
        ("text", b"x".repeat(600)),
        ("corrupt.tar", corrupt),
        ("file.gz", gz.finish().unwrap()),
    ] {
        let path = write(dir.path(), name, &data);
        assert!(tar_reader(&path).unwrap().is_none(), "{name}");
    }
}

#[test]
fn dockerfile_git_sources_cannot_select_host_repositories() {
    let (_dir, store) = store();
    for url in ["file:///etc", "git+file:///srv/private.git"] {
        assert_eq!(
            message(git(&store, url, false, false, None)),
            "Dockerfile Git sources cannot select host files",
            "{url}"
        );
    }
    assert_eq!(entries(&store.root.join("work")), Vec::<String>::new());
}

#[test]
fn git_references_cannot_become_options_or_refspecs() {
    let (_dir, store) = store();
    for url in [
        "https://example.invalid/r.git#-uattack",
        "https://example.invalid/r.git#--upload-pack=touch:sub",
        "https://example.invalid/r.git?ref=--upload-pack=x",
        "https://example.invalid/r.git?ref=main:refs/heads/evil",
        "https://example.invalid/r.git?ref=main%0Aevil",
        "https://example.invalid/r.git?branch=a%0Ab",
    ] {
        assert_eq!(
            message(git(&store, url, false, false, None)),
            "invalid Git reference",
            "{url}"
        );
    }
    assert_eq!(
        message(git(
            &store,
            "https://example.invalid/r.git?depth=1",
            false,
            false,
            None
        )),
        "unsupported Git query depth"
    );
    // Nothing ran: no checkout directory was created.
    assert_eq!(entries(&store.root.join("work")), Vec::<String>::new());
}

/// A local repository: tag `v1` on the first commit, branch `feature`, and
/// `main` one commit ahead. Returns None when git is not installed.
struct Repo {
    _dir: TempDir,
    url: String,
    v1: String,
    head: String,
}

fn git_cmd(dir: &Path, args: &[&str]) -> String {
    // Isolate fixture commits from the machine's Git configuration.
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn repo() -> Option<Repo> {
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("git is not installed: skipping");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap().join("repo");
    fs::create_dir(&path).unwrap();
    git_cmd(&path, &["init", "--quiet"]);
    git_cmd(&path, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    fs::create_dir(path.join("sub")).unwrap();
    fs::write(path.join("README"), "v1").unwrap();
    fs::write(path.join("sub/file"), "sub").unwrap();
    symlink("../../../..", path.join("climb")).unwrap();
    symlink("/etc", path.join("host")).unwrap();
    git_cmd(&path, &["add", "-A"]);
    git_cmd(&path, &["commit", "--quiet", "-m", "v1"]);
    git_cmd(&path, &["tag", "v1"]);
    git_cmd(&path, &["checkout", "--quiet", "-b", "feature"]);
    fs::write(path.join("README"), "feature").unwrap();
    git_cmd(&path, &["commit", "--quiet", "-am", "feature"]);
    git_cmd(&path, &["checkout", "--quiet", "main"]);
    fs::write(path.join("README"), "main").unwrap();
    git_cmd(&path, &["commit", "--quiet", "-am", "main"]);
    Some(Repo {
        url: format!("file://{}", path.display()),
        v1: git_cmd(&path, &["rev-parse", "v1"]),
        head: git_cmd(&path, &["rev-parse", "HEAD"]),
        _dir: dir,
    })
}

fn checkout(store: &Store, url: &str, keep: bool, pin: Option<&str>) -> Result<(TempDir, PathBuf)> {
    git(store, url, keep, true, pin)
}

#[test]
fn git_checks_out_head_without_the_git_directory() {
    let Some(repo) = repo() else { return };
    let (_dir, store) = store();
    let (temp, root) = checkout(&store, &repo.url, false, None).unwrap();
    assert_eq!(root, temp.path());
    assert_eq!(fs::read_to_string(root.join("README")).unwrap(), "main");
    assert!(!root.join(".git").exists());
    let (_temp, kept) = checkout(&store, &format!("git+{}", repo.url), true, None).unwrap();
    assert!(kept.join(".git").is_dir());
    assert_eq!(fs::read_to_string(kept.join("README")).unwrap(), "main");
}

#[test]
fn git_fragment_selects_the_reference_and_subdirectory() {
    let Some(repo) = repo() else { return };
    let (_dir, store) = store();
    let readme = |url: String| {
        let (_t, root) = checkout(&store, &url, false, None).unwrap();
        fs::read_to_string(root.join("README")).unwrap()
    };
    assert_eq!(readme(format!("{}#feature", repo.url)), "feature");
    assert_eq!(readme(format!("{}#v1", repo.url)), "v1");
    assert_eq!(readme(format!("{}?branch=feature", repo.url)), "feature");
    assert_eq!(readme(format!("{}?ref=refs/tags/v1", repo.url)), "v1");
    for url in [
        format!("{}#v1:sub", repo.url),
        format!("{}?tag=v1&subdir=sub", repo.url),
        format!("{}#:/sub/", repo.url),
    ] {
        let (temp, root) = checkout(&store, &url, false, None).unwrap();
        assert_eq!(root, temp.path().join("sub"), "{url}");
        assert_eq!(entries(&root), ["file"], "{url}");
    }
}

#[test]
fn git_subdirectory_cannot_leave_the_checkout() {
    let Some(repo) = repo() else { return };
    let (_dir, store) = store();
    assert!(
        message(checkout(
            &store,
            &format!("{}#:../..", repo.url),
            false,
            None
        ))
        .contains("invalid path")
    );
    // A symlink climbing out is clamped to the checkout root.
    let (temp, root) = checkout(&store, &format!("{}#:climb", repo.url), false, None).unwrap();
    assert_eq!(root, temp.path());
    // An absolute symlink is re-rooted inside the checkout.
    for subdir in ["host", "missing"] {
        assert_eq!(
            message(checkout(
                &store,
                &format!("{}#:{subdir}", repo.url),
                false,
                None
            )),
            "missing Git subdirectory"
        );
    }
}

#[test]
fn git_commit_pin_must_match_the_fetched_commit() {
    let Some(repo) = repo() else { return };
    let (_dir, store) = store();
    let tagged = format!("{}#v1", repo.url);
    for pin in [
        repo.v1.clone(),
        repo.v1[..7].to_owned(),
        repo.v1.to_ascii_uppercase(),
    ] {
        assert!(
            checkout(&store, &tagged, false, Some(&pin)).is_ok(),
            "{pin}"
        );
    }
    for pin in [
        repo.v1[..6].to_owned(),
        repo.head.clone(),
        "zzzzzzzz".to_owned(),
        String::new(),
        format!("{}0", repo.v1),
    ] {
        assert_eq!(
            message(checkout(&store, &tagged, false, Some(&pin))),
            "Git commit checksum mismatch",
            "{pin:?}"
        );
    }
    let query = format!("{}?tag=v1&commit={}", repo.url, repo.head);
    assert_eq!(
        message(checkout(&store, &query, false, None)),
        "Git commit checksum mismatch"
    );
    let query = format!("{}?tag=v1&checksum={}", repo.url, &repo.v1[..12]);
    assert!(checkout(&store, &query, false, None).is_ok());
}

#[test]
fn local_context_must_be_an_existing_directory() {
    let (dir, store) = store();
    let mut inputs = Inputs::default();
    let file = write(dir.path(), "file", b"x");
    let cases = [
        (
            file.to_str().unwrap().to_owned(),
            "expected a build context directory",
        ),
        ("ftp://h/ctx".to_owned(), "unknown context protocol"),
        ("-".to_owned(), "missing stdin"),
    ];
    for (raw, expected) in cases {
        assert_eq!(
            message(inputs.directory(&store, &raw, false, false)),
            expected,
            "{raw}"
        );
    }
    let missing = dir.path().join("missing");
    assert!(
        message(inputs.directory(&store, missing.to_str().unwrap(), false, false))
            .starts_with("opening context")
    );
    let ctx = dir.path().join("ctx");
    fs::create_dir(&ctx).unwrap();
    assert_eq!(
        inputs
            .directory(&store, ctx.to_str().unwrap(), false, false)
            .unwrap(),
        ctx.canonicalize().unwrap()
    );
}

fn serve(body: Vec<u8>) -> Server {
    Server::start(move |_| Reply::ok(body.clone()))
}

fn context_tar() -> Vec<u8> {
    RawTar::build(|t| {
        t.file("Dockerfile", b"FROM scratch\n")
            .dir("app")
            .file("app/main", b"main");
    })
}

#[test]
fn http_tar_context_is_unpacked_with_its_catalog() {
    let (_dir, store) = store();
    let server = serve(context_tar());
    let mut inputs = Inputs::default();
    let root = inputs
        .directory(&store, &server.url("/ctx.tar"), false, false)
        .unwrap();
    assert_eq!(entries(&root), ["Dockerfile", "app"]);
    assert_eq!(fs::read(root.join("app/main")).unwrap(), b"main");
    assert!(inputs.metadata(&root.canonicalize().unwrap()).is_some());
    assert!(inputs.file.as_os_str().is_empty());
}

#[test]
fn http_plain_dockerfile_gets_an_empty_context() {
    let (_dir, store) = store();
    let server = serve(b"FROM scratch\nCOPY . /\n".to_vec());
    let mut inputs = Inputs::default();
    let root = inputs
        .directory(&store, &server.url("/Dockerfile"), false, false)
        .unwrap();
    assert_eq!(entries(&root), Vec::<String>::new());
    assert_eq!(fs::read(&inputs.file).unwrap(), b"FROM scratch\nCOPY . /\n");
    assert!(inputs.metadata(&root.canonicalize().unwrap()).is_none());
}

fn build(args: &[&str]) -> Build {
    let cli = Cli::try_parse_from(["flashbake", "build"].iter().chain(args)).unwrap();
    let Action::Build(build) = cli.command else {
        unreachable!()
    };
    *build
}

#[test]
fn prepare_picks_dockerfile_then_lowercase_dockerfile() {
    let (dir, store) = store();
    let ctx = dir.path().join("ctx");
    fs::create_dir(&ctx).unwrap();
    let raw = ctx.to_str().unwrap();
    assert!(message(Inputs::prepare(&store, &mut build(&[raw]))).starts_with("missing Dockerfile"));
    // Compare contents: on a case-insensitive file system both names
    // resolve to the same file.
    fs::write(ctx.join("dockerfile"), "lower").unwrap();
    let mut opts = build(&[raw]);
    let inputs = Inputs::prepare(&store, &mut opts).unwrap();
    assert_eq!(fs::read(&inputs.file).unwrap(), b"lower");
    assert_eq!(opts.context, ctx.canonicalize().unwrap());
    fs::write(ctx.join("Dockerfile"), "upper").unwrap();
    let inputs = Inputs::prepare(&store, &mut build(&[raw])).unwrap();
    assert_eq!(inputs.file.file_name().unwrap(), "Dockerfile");
    assert_eq!(fs::read(&inputs.file).unwrap(), b"upper");
}

#[test]
fn remote_context_dockerfile_path_stays_inside_the_context() {
    let (_dir, store) = store();
    let server = serve(context_tar());
    let url = server.url("/ctx.tar");
    let mut opts = build(&[&url, "-f", "app/main"]);
    let inputs = Inputs::prepare(&store, &mut opts).unwrap();
    assert_eq!(inputs.file, opts.context.join("app/main"));
    for file in ["../../../etc/passwd", "app/../../x"] {
        assert!(
            message(Inputs::prepare(&store, &mut build(&[&url, "-f", file])))
                .contains("invalid path"),
            "{file}"
        );
    }
}

#[test]
fn named_contexts_are_validated() {
    let (dir, store) = store();
    let ctx = dir.path().join("ctx");
    fs::create_dir(&ctx).unwrap();
    fs::write(ctx.join("Dockerfile"), "FROM scratch").unwrap();
    let raw = ctx.to_str().unwrap();
    let with = |contexts: &[&str]| {
        let mut args = vec![raw];
        for c in contexts {
            args.extend(["--build-context", c]);
        }
        Inputs::prepare(&store, &mut build(&args))
    };
    assert_eq!(
        message(with(&["noequals"])),
        "--build-context requires NAME=SOURCE"
    );
    for entry in ["=src", "name=", "a/b=src", "a:b=src", "stdin=-"] {
        assert_eq!(
            message(with(&[entry])),
            "invalid named build context",
            "{entry}"
        );
    }
    let dup = format!("Base={raw}");
    assert_eq!(
        message(with(&["base=docker-image://alpine", &dup])),
        "duplicate build context Base"
    );
    let inputs = with(&[
        "Base=docker-image://alpine:3",
        "lay=oci-layout:///srv/layout",
    ])
    .unwrap();
    assert!(matches!(
        inputs.named.get("base"),
        Some(NamedContext::Image(r)) if r == "alpine:3"
    ));
    assert!(matches!(
        inputs.named.get("lay"),
        Some(NamedContext::Layout(p)) if p == Path::new("/srv/layout")
    ));
}

#[test]
fn named_http_context_must_be_an_archive() {
    let (dir, store) = store();
    let ctx = dir.path().join("ctx");
    fs::create_dir(&ctx).unwrap();
    fs::write(ctx.join("Dockerfile"), "FROM scratch").unwrap();
    let server = serve(b"FROM scratch\n".to_vec());
    let entry = format!("x={}", server.url("/Dockerfile"));
    let mut opts = build(&[ctx.to_str().unwrap(), "--build-context", &entry]);
    assert_eq!(
        message(Inputs::prepare(&store, &mut opts)),
        "named HTTP contexts must be archives"
    );
}

#[test]
fn named_directory_context_becomes_a_single_layer_image() {
    let (dir, store) = store();
    let ctx = dir.path().join("ctx");
    let named = dir.path().join("named");
    fs::create_dir_all(&ctx).unwrap();
    fs::create_dir_all(&named).unwrap();
    fs::write(ctx.join("Dockerfile"), "FROM scratch").unwrap();
    fs::write(named.join("data"), "named data").unwrap();
    let entry = format!("Src={}", named.display());
    let mut opts = build(&[ctx.to_str().unwrap(), "--build-context", &entry]);
    let inputs = Inputs::prepare(&store, &mut opts).unwrap();
    let platform = Platform::host().unwrap();
    assert!(
        inputs
            .named(&store, "other", &platform, &opts)
            .unwrap()
            .is_none()
    );
    let image = inputs
        .named(&store, "SRC", &platform, &opts)
        .unwrap()
        .unwrap();
    assert_eq!(image.layers.len(), 1);
    let blob = store.read(&image.layers[0]).unwrap();
    let mut archive = tar::Archive::new(crate::archive::decoded(&blob[..]).unwrap());
    let mut files = BTreeMap::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().into_owned();
        let mut data = String::new();
        entry.read_to_string(&mut data).unwrap();
        files.insert(path, data);
    }
    assert_eq!(
        files.get(Path::new("data")).map(String::as_str),
        Some("named data")
    );
}
