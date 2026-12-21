//! RUN --mount planning for the sandboxed runtime: OCI mount entries,
//! destinations resolved inside the image, secrets, caches and agents.
//! Mounts are owned by the test user so no test needs root.
use super::*;
use crate::store::LAYER;
use crate::testing::{RawTar, Sandbox};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, symlink};

fn me() -> (u32, u32) {
    (
        nix::unistd::getuid().as_raw(),
        nix::unistd::getgid().as_raw(),
    )
}

fn parse(spec: &str) -> Mount {
    Mount::parse(spec, "/", 0).unwrap()
}

/// A mount owned by the current user, so `permissions` can apply it.
fn owned(spec: &str) -> Mount {
    let (uid, gid) = me();
    parse(&format!("{spec},uid={uid},gid={gid}"))
}

fn assert_err<T>(result: Result<T>, expected: &str) {
    match result {
        Ok(_) => panic!("expected an error containing {expected:?}"),
        Err(e) => assert!(format!("{e:#}").contains(expected), "{e:#}"),
    }
}

struct Bundle {
    _tmp: tempfile::TempDir,
    store: Store,
    root: PathBuf,
    bundle: PathBuf,
    private: PathBuf,
}

fn bundle() -> Bundle {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let store = Store::locked_in(&base.join("store"), false).unwrap();
    let root = base.join("rootfs");
    let bundle = base.join("bundle");
    let private = bundle.join("private");
    fs::create_dir_all(root.join("etc")).unwrap();
    fs::create_dir_all(&private).unwrap();
    Bundle {
        _tmp: tmp,
        store,
        root,
        bundle,
        private,
    }
}

fn config() -> Value {
    json!({"process":{"env":["PATH=/bin"]},"mounts":[]})
}

fn secrets(pairs: &[(&str, &[u8])]) -> Inputs {
    let mut inputs = Inputs::default();
    for (id, value) in pairs {
        inputs.secrets.insert(id.to_string(), value.to_vec());
    }
    inputs
}

