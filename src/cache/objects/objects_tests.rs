//! Remote cache object stores receive CI credentials. Signed S3 URLs must
//! carry the signature in the query only, GitHub tokens must reach the cache
//! API only, and neither may appear in errors or reach a redirect target.
use super::*;
use crate::sources::http_fixture::{Reply, Request, Server};
use std::{
    io::Write,
    os::unix::fs::{MetadataExt, symlink},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

const SECRET: &str = "wJalrXUtnFEMI-K7MDENG-secret";
const TOKEN: &str = "ghs_runtime_token";
const API: &str = "/twirp/github.actions.results.api.v1.CacheService/";

fn options(pairs: &[(&str, &str)]) -> Options {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn error(kind: &str, opts: &mut Options, export: bool) -> String {
    match Objects::new(kind, opts, export) {
        Ok(_) => panic!("{kind} accepted {opts:?}"),
        Err(e) => format!("{e:#}"),
    }
}

/// Every S3 option is explicit, so no AWS_* variable of the machine is read.
/// An empty session token means "none" without an environment fallback.
fn s3_options(endpoint: &str, extra: &[(&str, &str)]) -> Options {
    let mut opts = options(&[
        ("bucket", "bkt"),
        ("endpoint_url", endpoint),
        ("region", "eu-test-1"),
        ("use_path_style", "true"),
        ("access_key_id", "AKIDTEST"),
        ("secret_access_key", SECRET),
        ("session_token", ""),
    ]);
    for (k, v) in extra {
        opts.insert(k.to_string(), v.to_string());
    }
    opts
}

fn s3(server: &Server, extra: &[(&str, &str)]) -> Objects {
    let mut opts = s3_options(&server.url(""), extra);
    let objects = Objects::new("s3", &mut opts, true).unwrap();
    assert!(opts.is_empty(), "unconsumed options {opts:?}");
    objects
}

fn gha(server: &Server) -> Objects {
    // A trailing slash must not produce `//twirp`.
    let mut opts = options(&[("url", &server.url("/")), ("token", TOKEN), ("scope", "s")]);
    let objects = Objects::new("gha", &mut opts, true).unwrap();
    assert!(opts.is_empty(), "unconsumed options {opts:?}");
    objects
}

fn service(objects: &Objects) -> &Service {
    match objects {
        Objects::Remote(_, svc) => svc,
        Objects::Local(_) => panic!("expected a remote store"),
    }
}

fn read(objects: &Objects, path: &str) -> Option<Vec<u8>> {
    objects.get(path).unwrap().map(|mut r| {
        let mut data = Vec::new();
        r.read_to_end(&mut data).unwrap();
        data
    })
}

fn temp_file(data: &[u8]) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(data).unwrap();
    file.flush().unwrap();
    file
}

fn version() -> String {
    store::hash("flashbake-oci-v1")
}

fn assert_presigned(request: &Request) {
    assert_eq!(request.header("authorization"), None, "{}", request.raw());
    assert_eq!(
        request.param("X-Amz-Algorithm").as_deref(),
        Some("AWS4-HMAC-SHA256")
    );
    let credential = request.param("X-Amz-Credential").unwrap();
    assert!(credential.starts_with("AKIDTEST/"), "{credential}");
    assert!(
        credential.ends_with("/eu-test-1/s3/aws4_request"),
        "{credential}"
    );
    assert_eq!(request.param("X-Amz-Expires").as_deref(), Some("3600"));
    let signature = request.param("X-Amz-Signature").unwrap();
    assert!(
        signature.len() == 64 && signature.bytes().all(|b| b.is_ascii_hexdigit()),
        "{signature}"
    );
    assert!(!request.raw().contains(SECRET), "{}", request.raw());
}

fn assert_no_signed_url(message: &str) {
    for leak in [
        "X-Amz-Signature",
        "X-Amz-Credential",
        "AKIDTEST",
        SECRET,
        "sig=",
    ] {
        assert!(!message.contains(leak), "{leak} in {message}");
    }
}

#[test]
fn cache_prefixes_must_stay_relative() {
    for ok in ["", "blobs/", "team/cache/", "..a/", "a..b", "v1.2/"] {
        assert!(relative(ok).is_ok(), "{ok:?}");
    }
    for bad in ["/abs", "..", "../x", "a/../b", "x/..", ".", "./x", "a/./b"] {
        assert_eq!(
            relative(bad).unwrap_err().to_string(),
            "invalid cache object prefix",
            "{bad:?}"
        );
    }
    for key in ["name", "prefix", "blobs_prefix", "manifests_prefix"] {
        let mut opts = s3_options("http://127.0.0.1:9", &[(key, "../other/")]);
        assert_eq!(
            error("s3", &mut opts, true),
            "invalid cache object prefix",
            "{key}"
        );
    }
}

#[test]
fn local_cache_uses_src_on_import_and_dest_on_export() {
    let both = || options(&[("src", "/in"), ("dest", "/out")]);
    let mut opts = both();
    let Objects::Local(path) = Objects::new("local", &mut opts, false).unwrap() else {
        panic!()
    };
    assert_eq!(path, Path::new("/in"));
    // The unused field stays behind so the caller reports it.
    assert_eq!(opts, options(&[("dest", "/out")]));

    let mut opts = both();
    let Objects::Local(path) = Objects::new("local", &mut opts, true).unwrap() else {
        panic!()
    };
    assert_eq!(path, Path::new("/out"));
    assert_eq!(opts, options(&[("src", "/in")]));

    assert_eq!(
        error("local", &mut options(&[("dest", "/out")]), false),
        "local cache requires src"
    );
    assert_eq!(
        error("local", &mut options(&[("dest", "")]), true),
        "local cache requires dest"
    );
}

#[test]
fn unknown_object_store_is_rejected() {
    assert_eq!(
        error("ftp", &mut Options::new(), true),
        "unsupported object store ftp"
    );
}

#[test]
fn s3_options_are_validated() {
    let endpoint = "http://127.0.0.1:9";
    let mut opts = s3_options(endpoint, &[]);
    opts.remove("bucket");
    assert_eq!(error("s3", &mut opts, true), "S3 cache requires bucket");
    let mut opts = s3_options(endpoint, &[("bucket", "")]);
    assert_eq!(error("s3", &mut opts, true), "S3 cache requires bucket");
    for (key, value) in [
        ("use_path_style", "yes"),
        ("force_path_style", "1"),
        ("timeout", "soon"),
        ("endpoint_url", "not a url"),
    ] {
        let mut opts = s3_options(endpoint, &[(key, value)]);
        if key == "force_path_style" {
            opts.remove("use_path_style");
        }
        assert!(
            Objects::new("s3", &mut opts, true).is_err(),
            "{key}={value}"
        );
    }
}

#[test]
fn gha_requires_cache_service_v2() {
    let mut opts = options(&[("version", "1"), ("url", "https://c.test"), ("token", "t")]);
    assert_eq!(
        error("gha", &mut opts, true),
        "GitHub Actions requires cache service v2"
    );
    let mut opts = options(&[("version", "2"), ("url", "https://c.test"), ("token", "t")]);
    assert!(Objects::new("gha", &mut opts, true).is_ok());
}

#[test]
fn gha_refuses_to_send_its_token_over_plain_http_to_remote_hosts() {
    for url in [
        "http://cache.example.com",
        "http://127.0.0.1.evil.test",
        "http://localhost.evil.test",
    ] {
        let mut opts = options(&[("url", url), ("token", "t")]);
        assert_eq!(
            error("gha", &mut opts, true),
            "GitHub cache requires HTTPS",
            "{url}"
        );
    }
    for url in [
        "https://results.example.com/",
        "http://localhost:8080",
        "http://127.0.0.1:1",
        "http://[::1]:1",
    ] {
        let mut opts = options(&[("url", url), ("token", "t")]);
        assert!(Objects::new("gha", &mut opts, true).is_ok(), "{url}");
    }
}

#[test]
fn gha_prefers_url_v2_and_defaults_the_scope() {
    let mut opts = options(&[
        ("url", "https://old.test"),
        ("url_v2", "https://new.test"),
        ("token", "t"),
    ]);
    let objects = Objects::new("gha", &mut opts, true).unwrap();
    let Service::Actions { base, token, scope } = service(&objects) else {
        panic!()
    };
    assert_eq!(
        (base.as_str(), token.as_str(), scope.as_str()),
        ("https://new.test", "t", "flashbake")
    );
    // The losing alias stays behind and the caller reports it.
    assert_eq!(opts, options(&[("url", "https://old.test")]));
}

#[test]
fn s3_keys_share_blobs_and_separate_manifests_by_name() {
    let default = Objects::new("s3", &mut s3_options("http://127.0.0.1:9", &[]), true).unwrap();
    let svc = service(&default);
    assert_eq!(svc.key("blobs/sha256/abc"), "blobs/sha256/abc");
    assert_eq!(svc.key("index.json"), "manifests/flashbake/index.json");

    let custom = Objects::new(
        "s3",
        &mut s3_options(
            "http://127.0.0.1:9",
            &[
                ("prefix", "team/"),
                ("name", "app"),
                ("blobs_prefix", "cas/"),
                ("manifests_prefix", "refs/"),
            ],
        ),
        true,
    )
    .unwrap();
    let svc = service(&custom);
    assert_eq!(svc.key("blobs/sha256/abc"), "team/cas/sha256/abc");
    assert_eq!(svc.key("index.json"), "team/refs/app/index.json");
    assert_eq!(svc.key("oci-layout"), "team/refs/app/oci-layout");
    // Only sha256 blobs are content-addressed and shared between names.
    assert_eq!(
        svc.key("blobs/sha512/abc"),
        "team/refs/app/blobs/sha512/abc"
    );
}

#[test]
fn gha_keys_hash_scope_and_path() {
    let objects = |scope: &str| {
        let mut opts = options(&[("url", "https://c.test"), ("token", "t"), ("scope", scope)]);
        Objects::new("gha", &mut opts, true).unwrap()
    };
    let (a, b) = (objects("a"), objects("b"));
    assert_eq!(
        service(&a).key("index.json"),
        format!(
            "flashbake-{}-{}",
            store::hash("a"),
            store::hash("index.json")
        )
    );
    assert_ne!(service(&a).key("index.json"), service(&b).key("index.json"));
    assert_ne!(service(&a).key("index.json"), service(&a).key("oci-layout"));
}

#[test]
fn local_get_reads_files_and_reports_missing_ones_as_none() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("blobs/sha256")).unwrap();
    fs::write(dir.path().join("blobs/sha256/abc"), "blob").unwrap();
    let objects = Objects::Local(dir.path().to_owned());
    assert_eq!(read(&objects, "blobs/sha256/abc").unwrap(), b"blob");
    assert!(read(&objects, "blobs/sha256/missing").is_none());
    assert!(read(&objects, "index.json").is_none());
}

