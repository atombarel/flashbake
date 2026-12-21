//! The Docker engine transport: API negotiation, image lookup, base image
//! export and `--load` import, over a fake Engine API socket or a fake
//! Docker CLI script. No real daemon or Docker binary is involved.
use super::*;
use crate::{
    docker::fake_daemon::{Conn, Daemon, chunked, json, not_found, ping, reply},
    platform::Platform,
    store::hash,
    testing::RawTar,
};
use std::{os::unix::fs::PermissionsExt, path::Path};
use tempfile::TempDir;

const PREFIX: &str = "/v1.48/images";

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

/// A `docker save` archive with one layer.
struct Saved {
    tar: Vec<u8>,
    config: String,
    layer: String,
}

fn docker_save(arch: &str) -> Saved {
    let layer = RawTar::build(|t| {
        t.file("hello", b"world");
    });
    let config = format!(
        r#"{{"architecture":"{arch}","os":"linux","rootfs":{{"type":"layers","diff_ids":["sha256:{}"]}}}}"#,
        hash(&layer)
    );
    let manifest = r#"[{"Config":"config.json","RepoTags":["app:1"],"Layers":["layer.tar"]}]"#;
    let tar = RawTar::build(|t| {
        t.file("config.json", config.as_bytes())
            .file("layer.tar", &layer)
            .file("manifest.json", manifest.as_bytes());
    });
    Saved {
        tar,
        config: format!("sha256:{}", hash(&config)),
        layer: format!("sha256:{}", hash(&layer)),
    }
}

struct Fixture {
    dir: TempDir,
    store: Store,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::locked_in(&dir.path().join("store"), false).unwrap();
        Self { dir, store }
    }

    /// The saved image, imported into the store under these names.
    fn group(&self, names: &[&str]) -> Named {
        let mut groups = self
            .store
            .import(&docker_save("amd64").tar[..], None)
            .unwrap();
        assert_eq!(groups.len(), 1);
        let mut group = groups.pop().unwrap();
        group.names = strings(names);
        group
    }

    /// The exact bytes `--load` must send for this group.
    fn archive(&self, group: &Named, omit: usize) -> Vec<u8> {
        let archive = crate::output::Archive::docker_load(group, omit).unwrap();
        let mut bytes = Vec::new();
        archive.write(&self.store, &mut bytes).unwrap();
        assert_eq!(bytes.len() as u64, archive.len());
        bytes
    }
}

fn amd64() -> Platform {
    "linux/amd64".parse().unwrap()
}

fn engine(daemon: &Daemon) -> Engine {
    Engine::Socket(socket::Client::new(daemon.socket()), PREFIX.into())
}

fn message<T>(result: Result<T>) -> String {
    match result {
        Ok(_) => panic!("unexpected success"),
        Err(e) => format!("{e:#}"),
    }
}

fn load_reply(lines: &str) -> Vec<u8> {
    chunked("200 OK", lines.as_bytes(), 7)
}

// Engine::socket

#[test]
fn ping_selects_the_api_prefix_capped_at_1_57() {
    for (version, prefix) in [
        ("1.48", "/v1.48/images"),
        ("1.53", "/v1.53/images"),
        ("1.57", "/v1.57/images"),
        ("1.99", "/v1.57/images"),
    ] {
        let daemon = Daemon::start(vec![Conn::keep(vec![ping(Some(version))])]);
        match Engine::socket(daemon.socket()).unwrap() {
            Engine::Socket(_, p) => assert_eq!(p, prefix, "{version}"),
            Engine::Cli(_) => panic!("socket engine expected"),
        }
        assert_eq!(daemon.finish_lines(), [["HEAD /_ping HTTP/1.1"]]);
    }
}