impl Bundle {
    fn attach(&self, mounts: &[Mount], inputs: &Inputs) -> Result<(Attached, Value)> {
        let mut config = config();
        let attached = attach(
            &self.store,
            &self.root,
            &self.private,
            mounts,
            inputs,
            &mut config,
        )?;
        Ok((attached, config))
    }
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

// ------------------------------------------------------------------ attach

#[test]
fn secret_file_is_private_read_only_and_not_executable() {
    let b = bundle();
    let m = owned("type=secret,id=tok,target=/run/secrets/tok");
    let (attached, config) = b.attach(&[m], &secrets(&[("tok", b"s3cret")])).unwrap();
    let file = b.private.join("mount-0");
    assert_eq!(fs::read(&file).unwrap(), b"s3cret");
    assert_eq!(mode(&file), 0o400);
    assert_eq!(
        config["mounts"],
        json!([{"type":"bind","source":file,"destination":"/run/secrets/tok",
            "options":["bind","nosuid","nodev","ro","noexec"]}])
    );
    assert_eq!(attached.excluded, [PathBuf::from("run/secrets/tok")]);
}

#[test]
fn secret_mode_and_owner_follow_the_mount() {
    let b = bundle();
    let m = owned("type=secret,id=tok,target=/tok,mode=0440");
    b.attach(&[m], &secrets(&[("tok", b"x")])).unwrap();
    let meta = fs::metadata(b.private.join("mount-0")).unwrap();
    assert_eq!(meta.mode() & 0o7777, 0o440);
    assert_eq!((meta.uid(), meta.gid()), me());
}

#[test]
fn environment_secret_replaces_a_variable_without_a_file() {
    let b = bundle();
    let m = parse("type=secret,id=tok,env=TOKEN");
    let mut config =
        json!({"process":{"env":["TOKEN=old","TOKEN_B=keep","PATH=/bin"]},"mounts":[]});
    let attached = attach(
        &b.store,
        &b.root,
        &b.private,
        &[m],
        &secrets(&[("tok", b"new")]),
        &mut config,
    )
    .unwrap();
    assert_eq!(
        config["process"]["env"],
        json!(["TOKEN_B=keep", "PATH=/bin", "TOKEN=new"])
    );
    assert_eq!(config["mounts"], json!([]));
    assert!(attached.excluded.is_empty());
    assert_eq!(fs::read_dir(&b.private).unwrap().count(), 0);
}

#[test]
fn environment_secrets_must_be_text_without_nul() {
    let b = bundle();
    let m = parse("type=secret,id=tok,env=TOKEN");
    assert_err(
        b.attach(&[m], &secrets(&[("tok", b"a\0b")])),
        "secret environment value contains a NUL",
    );
    let m = parse("type=secret,id=tok,env=TOKEN");
    assert_err(
        b.attach(&[m], &secrets(&[("tok", &[0xff, 0xfe])])),
        "non-UTF8 environment secret",
    );
}

#[test]
fn secret_with_env_and_target_sets_both() {
    let b = bundle();
    let m = owned("type=secret,id=tok,env=TOKEN,target=/tok");
    let (_, config) = b.attach(&[m], &secrets(&[("tok", b"v")])).unwrap();
    assert_eq!(config["process"]["env"], json!(["PATH=/bin", "TOKEN=v"]));
    assert_eq!(config["mounts"][0]["destination"], "/tok");
}

#[test]
fn unsupplied_optional_secrets_and_agents_are_skipped() {
    let b = bundle();
    let mounts = [
        owned("type=secret,id=absent,target=/absent"),
        owned("type=ssh,id=absent"),
    ];
    let (attached, config) = b.attach(&mounts, &Inputs::default()).unwrap();
    assert_eq!(config, self::config());
    assert!(attached.excluded.is_empty());
    assert_eq!(fs::read_dir(&b.private).unwrap().count(), 0);
}

#[test]
fn tmpfs_mount_carries_mode_owner_and_size() {
    let b = bundle();
    let m = parse("type=tmpfs,target=/scratch,size=1m,mode=700,uid=5,gid=6");
    let (attached, config) = b.attach(&[m], &Inputs::default()).unwrap();
    assert_eq!(
        config["mounts"],
        json!([{"type":"tmpfs","source":"tmpfs","destination":"/scratch",
            "options":["nodev","nosuid","mode=700","uid=5","gid=6","size=1048576"]}])
    );
    assert_eq!(attached.excluded, [PathBuf::from("scratch")]);
    let m = parse("type=tmpfs,target=/t");
    let (_, config) = b.attach(&[m], &Inputs::default()).unwrap();
    assert_eq!(
        config["mounts"][0]["options"],
        json!(["nodev", "nosuid", "mode=1777", "uid=0", "gid=0"])
    );
}

#[test]
fn cache_mount_is_a_persistent_writable_directory_keyed_by_id() {
    let b = bundle();
    let m = owned("type=cache,target=/root/.cache,mode=0750");
    let (attached, config) = b.attach(&[m], &Inputs::default()).unwrap();
    let data = b
        .store
        .root
        .join("mounts")
        .join(hash("/root/.cache"))
        .join("data");
    assert_eq!(
        config["mounts"],
        json!([{"type":"bind","source":data,"destination":"/root/.cache",
            "options":["bind","nosuid","nodev","rw"]}])
    );
    assert_eq!(mode(&data), 0o750);
    fs::write(data.join("kept"), "x").unwrap();
    drop(attached);
    // Same id, another target: the same directory.
    let m = owned("type=cache,id=/root/.cache,target=/other,readonly");
    let (_, config) = b.attach(&[m], &Inputs::default()).unwrap();
    assert_eq!(config["mounts"][0]["source"], json!(data));
    assert_eq!(config["mounts"][0]["options"][3], "ro");
    assert!(data.join("kept").exists());
}

#[test]
fn bind_mount_materializes_its_source_beside_the_private_directory() {
    let b = bundle();
    let layer = b
        .store
        .put(
            LAYER,
            &RawTar::build(|t| {
                t.dir("app").file_mode("app/run.sh", 0o755, b"#!/bin/sh\n");
            }),
        )
        .unwrap();
    let mut m = parse("type=bind,from=build,source=/app,target=/opt/app");
    m.seed = Some(vec![layer]);
    let (_, config) = b.attach(&[m], &Inputs::default()).unwrap();
    let data = b.bundle.join("bind-0");
    assert_eq!(
        config["mounts"],
        json!([{"type":"bind","source":data,"destination":"/opt/app",
            "options":["bind","nosuid","nodev","ro"]}])
    );
    assert_eq!(fs::read(data.join("run.sh")).unwrap(), b"#!/bin/sh\n");
    assert_eq!(mode(&data.join("run.sh")), 0o755);
}

#[test]
fn destinations_are_resolved_through_image_symlinks_inside_the_root() {
    let b = bundle();
    symlink("../../../..", b.root.join("up")).unwrap();
    symlink("/var/lib", b.root.join("lib")).unwrap();
    let mounts = [
        parse("type=tmpfs,target=/up/etc/conf.d"),
        parse("type=tmpfs,target=/lib/data"),
    ];
    let (attached, config) = b.attach(&mounts, &Inputs::default()).unwrap();
    assert_eq!(config["mounts"][0]["destination"], "/etc/conf.d");
    assert_eq!(config["mounts"][1]["destination"], "/var/lib/data");
    assert_eq!(
        attached.excluded,
        [PathBuf::from("etc/conf.d"), PathBuf::from("var/lib/data")]
    );
}

#[test]
fn symlinks_cannot_redirect_a_mount_onto_kernel_or_runtime_paths() {
    for (link, target) in [
        ("/proc/sys", "/data"),
        ("/dev", "/data/x"),
        ("/etc/resolv.conf", "/data"),
        ("../../sys", "/data"),
    ] {
        let b = bundle();
        symlink(link, b.root.join("data")).unwrap();
        let m = parse(&format!("type=tmpfs,target={target}"));
        assert_err(b.attach(&[m], &Inputs::default()), "invalid mount target");
    }
    let b = bundle();
    symlink("/", b.root.join("data")).unwrap();
    assert_err(
        b.attach(&[parse("type=tmpfs,target=/data")], &Inputs::default()),
        "mount requires target",
    );
}

#[test]
fn overlapping_destinations_are_refused_even_through_aliases() {
    let b = bundle();
    for pair in [["/a", "/a/b"], ["/a/b", "/a"], ["/a", "/a"]] {
        let mounts = pair.map(|t| parse(&format!("type=tmpfs,target={t}")));
        assert_err(
            b.attach(&mounts, &Inputs::default()),
            "overlapping mount destination",
        );
    }
    symlink("/a", b.root.join("alias")).unwrap();
    let mounts = ["/a", "/alias"].map(|t| parse(&format!("type=tmpfs,target={t}")));
    assert_err(
        b.attach(&mounts, &Inputs::default()),
        "overlapping mount destination /a",
    );
    // Siblings with a common prefix do not overlap.
    let mounts = ["/a", "/ab"].map(|t| parse(&format!("type=tmpfs,target={t}")));
    b.attach(&mounts, &Inputs::default()).unwrap();
}

// --------------------------------------------------------------- set_env

#[test]
fn set_env_replaces_only_the_exact_name() {
    let mut config = json!({"process":{"env":["A=1","AB=2","B","A=3"]}});
    set_env(&mut config, "A", "x=y").unwrap();
    assert_eq!(config["process"]["env"], json!(["AB=2", "B", "A=x=y"]));
    assert_err(
        set_env(&mut json!({"process":{}}), "A", "1"),
        "invalid OCI env",
    );
}

// ------------------------------------------------------------ cache locks

#[test]
fn private_caches_get_a_separate_directory_per_concurrent_writer() {
    let tmp = tempfile::tempdir().unwrap();
    let (first, a) = acquire(tmp.path(), Sharing::Private).unwrap();
    let (second, b) = acquire(tmp.path(), Sharing::Private).unwrap();
    assert_eq!(a, tmp.path().join("private-0"));
    assert_eq!(b, tmp.path().join("private-1"));
    drop(first);
    // An idle writer's directory is reused.
    let (_third, c) = acquire(tmp.path(), Sharing::Private).unwrap();
    assert_eq!(c, a);
    drop(second);
}

#[test]
fn locked_caches_are_exclusive_and_shared_caches_are_not() {
    let tmp = tempfile::tempdir().unwrap();
    let probe = || File::open(tmp.path().join("lock")).unwrap();
    let (shared, path) = acquire(tmp.path(), Sharing::Shared).unwrap();
    assert_eq!(path, tmp.path());
    let (_also, _) = acquire(tmp.path(), Sharing::Shared).unwrap();
    assert!(matches!(probe().try_lock(), Err(TryLockError::WouldBlock)));
    drop((shared, _also));
    let (_locked, _) = acquire(tmp.path(), Sharing::Locked).unwrap();
    assert!(matches!(
        probe().try_lock_shared(),
        Err(TryLockError::WouldBlock)
    ));
}

#[test]
fn lock_caches_merges_sharing_modes_per_id() {
    let tmp = tempfile::tempdir().unwrap();
    let mounts = [
        parse("type=cache,id=x,target=/a,sharing=shared"),
        parse("type=cache,id=x,target=/b,sharing=locked"),
        parse("type=cache,id=y,target=/c,sharing=private"),
        parse("type=tmpfs,target=/d"),
    ];
    let mut state = Attached::default();
    let caches = lock_caches(tmp.path(), &mounts, &mut state).unwrap();
    assert_eq!(
        caches,
        BTreeMap::from([
            (hash("x"), tmp.path().join(hash("x"))),
            (hash("y"), tmp.path().join(hash("y")).join("private-0")),
        ])
    );
    assert_eq!(state.locks.len(), 2);
    // Shared plus locked became locked.
    let probe = File::open(tmp.path().join(hash("x")).join("lock")).unwrap();
    assert!(matches!(
        probe.try_lock_shared(),
        Err(TryLockError::WouldBlock)
    ));
}

#[test]
fn lock_caches_refuses_private_mixed_with_other_sharing() {
    let tmp = tempfile::tempdir().unwrap();
    for other in ["shared", "locked"] {
        let mounts = [
            parse("type=cache,id=x,target=/a,sharing=private"),
            parse(&format!("type=cache,id=x,target=/b,sharing={other}")),
        ];
        assert_err(
            lock_caches(tmp.path(), &mounts, &mut Attached::default()),
            "conflicting private cache sharing",
        );
    }
}

// -------------------------------------------------------- cache seeding

#[test]
fn cachedir_creates_data_once_with_the_mount_permissions() {
    let b = bundle();
    let dir = b.store.root.join("mounts/x");
    fs::create_dir_all(&dir).unwrap();
    let m = owned("type=cache,target=/c,mode=0700");
    let data = cachedir(&b.store, &dir, &m).unwrap();
    assert_eq!(data, dir.join("data"));
    assert_eq!(mode(&data), 0o700);
    fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(data.join("kept"), "").unwrap();
    assert_eq!(cachedir(&b.store, &dir, &m).unwrap(), data);
    assert_eq!(mode(&data), 0o755);
    assert!(data.join("kept").exists());
}

#[test]
fn cachedir_seeds_from_a_layer_subdirectory() {
    let b = bundle();
    let layer = b
        .store
        .put(
            LAYER,
            &RawTar::build(|t| {
                t.dir("deps").file("deps/a", b"a").file("other", b"o");
            }),
        )
        .unwrap();
    let dir = b.store.root.join("mounts/x");
    fs::create_dir_all(&dir).unwrap();
    let mut m = owned("type=cache,from=x,source=deps,target=/c");
    m.seed = Some(vec![layer]);
    let data = cachedir(&b.store, &dir, &m).unwrap();
    assert_eq!(fs::read(data.join("a")).unwrap(), b"a");
    assert!(!data.join("other").exists());
    assert_eq!(mode(&data), 0o755);
}

#[test]
fn seed_sources_must_exist_and_caches_need_directories() {
    let b = bundle();
    let layer = b
        .store
        .put(
            LAYER,
            &RawTar::build(|t| {
                t.file("file", b"f");
            }),
        )
        .unwrap();
    let dest = b.bundle.join("seed");
    let mut m = parse("type=cache,from=x,source=missing,target=/c");
    m.seed = Some(vec![layer.clone()]);
    assert_err(
        materialize(&b.store, &m, &dest),
        "mount source missing was not found",
    );
    m.source = "file".into();
    assert_err(
        materialize(&b.store, &m, &dest),
        "cache seed must be a directory",
    );
    // A bind may mount a single file.
    let mut m = parse("type=bind,from=x,source=file,target=/f");
    m.seed = Some(vec![layer]);
    materialize(&b.store, &m, &dest).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"f");
    // No layer was ever given.
    let m = parse("type=bind,from=x,target=/f");
    assert_err(materialize(&b.store, &m, &dest), "missing bind input");
}