#[test]
fn local_get_refuses_symlinks_and_paths_outside_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("root");
    fs::create_dir_all(root.join("blobs")).unwrap();
    fs::write(base.join("secret"), "secret").unwrap();
    fs::create_dir(base.join("outside")).unwrap();
    fs::write(base.join("outside/abc"), "secret").unwrap();
    symlink(base.join("secret"), root.join("index.json")).unwrap();
    symlink(base.join("outside"), root.join("blobs/sha256")).unwrap();
    let objects = Objects::Local(root.clone());
    for path in [
        "index.json",
        "blobs/sha256/abc",
        "../secret",
        "blobs/../../secret",
        "/etc/hosts",
    ] {
        assert!(objects.get(path).is_err(), "{path}");
    }
}

#[test]
fn local_put_copies_the_file_instead_of_linking_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("cache");
    let src = dir.path().join("src");
    fs::write(&src, "v1").unwrap();
    let objects = Objects::Local(root.clone());
    objects.put("blobs/sha256/abc", &src).unwrap();
    let dest = root.join("blobs/sha256/abc");
    assert_eq!(fs::read(&dest).unwrap(), b"v1");
    assert_ne!(
        fs::metadata(&src).unwrap().ino(),
        fs::metadata(&dest).unwrap().ino()
    );
    fs::write(&src, "changed").unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"v1");
    // A later put replaces the object.
    objects.put("blobs/sha256/abc", &src).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"changed");
}