#[test]
fn ping_refuses_daemons_it_cannot_drive() {
    let cases = [
        (ping(None), "missing Docker API version"),
        (
            ping(Some("1.47")),
            "Docker API too old for platform selection",
        ),
        (
            ping(Some("1.9")),
            "Docker API too old for platform selection",
        ),
        (ping(Some("2.0")), "unsupported API version"),
        (ping(Some("v1.48")), "unsupported API version"),
        (ping(Some("1.")), "cannot parse integer from empty string"),
        (ping(Some("1.48.1")), "invalid digit found in string"),
        (
            reply("500 Internal Server Error", &["Api-Version: 1.48"], b""),
            "Docker ping failed",
        ),
        (
            reply("204 No Content", &["Api-Version: 1.48"], b""),
            "Docker ping failed",
        ),
    ];
    for (answer, expected) in cases {
        let daemon = Daemon::start(vec![Conn::close(vec![answer])]);
        assert_eq!(message(Engine::socket(daemon.socket())), expected);
        daemon.finish();
    }
    let missing = tempfile::tempdir().unwrap();
    let path = missing.path().join("docker.sock");
    assert!(Engine::socket(path.to_str().unwrap()).is_err());
}

// Engine::inspect

#[test]
fn inspect_returns_the_image_id_or_none_for_an_unknown_image() {
    let daemon = Daemon::start(vec![Conn::keep(vec![
        json(r#"{"Id":"sha256:abc","RepoTags":["app:1"]}"#),
        not_found(),
    ])]);
    let engine = engine(&daemon);
    assert_eq!(
        engine.inspect("app:1").unwrap().as_deref(),
        Some("sha256:abc")
    );
    assert_eq!(engine.inspect("sha256:def").unwrap(), None);
    drop(engine);
    assert_eq!(
        daemon.finish_lines(),
        [[
            "GET /v1.48/images/app:1/json HTTP/1.1",
            "GET /v1.48/images/sha256:def/json HTTP/1.1"
        ]]
    );
}

#[test]
fn inspect_fails_on_daemon_errors_and_malformed_answers() {
    let daemon = Daemon::start(vec![Conn::keep(vec![
        reply("500 Internal Server Error", &[], b"{}"),
        json("{}"),
        json(r#"{"Id":7}"#),
        json("not json"),
    ])]);
    let engine = engine(&daemon);
    assert_eq!(message(engine.inspect("a")), "Docker API returned HTTP 500");
    assert_eq!(message(engine.inspect("a")), "missing Docker image ID");
    assert_eq!(message(engine.inspect("a")), "missing Docker image ID");
    assert!(message(engine.inspect("a")).contains("expected ident"));
    drop(engine);
    assert_eq!(daemon.finish()[0].len(), 4);
}

#[test]
fn inspect_refuses_names_that_would_alter_the_request() {
    let daemon = Daemon::start(vec![]);
    let engine = engine(&daemon);
    for name in ["app 1", "app\r\nX-Registry-Auth: e30=", "app\n"] {
        assert_eq!(message(engine.inspect(name)), "invalid Docker API path");
    }
    drop(engine);
    assert!(daemon.finish().is_empty(), "no connection was opened");
}

// Engine::base

#[test]
fn base_exports_the_requested_platform_from_the_daemon() {
    let fixture = Fixture::new();
    let saved = docker_save("amd64");
    let daemon = Daemon::start(vec![Conn::keep(vec![chunked("200 OK", &saved.tar, 1000)])]);
    let engine = engine(&daemon);
    let image = engine
        .base(&fixture.store, "app:1", &amd64(), None)
        .unwrap()
        .unwrap();
    assert_eq!(image.config.digest, saved.config);
    let layers: Vec<_> = image.layers.iter().map(|d| d.digest.as_str()).collect();
    assert_eq!(layers, [saved.layer.as_str()]);
    drop(engine);
    // The platform travels as percent-encoded JSON.
    assert_eq!(
        daemon.finish_lines(),
        [[
            "GET /v1.48/images/app:1/get?platform=%7B%22os%22%3A%22linux%22%2C%22architecture%22%3A%22amd64%22%7D HTTP/1.1"
        ]]
    );
}

#[test]
fn base_encodes_the_platform_variant() {
    let fixture = Fixture::new();
    let daemon = Daemon::start(vec![Conn::keep(vec![not_found()])]);
    let engine = engine(&daemon);
    let platform: Platform = "linux/arm/v7".parse().unwrap();
    assert!(
        engine
            .base(&fixture.store, "app:1", &platform, None)
            .unwrap()
            .is_none()
    );
    drop(engine);
    let line = &daemon.finish_lines()[0][0];
    let query = line
        .strip_prefix("GET /v1.48/images/app:1/get?platform=")
        .and_then(|s| s.strip_suffix(" HTTP/1.1"))
        .unwrap();
    let decoded = percent_encoding::percent_decode_str(query)
        .decode_utf8()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&decoded).unwrap(),
        serde_json::json!({"os":"linux","architecture":"arm","variant":"v7"})
    );
}