#[test]
fn seed_source_symlinks_cannot_move_host_directories() {
    let sandbox = Sandbox::new();
    let store = Store::locked_in(&sandbox.scratch("store"), false).unwrap();
    let outside = sandbox.outside.to_str().unwrap().to_owned();
    for target in [outside.as_str(), "../../../../../../outside", "../outside"] {
        let layer = store
            .put(
                LAYER,
                &RawTar::build(|t| {
                    t.symlink("escape", target);
                }),
            )
            .unwrap();
        for source in ["escape", "escape/dir"] {
            let mut m = parse(&format!("type=bind,from=x,source={source},target=/x"));
            m.seed = Some(vec![layer.clone()]);
            let dest = sandbox.root.join("dest");
            assert_err(materialize(&store, &m, &dest), "was not found");
            assert!(!dest.exists());
            sandbox.check();
        }
    }
}

// --------------------------------------------------------------- agents

#[test]
fn bridge_relays_both_directions_until_the_agent_closes() {
    let tmp = tempfile::tempdir().unwrap();
    let upstream = tmp.path().join("agent.sock");
    let agent = UnixListener::bind(&upstream).unwrap();
    let (mut client, server) = UnixStream::pair().unwrap();
    let relay = thread::spawn(move || bridge(server, upstream));
    let (mut conn, _) = agent.accept().unwrap();
    client.write_all(b"request").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut got = Vec::new();
    conn.read_to_end(&mut got).unwrap();
    assert_eq!(got, b"request");
    conn.write_all(b"answer").unwrap();
    drop(conn);
    let mut answer = Vec::new();
    client.read_to_end(&mut answer).unwrap();
    assert_eq!(answer, b"answer");
    relay.join().unwrap().unwrap();
}