#[test]
fn local_put_refuses_paths_that_leave_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("cache");
    let outside = base.join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, root.join("blobs")).unwrap();
    let src = base.join("src");
    fs::write(&src, "data").unwrap();
    let objects = Objects::Local(root.clone());
    for path in ["../escape", "blobs/sha256/abc", "/tmp/abs"] {
        assert!(objects.put(path, &src).is_err(), "{path}");
    }
    assert!(!base.join("escape").exists());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn local_metadata_creates_the_root_and_replaces_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("new/cache");
    let objects = Objects::Local(root.clone());
    objects.metadata("index.json", b"first").unwrap();
    objects.metadata("index.json", b"second").unwrap();
    assert_eq!(fs::read(root.join("index.json")).unwrap(), b"second");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1, "temporary left");
}

#[test]
fn s3_get_uses_a_presigned_url_and_no_credentials_header() {
    let server = Server::start(|_| Reply::ok("payload"));
    let objects = s3(&server, &[]);
    assert_eq!(read(&objects, "blobs/sha256/abc").unwrap(), b"payload");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path(), "/bkt/blobs/sha256/abc");
    assert_eq!(requests[0].param("X-Amz-Security-Token"), None);
    assert_presigned(&requests[0]);
}

#[test]
fn s3_session_token_travels_in_the_signed_query() {
    let server = Server::start(|_| Reply::ok("x"));
    let objects = s3(&server, &[("session_token", "SESSION123")]);
    read(&objects, "index.json").unwrap();
    let request = &server.requests()[0];
    assert_eq!(request.path(), "/bkt/manifests/flashbake/index.json");
    assert_eq!(
        request.param("X-Amz-Security-Token").as_deref(),
        Some("SESSION123")
    );
    assert_presigned(request);
}