#[test]
fn base_is_none_when_the_daemon_lacks_the_image() {
    let fixture = Fixture::new();
    let daemon = Daemon::start(vec![Conn::keep(vec![not_found()])]);
    let engine = engine(&daemon);
    assert!(
        engine
            .base(&fixture.store, "app:1", &amd64(), None)
            .unwrap()
            .is_none()
    );
}

#[test]
fn base_fails_on_daemon_errors_and_unusable_archives() {
    let fixture = Fixture::new();
    let saved = docker_save("amd64");
    let mut truncated = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        saved.tar.len() + 512
    )
    .into_bytes();
    truncated.extend_from_slice(&saved.tar[..saved.tar.len() - 1024]);
    let cases = [
        (
            reply("500 Internal Server Error", &[], b"{}"),
            "Docker API returned HTTP 500",
        ),
        (chunked("200 OK", b"not a tar archive", 4), ""),
        (
            chunked("200 OK", &docker_save("arm64").tar, 1000),
            "no matching image in archive",
        ),
        (truncated, ""),
    ];
    for (answer, expected) in cases {
        let daemon = Daemon::start(vec![Conn::close(vec![answer])]);
        let engine = engine(&daemon);
        let error = message(engine.base(&fixture.store, "app:1", &amd64(), None));
        assert!(error.contains(expected), "{error}");
    }
}

// Engine::import (--load over the socket)

#[test]
fn load_posts_the_whole_archive_and_accepts_a_clean_progress_stream() {
    let fixture = Fixture::new();
    let group = fixture.group(&["docker.io/library/app:1"]);
    let daemon = Daemon::start(vec![Conn::keep(vec![load_reply(
        "{\"stream\":\"Loaded image: app:1\\n\"}\r\n",
    )])]);
    let engine = engine(&daemon);
    engine.import(&fixture.store, &group, 0).unwrap();
    drop(engine);
    let log = daemon.finish();
    assert_eq!(log.len(), 1);
    let request = &log[0][0];
    assert_eq!(request.line, "POST /v1.48/images/load?quiet=1 HTTP/1.1");
    assert_eq!(request.header("Content-Type"), Some("application/x-tar"));
    let expected = fixture.archive(&group, 0);
    assert_eq!(
        request.header("Content-Length"),
        Some(expected.len().to_string().as_str())
    );
    assert!(request.body == expected, "the posted archive differs");
}

#[test]
fn load_with_confirmed_layers_omits_their_blobs() {
    let fixture = Fixture::new();
    let group = fixture.group(&["docker.io/library/app:1"]);
    let daemon = Daemon::start(vec![Conn::keep(vec![load_reply("")])]);
    let engine = engine(&daemon);
    engine.import(&fixture.store, &group, 1).unwrap();
    drop(engine);
    let body = daemon.finish().remove(0).remove(0).body;
    let full = fixture.archive(&group, 0);
    let partial = fixture.archive(&group, 1);
    assert!(partial.len() < full.len());
    assert!(body == partial, "the posted archive must omit the layer");
}