#[test]
fn ssh_agent_socket_is_forwarded_through_a_private_socket() {
    let b = bundle();
    let upstream = b.bundle.join("agent.sock");
    let agent = UnixListener::bind(&upstream).unwrap();
    let mut inputs = Inputs::default();
    inputs.ssh.insert("default".into(), vec![upstream.clone()]);
    let mounts = [owned("type=ssh"), owned("type=ssh,target=/second")];
    let (attached, config) = b.attach(&mounts, &inputs).unwrap();
    let forward = b.private.join("mount-0");
    assert_eq!(mode(&forward), 0o600);
    assert!(
        fs::symlink_metadata(&forward)
            .unwrap()
            .file_type()
            .is_socket()
    );
    // Only the first agent mount is advertised.
    assert_eq!(
        config["process"]["env"],
        json!(["PATH=/bin", "SSH_AUTH_SOCK=/run/buildkit/ssh_agent.0"])
    );
    assert_eq!(config["mounts"][0]["source"], json!(forward));
    assert_eq!(config["mounts"][1]["destination"], "/second");
    // The real agent socket keeps its permissions.
    assert_ne!(mode(&upstream), 0o600);

    let mut client = UnixStream::connect(&forward).unwrap();
    let (mut conn, _) = agent.accept().unwrap();
    client.write_all(b"ping").unwrap();
    let mut got = [0; 4];
    conn.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping");
    conn.write_all(b"pong").unwrap();
    client.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"pong");
    drop(attached);
}

#[test]
fn ssh_sources_must_be_a_socket_or_key_files() {
    let b = bundle();
    let mut inputs = Inputs::default();
    inputs.ssh.insert("default".into(), vec![b.bundle.clone()]);
    assert_err(
        b.attach(&[owned("type=ssh")], &inputs),
        "SSH source must be an agent socket or private key files",
    );
}