#[test]
fn s3_get_maps_404_to_none_and_other_statuses_to_errors() {
    let server = Server::start(|r| match r.path() {
        "/bkt/manifests/flashbake/missing" => Reply::status(404),
        "/bkt/manifests/flashbake/denied" => Reply::status(403),
        _ => Reply::status(500),
    });
    let objects = s3(&server, &[]);
    assert!(read(&objects, "missing").is_none());
    for (path, status) in [
        ("denied", "403 Forbidden"),
        ("x", "500 Internal Server Error"),
    ] {
        let message = format!("{:#}", objects.get(path).err().unwrap());
        assert_eq!(message, format!("cache service returned {status}"));
    }
}

#[test]
fn s3_redirects_are_not_followed() {
    let location = Arc::new(std::sync::OnceLock::<String>::new());
    let target = location.clone();
    let server = Server::start(move |r| {
        if r.path() == "/elsewhere" {
            Reply::ok("redirected")
        } else {
            Reply::status(307).header("location", target.get().unwrap())
        }
    });
    location.set(server.url("/elsewhere")).unwrap();
    let objects = s3(&server, &[]);
    let message = format!("{:#}", objects.get("index.json").err().unwrap());
    assert_eq!(message, "cache service returned 307 Temporary Redirect");
    assert_eq!(server.count(), 1);
}

#[test]
fn s3_transport_errors_do_not_reveal_the_signed_url() {
    let server = Server::start(|_| Reply::hang_up());
    let objects = s3(&server, &[("session_token", "SESSION123")]);
    let message = format!("{:#}", objects.get("index.json").err().unwrap());
    assert_no_signed_url(&message);
    assert!(!message.contains("SESSION123"), "{message}");
    assert!(!message.contains("/bkt/"), "{message}");
}

#[test]
fn s3_put_skips_a_blob_already_stored_with_the_same_size() {
    let server = Server::start(|r| match r.method.as_str() {
        "HEAD" => Reply::status(200).header("content-length", "4"),
        _ => Reply::status(500),
    });
    let objects = s3(&server, &[]);
    let file = temp_file(b"blob");
    objects.put("blobs/sha256/abc", file.path()).unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "HEAD");
    assert_eq!(requests[0].path(), "/bkt/blobs/sha256/abc");
    assert_presigned(&requests[0]);
}