#[test]
fn load_reports_errors_from_the_daemon() {
    let fixture = Fixture::new();
    let group = fixture.group(&["docker.io/library/app:1"]);
    let cases = [
        (
            load_reply(r#"{"errorDetail":{"message":"no space left"},"error":"no space left"}"#),
            "Docker load: no space left",
        ),
        (
            load_reply(r#"{"errorDetail":{"message":"detail only"}}"#),
            "Docker load: detail only",
        ),
        (
            load_reply("{\"stream\":\"Loading\"}\r\n{\"error\":\"late failure\"}\r\n"),
            "Docker load: late failure",
        ),
        (load_reply("not json\r\n"), "expected ident"),
        (
            reply("500 Internal Server Error", &[], b"{\"message\":\"x\"}"),
            "Docker API returned HTTP 500",
        ),
        (
            reply("400 Bad Request", &[], b""),
            "Docker API returned HTTP 400",
        ),
    ];
    for (answer, expected) in cases {
        let daemon = Daemon::start(vec![Conn::keep(vec![answer])]);
        let engine = engine(&daemon);
        let error = message(engine.import(&fixture.store, &group, 0));
        assert!(error.contains(expected), "{expected}: {error}");
    }
}

#[test]
fn load_ignores_non_error_progress_messages() {
    let fixture = Fixture::new();
    let group = fixture.group(&[]);
    let daemon = Daemon::start(vec![Conn::keep(vec![load_reply(
        "\"text\"\r\n[1]\r\n{\"error\":null,\"errorDetail\":{}}\r\n",
    )])]);
    engine(&daemon).import(&fixture.store, &group, 0).unwrap();
}

#[test]
fn load_never_reuses_an_idle_connection() {
    // The ping connection is recycled and stays open. A load is not
    // idempotent: sent there, it would get a 500 from the daemon.
    let fixture = Fixture::new();
    let group = fixture.group(&["docker.io/library/app:1"]);
    let daemon = Daemon::start(vec![
        Conn::keep(vec![ping(Some("1.48"))]),
        Conn::keep(vec![load_reply("")]),
    ]);
    let engine = Engine::socket(daemon.socket()).unwrap();
    engine.import(&fixture.store, &group, 0).unwrap();
    drop(engine);
    assert_eq!(
        daemon.finish_lines(),
        [
            ["HEAD /_ping HTTP/1.1"],
            ["POST /v1.48/images/load?quiet=1 HTTP/1.1"]
        ]
    );
}

// Engine::loaded_id

#[test]
fn loaded_id_without_tags_probes_the_manifest_then_the_config() {
    let fixture = Fixture::new();
    let group = fixture.group(&[]);
    let root = group.bundle.root.digest.clone();
    let id = group.bundle.id().to_owned();
    let daemon = Daemon::start(vec![Conn::keep(vec![
        not_found(),
        json(&format!(r#"{{"Id":"{id}"}}"#)),
    ])]);
    let engine = engine(&daemon);
    assert_eq!(engine.loaded_id(&group).unwrap(), Some(id.clone()));
    drop(engine);
    assert_eq!(
        daemon.finish_lines(),
        [[
            format!("GET {PREFIX}/{root}/json HTTP/1.1"),
            format!("GET {PREFIX}/{id}/json HTTP/1.1")
        ]]
    );
}

#[test]
fn loaded_id_without_tags_accepts_the_manifest_digest_as_id() {
    // The containerd image store reports the manifest digest.
    let fixture = Fixture::new();
    let group = fixture.group(&[]);
    let root = group.bundle.root.digest.clone();
    let daemon = Daemon::start(vec![Conn::keep(vec![json(&format!(
        r#"{{"Id":"{root}"}}"#
    ))])]);
    assert_eq!(engine(&daemon).loaded_id(&group).unwrap(), Some(root));
}

#[test]
fn loaded_id_without_tags_ignores_another_image() {
    let fixture = Fixture::new();
    let group = fixture.group(&[]);
    let other =
        json(r#"{"Id":"sha256:0000000000000000000000000000000000000000000000000000000000000000"}"#);
    let daemon = Daemon::start(vec![Conn::keep(vec![other.clone(), other])]);
    let engine = engine(&daemon);
    assert_eq!(engine.loaded_id(&group).unwrap(), None);
    drop(engine);
    assert_eq!(daemon.finish()[0].len(), 2);
}

#[test]
fn loaded_id_requires_every_tag_to_name_this_image() {
    let fixture = Fixture::new();
    let group = fixture.group(&["docker.io/library/app:1", "docker.io/library/app:2"]);
    let root = group.bundle.root.digest.clone();
    let id = group.bundle.id().to_owned();
    let is = |digest: &str| json(&format!(r#"{{"Id":"{digest}"}}"#));
    let other = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    let cases = [
        (vec![is(&id), is(&id)], Some(id.clone()), 2),
        (vec![is(&root), is(&root)], Some(root.clone()), 2),
        (vec![is(&id), not_found()], None, 2),
        // A tag moved to another image: stop at the first mismatch.
        (vec![is(other)], None, 1),
        // Both digests belong to this image, but the tags disagree.
        (vec![is(&root), is(&id)], None, 2),
    ];
    for (replies, expected, requests) in cases {
        let daemon = Daemon::start(vec![Conn::keep(replies)]);
        let engine = engine(&daemon);
        assert_eq!(engine.loaded_id(&group).unwrap(), expected);
        drop(engine);
        let log = daemon.finish_lines();
        assert_eq!(log[0].len(), requests, "{expected:?}");
        assert_eq!(
            log[0][0],
            format!("GET {PREFIX}/docker.io/library/app:1/json HTTP/1.1")
        );
    }
}

#[test]
fn loaded_id_propagates_daemon_errors() {
    let fixture = Fixture::new();
    let group = fixture.group(&["docker.io/library/app:1"]);
    let daemon = Daemon::start(vec![Conn::keep(vec![reply("500 Oops", &[], b"")])]);
    assert_eq!(
        message(engine(&daemon).loaded_id(&group)),
        "Docker API returned HTTP 500"
    );
}

// The CLI engine, with a shell script standing in for docker.

/// A fake `docker` that records its arguments in `docker.args` and runs
/// `body`. `$0.tar` and `$0.stdin` name files beside it.
fn fake_cli(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("docker");
    fs::write(
        &path,
        format!(
            "#!/bin/sh\n[ \"$1\" = --probe ] && exit 0\nprintf '%s\\n' \"$@\" > \"$0.args\"\n{body}\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    // A thread forking elsewhere in the test process can briefly inherit
    // our write descriptor, so exec fails with ETXTBSY. Once one exec has
    // succeeded no writer is left, and the code under test cannot hit it.
    loop {
        match Command::new(&path).arg("--probe").status() {
            Err(e) if e.raw_os_error() == Some(nix::errno::Errno::ETXTBSY as i32) => {
                std::thread::yield_now()
            }
            status => {
                assert!(status.unwrap().success());
                return path;
            }
        }
    }
}

fn recorded_args(bin: &Path) -> Vec<String> {
    fs::read_to_string(bin.with_extension("args"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn cli_inspect_trims_the_id_and_treats_failure_as_missing() {
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_cli(dir.path(), "echo 'sha256:abc  '");
    let engine = Engine::Cli(bin.clone());
    assert_eq!(
        engine.inspect("app:1").unwrap().as_deref(),
        Some("sha256:abc")
    );
    assert_eq!(
        recorded_args(&bin),
        ["image", "inspect", "--format", "{{.Id}}", "app:1"]
    );
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_cli(
        dir.path(),
        "echo sha256:abc; echo 'Error: No such image' >&2; exit 1",
    );
    assert_eq!(Engine::Cli(bin).inspect("app:1").unwrap(), None);
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_cli(dir.path(), "printf '\\377\\n'");
    assert!(message(Engine::Cli(bin).inspect("app:1")).contains("utf-8"));
}

#[test]
fn cli_base_imports_docker_save_output() {
    let fixture = Fixture::new();
    let saved = docker_save("amd64");
    let bin = fake_cli(fixture.dir.path(), "cat \"$0.tar\"");
    fs::write(bin.with_extension("tar"), &saved.tar).unwrap();
    let image = Engine::Cli(bin.clone())
        .base(&fixture.store, "app:1", &amd64(), None)
        .unwrap()
        .unwrap();
    assert_eq!(image.config.digest, saved.config);
    assert_eq!(
        recorded_args(&bin),
        ["image", "save", "--platform", "linux/amd64", "app:1"]
    );
}

#[test]
fn cli_base_is_none_when_docker_save_fails() {
    // A failed save wins over the import result, valid or not.
    for body in ["cat \"$0.tar\"; exit 1", "echo garbage; exit 1", "exit 1"] {
        let fixture = Fixture::new();
        let bin = fake_cli(fixture.dir.path(), body);
        fs::write(bin.with_extension("tar"), docker_save("amd64").tar).unwrap();
        let result = Engine::Cli(bin).base(&fixture.store, "app:1", &amd64(), None);
        assert!(result.unwrap().is_none(), "{body}");
    }
}

#[test]
fn cli_base_rejects_an_unusable_archive_from_a_successful_save() {
    for (body, expected) in [
        ("echo garbage", ""),
        ("cat \"$0.tar\"", "no matching image in archive"),
    ] {
        let fixture = Fixture::new();
        let bin = fake_cli(fixture.dir.path(), body);
        fs::write(bin.with_extension("tar"), docker_save("arm64").tar).unwrap();
        let error = message(Engine::Cli(bin).base(&fixture.store, "app:1", &amd64(), None));
        assert!(error.contains(expected), "{body}: {error}");
    }
}

#[test]
fn cli_load_streams_the_archive_to_docker_load() {
    let fixture = Fixture::new();
    let group = fixture.group(&["docker.io/library/app:1"]);
    let bin = fake_cli(fixture.dir.path(), "cat > \"$0.stdin\"");
    Engine::Cli(bin.clone())
        .import(&fixture.store, &group, 0)
        .unwrap();
    assert_eq!(recorded_args(&bin), ["image", "load", "--quiet"]);
    let sent = fs::read(bin.with_extension("stdin")).unwrap();
    assert!(
        sent == fixture.archive(&group, 0),
        "docker load input differs"
    );
}

#[test]
fn cli_load_reports_the_exit_status_of_docker_load() {
    // The status wins over the broken pipe of an early exit.
    for body in ["exit 3", "cat > /dev/null; exit 3"] {
        let fixture = Fixture::new();
        let group = fixture.group(&["docker.io/library/app:1"]);
        let bin = fake_cli(fixture.dir.path(), body);
        assert_eq!(
            message(Engine::Cli(bin).import(&fixture.store, &group, 0)),
            "Docker image load failed (exit status: 3)",
            "{body}"
        );
    }
}

// Global options and proxy defaults

#[test]
fn globals_are_left_alone_unless_a_build_follows() {
    // Each case returns before re-executing this process as docker.
    for args in [
        &["docker", "build", "."][..],
        &["docker", "--context", "ctx", "ps"],
        &["docker", "-c=ctx", "image", "ls"],
        &["docker", "-H", "unix:///x.sock", "image"],
        &[
            "docker",
            "--host=tcp://h:2375",
            "--config",
            "/cfg",
            "buildx",
            "ls",
        ],
        &["docker", "--host", "tcp://h:2375"],
        // An unknown global option stops translation, so no build is seen.
        &["docker", "--log-level", "debug", "--host", "h", "build"],
        &["docker", "--debug", "build", "."],
    ] {
        assert!(apply_globals(&strings(args)).is_ok(), "{args:?}");
    }
}

#[test]
fn globals_refuse_a_missing_value_and_a_host_with_a_context() {
    for args in [&["docker", "--config"][..], &["docker", "-c", "ctx", "-H"]] {
        assert_eq!(
            message(apply_globals(&strings(args))),
            "missing Docker global option value",
            "{args:?}"
        );
    }
    for args in [
        &["docker", "--host=unix:///a", "--context=b", "build", "."][..],
        &["docker", "-c", "b", "-H", "unix:///a", "buildx", "build"],
        &["docker", "-H", "a", "--context", "b", "image", "build"],
        &["docker", "-H", "a", "-c", "b", "builder", "build"],
    ] {
        assert_eq!(
            message(apply_globals(&strings(args))),
            "cannot specify both --host and --context",
            "{args:?}"
        );
    }
}

#[test]
fn supplied_proxy_args_win_and_are_set_in_both_cases() {
    // With all five supplied, the Docker config cannot add or change any.
    let supplied: crate::vars::Vars = [
        ("http_proxy", "http://p:1"),
        ("HTTPS_PROXY", "https://p:2"),
        ("No_Proxy", "localhost,.corp"),
        ("FTP_PROXY", "ftp://p:3"),
        ("all_proxy", "socks5://p:4"),
        ("TOKEN", "secret"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let args = proxy_args(&supplied);
    let expected: crate::vars::Vars = [
        ("HTTP_PROXY", "http://p:1"),
        ("http_proxy", "http://p:1"),
        ("HTTPS_PROXY", "https://p:2"),
        ("https_proxy", "https://p:2"),
        ("NO_PROXY", "localhost,.corp"),
        ("no_proxy", "localhost,.corp"),
        ("FTP_PROXY", "ftp://p:3"),
        ("ftp_proxy", "ftp://p:3"),
        ("ALL_PROXY", "socks5://p:4"),
        ("all_proxy", "socks5://p:4"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    assert_eq!(args, expected);
}