#[test]
fn s3_put_uploads_a_blob_that_is_missing_or_truncated() {
    for head in [
        Reply::status(404),
        Reply::status(200).header("content-length", "3"),
    ] {
        let head = std::sync::Mutex::new(Some(head));
        let server = Server::start(move |r| match r.method.as_str() {
            "HEAD" => head.lock().unwrap().take().unwrap(),
            "PUT" => Reply::status(200),
            _ => Reply::status(500),
        });
        let objects = s3(&server, &[]);
        let file = temp_file(b"blob");
        objects.put("blobs/sha256/abc", file.path()).unwrap();
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, "PUT");
        assert_eq!(requests[1].path(), "/bkt/blobs/sha256/abc");
        assert_eq!(requests[1].body, b"blob");
        assert_presigned(&requests[1]);
    }
}

#[test]
fn s3_index_is_overwritten_without_a_size_probe() {
    let server = Server::start(|_| Reply::status(200));
    let objects = s3(&server, &[("prefix", "p/"), ("name", "app")]);
    objects.metadata("index.json", b"{\"v\":2}").unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "PUT");
    assert_eq!(requests[0].path(), "/bkt/p/manifests/app/index.json");
    assert_eq!(requests[0].body, b"{\"v\":2}");
    assert_presigned(&requests[0]);
}

#[test]
fn s3_rejected_upload_is_an_error() {
    let server = Server::start(|r| match r.method.as_str() {
        "HEAD" => Reply::status(404),
        _ => Reply::status(403),
    });
    let objects = s3(&server, &[]);
    let file = temp_file(b"blob");
    let message = format!(
        "{:#}",
        objects.put("blobs/sha256/abc", file.path()).unwrap_err()
    );
    assert_eq!(message, "cache service returned 403 Forbidden");
}

#[test]
fn gha_get_downloads_the_signed_url_without_the_token() {
    let blob = Arc::new(std::sync::OnceLock::<String>::new());
    let url = blob.clone();
    let server = Server::start(move |r| match r.path() {
        p if p == format!("{API}GetCacheEntryDownloadURL") => {
            Reply::json(json!({"ok": true, "signed_download_url": url.get().unwrap()}))
        }
        "/blob" => Reply::ok("cached"),
        _ => Reply::status(500),
    });
    blob.set(server.url("/blob?sig=abc")).unwrap();
    let objects = gha(&server);
    let key = service(&objects).key("index.json");
    assert_eq!(read(&objects, "index.json").unwrap(), b"cached");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let api = &requests[0];
    assert_eq!(api.method, "POST");
    assert_eq!(api.target, format!("{API}GetCacheEntryDownloadURL"));
    assert_eq!(
        api.header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    assert_eq!(api.header("content-type"), Some("application/json"));
    assert_eq!(
        api.json(),
        json!({"key": key, "restore_keys": [key], "version": version()})
    );
    let download = &requests[1];
    assert_eq!(
        (download.method.as_str(), download.target.as_str()),
        ("GET", "/blob?sig=abc")
    );
    assert_eq!(download.header("authorization"), None);
    assert!(!download.raw().contains(TOKEN));
}

#[test]
fn gha_get_reports_missing_entries_as_none() {
    let missing = Server::start(|_| Reply::json(json!({"ok": false})));
    assert!(read(&gha(&missing), "index.json").is_none());
    assert_eq!(missing.count(), 1);

    let url = Arc::new(std::sync::OnceLock::<String>::new());
    let u = url.clone();
    let gone = Server::start(move |r| {
        if r.method == "POST" {
            Reply::json(json!({"ok": true, "signed_download_url": u.get().unwrap()}))
        } else {
            Reply::status(404)
        }
    });
    url.set(gone.url("/expired")).unwrap();
    assert!(read(&gha(&gone), "index.json").is_none());
}

#[test]
fn gha_api_errors_and_malformed_answers_fail() {
    let denied = Server::start(|_| Reply::status(401));
    assert_eq!(
        format!("{:#}", gha(&denied).get("index.json").err().unwrap()),
        "cache service returned 401 Unauthorized"
    );
    let no_url = Server::start(|_| Reply::json(json!({"ok": true})));
    assert_eq!(
        format!("{:#}", gha(&no_url).get("index.json").err().unwrap()),
        "missing GitHub cache URL"
    );
    let garbage = Server::start(|_| Reply::ok("<html>"));
    assert!(gha(&garbage).get("index.json").is_err());
}

#[test]
fn gha_put_skips_a_blob_that_already_exists() {
    let server = Server::start(|r| {
        if r.path().ends_with("GetCacheEntryDownloadURL") {
            Reply::json(json!({"ok": true, "signed_download_url": "http://127.0.0.1:9/x"}))
        } else {
            Reply::status(500)
        }
    });
    let file = temp_file(b"blob");
    gha(&server).put("blobs/sha256/abc", file.path()).unwrap();
    assert_eq!(server.count(), 1);
}

/// A cache service that has no entries, reserves every key, and accepts
/// uploads at `/upload?sig=abc`.
fn reserving_server(finalized: bool) -> Server {
    let url = Arc::new(std::sync::OnceLock::<String>::new());
    let u = url.clone();
    let server = Server::start(move |r| match r.path().trim_start_matches(API) {
        "GetCacheEntryDownloadURL" => Reply::json(json!({"ok": false})),
        "CreateCacheEntry" => {
            Reply::json(json!({"ok": true, "signed_upload_url": u.get().unwrap()}))
        }
        "FinalizeCacheEntryUpload" => Reply::json(json!({"ok": finalized})),
        "/upload" => Reply::status(201),
        _ => Reply::status(500),
    });
    url.set(server.url("/upload?sig=abc")).unwrap();
    server
}

#[test]
fn gha_put_reserves_uploads_and_finalizes_a_new_blob() {
    let server = reserving_server(true);
    let objects = gha(&server);
    let key = service(&objects).key("blobs/sha256/abc");
    let file = temp_file(b"blob data");
    objects.put("blobs/sha256/abc", file.path()).unwrap();
    let requests = server.requests();
    let targets: Vec<_> = requests
        .iter()
        .map(|r| format!("{} {}", r.method, r.target.trim_start_matches(API)))
        .collect();
    assert_eq!(
        targets,
        [
            "POST GetCacheEntryDownloadURL",
            "POST CreateCacheEntry",
            "PUT /upload?sig=abc",
            "POST FinalizeCacheEntryUpload"
        ]
    );
    assert_eq!(
        requests[1].json(),
        json!({"key": key, "version": version()})
    );
    let upload = &requests[2];
    assert_eq!(upload.header("x-ms-blob-type"), Some("BlockBlob"));
    assert_eq!(upload.header("x-ms-version"), Some("2023-11-03"));
    assert_eq!(upload.header("authorization"), None);
    assert_eq!(upload.body, b"blob data");
    assert_eq!(
        requests[3].json(),
        json!({"key": key, "version": version(), "size_bytes": 9})
    );
    for api in [&requests[0], &requests[1], &requests[3]] {
        assert_eq!(
            api.header("authorization"),
            Some(format!("Bearer {TOKEN}").as_str())
        );
    }
}

#[test]
fn gha_failed_finalization_is_an_error() {
    let server = reserving_server(false);
    let file = temp_file(b"blob");
    let message = format!(
        "{:#}",
        gha(&server)
            .put("blobs/sha256/abc", file.path())
            .unwrap_err()
    );
    assert_eq!(message, "GitHub cache publication failed");
}

#[test]
fn gha_index_upload_creates_a_new_generation_without_a_lookup() {
    let server = reserving_server(true);
    let objects = gha(&server);
    let base = service(&objects).key("index.json");
    objects.metadata("index.json", b"{}").unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(requests[0].path().ends_with("CreateCacheEntry"));
    let key = requests[0].json()["key"].as_str().unwrap().to_owned();
    let generation = key.strip_prefix(&format!("{base}-")).unwrap();
    assert!(
        !generation.is_empty() && generation.bytes().all(|b| b.is_ascii_digit()),
        "{key}"
    );
    assert_eq!(requests[1].body, b"{}");
    assert_eq!(requests[2].json()["key"], key);
}

#[test]
fn gha_lost_reservation_race_keeps_the_concurrent_upload() {
    let lookups = Arc::new(AtomicUsize::new(0));
    let seen = lookups.clone();
    let server = Server::start(move |r| match r.path().trim_start_matches(API) {
        // Missing before the reservation, present after another job won it.
        "GetCacheEntryDownloadURL" => {
            let found = seen.fetch_add(1, Ordering::SeqCst) > 0;
            Reply::json(json!({"ok": found, "signed_download_url": "http://127.0.0.1:9/x"}))
        }
        "CreateCacheEntry" => Reply::json(json!({"ok": false})),
        _ => Reply::status(500),
    });
    let file = temp_file(b"blob");
    gha(&server).put("blobs/sha256/abc", file.path()).unwrap();
    assert_eq!(lookups.load(Ordering::SeqCst), 2);
    assert_eq!(server.count(), 3);
}

#[test]
fn gha_unreserved_entry_without_a_winner_is_an_error() {
    let server = Server::start(|_| Reply::json(json!({"ok": false})));
    let file = temp_file(b"blob");
    let message = format!(
        "{:#}",
        gha(&server)
            .put("blobs/sha256/abc", file.path())
            .unwrap_err()
    );
    assert_eq!(message, "GitHub cache entry could not be reserved");
}

fn upload(data: &[u8]) -> Vec<Request> {
    let server = Server::start(|_| Reply::status(201));
    let file = temp_file(data);
    let url: Url = server.url("/upload?sig=abc").parse().unwrap();
    upload_blocks(
        &Client::new(),
        url,
        File::open(file.path()).unwrap(),
        data.len() as u64,
    )
    .unwrap();
    server.requests()
}

#[test]
fn uploads_up_to_one_block_are_sent_whole() {
    const BLOCK: usize = 8 * 1024 * 1024;
    let data: Vec<u8> = (0..BLOCK).map(|i| (i % 251) as u8).collect();
    let requests = upload(&data);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, "/upload?sig=abc");
    assert_eq!(requests[0].header("x-ms-blob-type"), Some("BlockBlob"));
    assert!(requests[0].body == data);
}

#[test]
fn larger_uploads_are_split_into_ordered_blocks_and_committed() {
    const BLOCK: usize = 8 * 1024 * 1024;
    let data: Vec<u8> = (0..BLOCK + 3).map(|i| (i % 251) as u8).collect();
    let mut requests = upload(&data);
    assert_eq!(requests.len(), 3);
    let ids = ["AAAAAAAAAAA=", "AAAAAAAAAAE="];
    for (request, id) in requests.iter().zip(ids) {
        assert_eq!(request.method, "PUT");
        assert_eq!(request.param("sig").as_deref(), Some("abc"));
        assert_eq!(request.param("comp").as_deref(), Some("block"));
        assert_eq!(request.param("blockid").as_deref(), Some(id));
        assert_eq!(request.header("x-ms-version"), Some("2023-11-03"));
        assert_eq!(request.header("x-ms-blob-type"), None);
    }
    assert!(requests[0].body == data[..BLOCK]);
    assert!(requests[1].body == data[BLOCK..]);
    let commit = requests.pop().unwrap();
    assert_eq!(commit.param("comp").as_deref(), Some("blocklist"));
    assert_eq!(commit.param("sig").as_deref(), Some("abc"));
    assert_eq!(commit.header("content-type"), Some("application/xml"));
    assert_eq!(
        String::from_utf8(commit.body).unwrap(),
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>\
         <Latest>AAAAAAAAAAA=</Latest><Latest>AAAAAAAAAAE=</Latest></BlockList>"
    );
}

#[test]
fn a_failed_block_aborts_the_upload_before_commit() {
    const BLOCK: usize = 8 * 1024 * 1024;
    let server = Server::start(|r| {
        if r.param("blockid").as_deref() == Some("AAAAAAAAAAE=") {
            Reply::status(500)
        } else {
            Reply::status(201)
        }
    });
    let data = vec![7u8; BLOCK * 2 + 1];
    let file = temp_file(&data);
    let url: Url = server.url("/upload").parse().unwrap();
    let message = format!(
        "{:#}",
        upload_blocks(
            &Client::new(),
            url,
            File::open(file.path()).unwrap(),
            data.len() as u64
        )
        .unwrap_err()
    );
    assert_eq!(message, "cache service returned 500 Internal Server Error");
    assert_eq!(server.count(), 2, "no further block and no commit");
}
