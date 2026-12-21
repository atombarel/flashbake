//! The sandboxed runtime's pure parts: user lookup, OCI spec generation,
//! upper-directory diffs, snapshots and the speculative layer protocol.
//! Everything that needs crun, OverlayFS mounts or a user namespace is
//! out of reach of a unit test.
use super::*;
use crate::store::LAYER;
use crate::testing::{RawTar, Sandbox};
use std::os::unix::{fs::symlink, net::UnixListener};

/// A tmpfs directory like the worker's memory mount. Overlay and btrfs report
/// no free inodes, which disables in-memory snapshots.
fn tmpfs() -> tempfile::TempDir {
    tempfile::tempdir_in("/dev/shm").unwrap()
}

fn new_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::locked_in(&dir.path().join("store"), false).unwrap();
    (dir, store)
}

fn run(argv: &[&str]) -> Run {
    Run {
        argv: argv.iter().map(|s| s.to_string()).collect(),
        script: None,
        env: BTreeMap::new(),
        proxy_env: BTreeMap::new(),
        cwd: "/".into(),
        user: String::new(),
        network: "default".into(),
        gzip_level: None,
        mounts: vec![],
        resources: crate::resources::Resources {
            hosts: String::from_utf8(DEFAULT_HOSTS.to_vec()).unwrap(),
            shm: 64 << 20,
            limits: vec![],
            cgroups: Default::default(),
            no_new_privileges: true,
            insecure: false,
            seccomp: None,
            devices: vec![],
        },
        inputs: Default::default(),
        log_vertex: None,
    }
}

fn assert_err<T>(result: Result<T>, expected: &str) {
    match result {
        Ok(_) => panic!("expected an error containing {expected:?}"),
        Err(e) => assert!(format!("{e:#}").contains(expected), "{e:#}"),
    }
}

fn mtime(path: &Path) -> (i64, i64) {
    let m = fs::symlink_metadata(path).unwrap();
    (m.mtime(), m.mtime_nsec())
}

/// Paths of a committed layer, with hard link targets and whiteouts.
fn entries(store: &Store, layer: &Layer) -> Vec<String> {
    let mut archive = tar::Archive::new(store.reader(&layer.blob).unwrap());
    archive
        .entries()
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let path = e.path().unwrap().to_string_lossy().into_owned();
            match e.header().entry_type() {
                tar::EntryType::Link => {
                    format!("{path} => {}", e.link_name().unwrap().unwrap().display())
                }
                _ => path,
            }
        })
        .collect()
}

// ---------------------------------------------------------------- identity

const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh
app:x:1000:1000:App:/home/app:/bin/sh
svc:x:1001:1001::/srv:/bin/false
short:x
";
const GROUP: &str = "root:x:0:
app:x:1000:
docker:x:999:app,svc
wheel:x:10:svc,app
dup:x:999:app
staff:x:1000:app
bad:x:notanumber:app
nomembers:x:20
";

fn accounts() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("etc")).unwrap();
    fs::write(root.path().join("etc/passwd"), PASSWD).unwrap();
    fs::write(root.path().join("etc/group"), GROUP).unwrap();
    root
}

#[test]
fn empty_user_is_root_with_its_image_memberships() {
    // BuildKit: `uid=0(root) gid=0(root) groups=0(root),1(bin),...` on Alpine.
    let root = accounts();
    fs::write(
        root.path().join("etc/group"),
        "root:x:0:root\nbin:x:1:root,bin\nwheel:x:10:root\nother:x:5:app\n",
    )
    .unwrap();
    assert_eq!(
        identity(root.path(), "").unwrap(),
        (0, 0, "/root".into(), vec![0, 1, 10])
    );
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(
        identity(empty.path(), "").unwrap(),
        (0, 0, "/root".into(), vec![0])
    );
}

#[test]
fn named_user_gets_passwd_ids_home_and_deduplicated_supplementary_groups() {
    let root = accounts();
    // The primary gid comes first. 1000 (staff) and 999 (dup) are not repeated.
    assert_eq!(
        identity(root.path(), "app").unwrap(),
        (1000, 1000, "/home/app".into(), vec![1000, 999, 10])
    );
    assert_eq!(
        identity(root.path(), "svc").unwrap(),
        (1001, 1001, "/srv".into(), vec![1001, 999, 10])
    );
    assert_eq!(
        identity(root.path(), "root").unwrap(),
        (0, 0, "/root".into(), vec![0])
    );
}

#[test]
fn numeric_user_uses_a_matching_passwd_record() {
    let root = accounts();
    assert_eq!(
        identity(root.path(), "1000").unwrap(),
        (1000, 1000, "/home/app".into(), vec![1000, 999, 10])
    );
}

#[test]
fn numeric_user_without_record_gets_gid_zero_and_slash_home() {
    let root = accounts();
    assert_eq!(
        identity(root.path(), "4242").unwrap(),
        (4242, 0, "/".into(), vec![0])
    );
    assert_eq!(
        identity(root.path(), "4242:4343").unwrap(),
        (4242, 4343, "/".into(), vec![4343])
    );
    // Without any account files at all.
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(
        identity(empty.path(), "0").unwrap(),
        (0, 0, "/root".into(), vec![0])
    );
}

#[test]
fn explicit_group_replaces_primary_and_drops_memberships() {
    let root = accounts();
    assert_eq!(
        identity(root.path(), "app:wheel").unwrap(),
        (1000, 10, "/home/app".into(), vec![10])
    );
    assert_eq!(
        identity(root.path(), "app:77").unwrap(),
        (1000, 77, "/home/app".into(), vec![77])
    );
    // An empty group keeps the passwd group and the memberships.
    assert_eq!(
        identity(root.path(), "app:").unwrap(),
        (1000, 1000, "/home/app".into(), vec![1000, 999, 10])
    );
}

#[test]
fn unknown_user_or_group_is_an_error() {
    let root = accounts();
    assert_err(identity(root.path(), "ghost"), "unknown user ghost");
    assert_err(identity(root.path(), "app:ghosts"), "unknown group ghosts");
    // A truncated record has no uid field.
    assert_err(identity(root.path(), "short"), "unknown user short");
}

#[test]
fn account_files_are_resolved_inside_the_root() {
    let sandbox = Sandbox::new();
    let host = sandbox.scratch("host");
    fs::write(host.join("passwd"), "evil:x:0:0::/:/bin/sh\n").unwrap();
    fs::create_dir(sandbox.root.join("etc")).unwrap();
    // Both links reach the host file when followed outside the root.
    for target in [
        host.join("passwd"),
        Path::new("../../scratch-host/passwd").into(),
    ] {
        let link = sandbox.root.join("etc/passwd");
        let _ = fs::remove_file(&link);
        symlink(&target, &link).unwrap();
        assert_eq!(
            fs::read_to_string(&link).unwrap(),
            "evil:x:0:0::/:/bin/sh\n"
        );
        assert_err(identity(&sandbox.root, "evil"), "unknown user evil");
    }
}

#[test]
fn oversized_account_files_are_refused() {
    let root = accounts();
    let file = fs::File::options()
        .write(true)
        .open(root.path().join("etc/passwd"))
        .unwrap();
    file.set_len(16 * 1024 * 1024).unwrap();
    assert_err(identity(root.path(), "app"), "oversized account file");
    let root = accounts();
    let file = fs::File::options()
        .write(true)
        .open(root.path().join("etc/group"))
        .unwrap();
    file.set_len(16 * 1024 * 1024).unwrap();
    assert_err(identity(root.path(), "app"), "oversized group file");
}

// ------------------------------------------------------------- environment

#[test]
fn environment_prefers_env_over_proxies_and_fills_home_and_path() {
    let mut r = run(&["true"]);
    r.env.insert("HTTP_PROXY".into(), "http://env".into());
    r.env.insert("TERM".into(), "dumb".into());
    r.proxy_env
        .insert("HTTP_PROXY".into(), "http://argument".into());
    r.proxy_env.insert("no_proxy".into(), "localhost".into());
    let env = environment(&r, "/home/app".into());
    assert_eq!(
        env.into_iter().collect::<Vec<_>>(),
        [
            ("HOME", "/home/app"),
            ("HTTP_PROXY", "http://env"),
            (
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
            ),
            ("TERM", "dumb"),
            ("no_proxy", "localhost"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
    );
}

#[test]
fn environment_keeps_explicit_home_and_path() {
    let mut r = run(&["true"]);
    r.env.insert("HOME".into(), "/custom".into());
    r.env.insert("PATH".into(), "/opt/bin".into());
    let env = environment(&r, "/root".into());
    assert_eq!(env["HOME"], "/custom");
    assert_eq!(env["PATH"], "/opt/bin");
    assert_eq!(env.len(), 2);
}

// -------------------------------------------------------------------- spec

struct Spec {
    _dirs: [tempfile::TempDir; 3],
    bundle: PathBuf,
    private: PathBuf,
    config: Value,
}

fn spec_of(r: &Run) -> Spec {
    let root = accounts();
    let bundle = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir().unwrap();
    let config = spec(root.path(), bundle.path(), private.path(), r).unwrap();
    Spec {
        bundle: bundle.path().to_owned(),
        private: private.path().to_owned(),
        config,
        _dirs: [root, bundle, private],
    }
}

fn mount<'a>(config: &'a Value, destination: &str) -> &'a Value {
    let found: Vec<_> = config["mounts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["destination"] == destination)
        .collect();
    assert_eq!(found.len(), 1, "{destination} in {:#}", config["mounts"]);
    found[0]
}

fn has_mount(config: &Value, destination: &str) -> bool {
    config["mounts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["destination"] == destination)
}

fn names(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect()
}

#[test]
fn spec_process_uses_image_identity_environment_and_cwd() {
    let mut r = run(&["/bin/sh", "-c", "id"]);
    r.user = "app".into();
    r.cwd = "/work dir".into();
    r.env.insert("TERM".into(), "dumb".into());
    r.resources.limits = vec![json!({"type":"RLIMIT_NOFILE","soft":10,"hard":20})];
    let s = spec_of(&r);
    let p = &s.config["process"];
    assert_eq!(p["args"], json!(["/bin/sh", "-c", "id"]));
    assert_eq!(p["cwd"], "/work dir");
    assert_eq!(p["terminal"], false);
    assert_eq!(
        p["user"],
        json!({"uid":1000,"gid":1000,"additionalGids":[1000,999,10]})
    );
    assert_eq!(
        names(&p["env"]),
        [
            "HOME=/home/app",
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            "TERM=dumb"
        ]
    );
    assert_eq!(p["noNewPrivileges"], true);
    assert_eq!(
        p["rlimits"],
        json!([{"type":"RLIMIT_NOFILE","soft":10,"hard":20}])
    );
    assert_eq!(s.config["hostname"], "buildkitsandbox");
    assert_eq!(s.config["root"]["readonly"], false);
}

#[test]
fn spec_unknown_user_fails_before_writing_anything() {
    let mut r = run(&["true"]);
    r.user = "ghost".into();
    r.script = Some("echo hi".into());
    let root = accounts();
    let bundle = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir().unwrap();
    assert_err(
        spec(root.path(), bundle.path(), private.path(), &r),
        "unknown user ghost",
    );
    assert_eq!(fs::read_dir(private.path()).unwrap().count(), 0);
}

#[test]
fn spec_isolates_network_only_for_network_none() {
    let namespaces = |network: &str| {
        let mut r = run(&["true"]);
        r.network = network.into();
        let s = spec_of(&r);
        s.config["linux"]["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["type"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(namespaces("default"), ["pid", "mount", "ipc", "uts"]);
    assert_eq!(namespaces("host"), ["pid", "mount", "ipc", "uts"]);
    assert_eq!(
        namespaces("none"),
        ["pid", "mount", "ipc", "uts", "network"]
    );
}

#[test]
fn spec_network_none_gets_an_empty_resolv_conf() {
    let mut r = run(&["true"]);
    r.network = "none".into();
    let s = spec_of(&r);
    let resolv = mount(&s.config, "/etc/resolv.conf");
    assert_eq!(resolv["source"], json!(s.bundle.join("empty-resolv.conf")));
    assert!(!s.private.join("resolv.conf").exists());
}

#[test]
fn spec_default_network_gets_a_private_copy_of_the_host_resolv_conf() {
    let s = spec_of(&run(&["true"]));
    let resolv = mount(&s.config, "/etc/resolv.conf");
    assert_eq!(resolv["source"], json!(s.private.join("resolv.conf")));
    assert_eq!(
        fs::read(s.private.join("resolv.conf")).unwrap(),
        fs::read("/etc/resolv.conf").unwrap()
    );
    assert_eq!(
        resolv["options"],
        json!(["bind", "ro", "nodev", "nosuid", "noexec"])
    );
}

#[test]
fn spec_shares_default_hosts_and_writes_custom_hosts_privately() {
    let s = spec_of(&run(&["true"]));
    assert_eq!(
        mount(&s.config, "/etc/hosts")["source"],
        json!(s.bundle.join("hosts"))
    );
    assert!(!s.private.join("hosts").exists());
    assert_eq!(
        mount(&s.config, "/etc/hostname")["source"],
        json!(s.bundle.join("hostname"))
    );

    let mut r = run(&["true"]);
    r.resources.hosts.push_str("10.0.0.1 db\n");
    let s = spec_of(&r);
    assert_eq!(
        mount(&s.config, "/etc/hosts")["source"],
        json!(s.private.join("hosts"))
    );
    assert_eq!(
        fs::read_to_string(s.private.join("hosts")).unwrap(),
        format!(
            "{}10.0.0.1 db\n",
            std::str::from_utf8(DEFAULT_HOSTS).unwrap()
        )
    );
}

#[test]
fn spec_script_is_a_read_only_non_executable_private_file() {
    let mut r = run(&["/bin/sh", SCRIPT]);
    r.script = Some("#!/bin/sh\necho hi\n".into());
    let s = spec_of(&r);
    let path = s.private.join("script");
    assert_eq!(fs::read_to_string(&path).unwrap(), "#!/bin/sh\necho hi\n");
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o444);
    let m = mount(&s.config, SCRIPT);
    assert_eq!(m["source"], json!(path));
    assert_eq!(
        m["options"],
        json!(["bind", "ro", "nodev", "nosuid", "noexec"])
    );

    let s = spec_of(&run(&["true"]));
    assert!(!has_mount(&s.config, SCRIPT));
    assert!(!s.private.join("script").exists());
}

#[test]
fn spec_kernel_filesystems_are_restricted() {
    let s = spec_of(&run(&["true"]));
    assert_eq!(
        mount(&s.config, "/proc")["options"],
        json!(["nosuid", "noexec", "nodev"])
    );
    assert_eq!(
        mount(&s.config, "/dev/shm")["options"],
        json!(["nosuid", "nodev", "noexec", "mode=1777", "size=67108864"])
    );
    assert_eq!(
        mount(&s.config, "/dev/pts")["options"],
        json!([
            "nosuid",
            "noexec",
            "newinstance",
            "ptmxmode=0666",
            "mode=0620"
        ])
    );
    // Either the host /sys or a skeleton of it, never writable.
    assert_eq!(
        mount(&s.config, "/sys")["options"],
        json!(["bind", "ro", "nodev", "nosuid", "noexec"])
    );
    for m in s.config["mounts"].as_array().unwrap() {
        if m["type"] == "bind" {
            assert!(names(&m["options"]).contains(&"ro"), "{m}");
        }
    }
    let masked = names(&s.config["linux"]["maskedPaths"]);
    for path in [
        "/proc/kcore",
        "/proc/keys",
        "/sys/firmware",
        "/proc/timer_list",
    ] {
        assert!(masked.contains(&path), "{path}");
    }
    let readonly = names(&s.config["linux"]["readonlyPaths"]);
    for path in ["/proc/sys", "/proc/sysrq-trigger", "/proc/irq", "/proc/bus"] {
        assert!(readonly.contains(&path), "{path}");
    }
}

#[test]
fn spec_capabilities_are_bounded_and_only_effective_for_root() {
    const DEFAULT: &[&str] = &[
        "CAP_CHOWN",
        "CAP_MKNOD",
        "CAP_NET_RAW",
        "CAP_DAC_OVERRIDE",
        "CAP_FOWNER",
        "CAP_FSETID",
        "CAP_KILL",
        "CAP_SETGID",
        "CAP_SETUID",
        "CAP_SETPCAP",
        "CAP_NET_BIND_SERVICE",
        "CAP_SYS_CHROOT",
        "CAP_SETFCAP",
        "CAP_AUDIT_WRITE",
    ];
    const INSECURE: &[&str] = &[
        "CAP_SYS_ADMIN",
        "CAP_NET_ADMIN",
        "CAP_SYS_PTRACE",
        "CAP_SYS_RESOURCE",
        "CAP_DAC_READ_SEARCH",
    ];
    let caps = |user: &str, insecure: bool| {
        let mut r = run(&["true"]);
        r.user = user.into();
        r.resources.insecure = insecure;
        spec_of(&r).config["process"]["capabilities"].clone()
    };
    let root = caps("", false);
    let bounding = names(&root["bounding"]);
    assert!(bounding.iter().all(|c| DEFAULT.contains(c)), "{bounding:?}");
    assert_eq!(root["effective"], root["bounding"]);
    assert_eq!(root["permitted"], root["bounding"]);

    let user = caps("app", false);
    assert_eq!(user["bounding"], root["bounding"]);
    assert_eq!(user["effective"], json!([]));
    assert_eq!(user["permitted"], json!([]));

    let insecure = caps("", true);
    let extended = names(&insecure["bounding"]);
    assert!(bounding.iter().all(|c| extended.contains(c)));
    assert!(
        extended
            .iter()
            .all(|c| DEFAULT.contains(c) || INSECURE.contains(c)),
        "{extended:?}"
    );
}

#[test]
fn spec_seccomp_and_cgroups_appear_only_when_requested() {
    let s = spec_of(&run(&["true"]));
    assert!(s.config["linux"].get("seccomp").is_none());
    assert!(s.config["linux"].get("resources").is_none());
    assert!(s.config["linux"].get("cgroupsPath").is_none());

    let mut r = run(&["true"]);
    let profile = json!({"defaultAction":"SCMP_ACT_ERRNO","syscalls":[]});
    r.resources.seccomp = Some(profile.clone());
    r.resources
        .cgroups
        .insert("memory".into(), json!({"limit": 1048576}));
    let s = spec_of(&r);
    assert_eq!(s.config["linux"]["seccomp"], profile);
    assert_eq!(
        s.config["linux"]["resources"],
        json!({"memory":{"limit":1048576}})
    );
    let path = s.config["linux"]["cgroupsPath"].as_str().unwrap();
    assert!(
        path.ends_with(&format!("flashbake-{}", std::process::id())),
        "{path}"
    );
}

#[test]
fn spec_binds_requested_device_nodes() {
    let mut r = run(&["true"]);
    r.resources.devices = vec![crate::resources::Device {
        name: "/dev/null".into(),
        required: true,
    }];
    let s = spec_of(&r);
    assert_eq!(
        mount(&s.config, "/dev/null"),
        &json!({"destination":"/dev/null","type":"bind","source":"/dev/null",
            "options":["bind","nosuid","noexec"]})
    );
}

#[test]
fn emulator_leaves_a_native_command_unchanged() {
    let image = Image::empty(&crate::platform::Platform::host().unwrap());
    let mut config = json!({"mounts":[],"process":{"args":["sh"],"env":[],"cwd":"/"}});
    let before = config.clone();
    emulator(&mut config, &image, Path::new("/nonexistent")).unwrap();
    assert_eq!(config, before);
}

// ------------------------------------------------------------ upper diffs

fn is_excluded_cases() -> Vec<(&'static str, bool)> {
    vec![
        ("mnt/cache", true),
        ("mnt/cache/x", true),
        ("mnt", false),
        ("mnt/cached", false),
        ("sys", true),
        ("dev/null", true),
        ("proc/1", true),
        ("devices", false),
        ("etc/hosts", true),
        ("etc/resolv.conf", true),
        ("etc/hostname", true),
        ("etc/hosts.allow", false),
        ("etc", false),
    ]
}

#[test]
fn excluded_paths_cover_mounts_kernel_trees_and_runtime_files() {
    let excluded = [PathBuf::from("mnt/cache")];
    for (path, expected) in is_excluded_cases() {
        assert_eq!(is_excluded(&excluded, Path::new(path)), expected, "{path}");
    }
}

#[test]
fn lower_dirs_follow_overlay_precedence() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|n| tmp.path().join(n));
    for l in [&a, &b, &c] {
        fs::create_dir_all(l.join("d")).unwrap();
    }
    let parents = vec![a.clone(), b.clone(), c.clone()];
    let name = std::ffi::OsStr::new("d");
    assert_eq!(
        lower_dirs(&parents, name),
        [a.join("d"), b.join("d"), c.join("d")]
    );
    // A missing entry is skipped, a whiteout-parent marker is transparent.
    fs::remove_dir(b.join("d")).unwrap();
    xattr::set(a.join("d"), "user.overlay.opaque", b"x").unwrap();
    assert_eq!(lower_dirs(&parents, name), [a.join("d"), c.join("d")]);
    // An opaque directory hides everything below it.
    xattr::set(a.join("d"), "user.overlay.opaque", b"y").unwrap();
    assert_eq!(lower_dirs(&parents, name), [a.join("d")]);
    // A file or symlink masks older directories of the same name.
    fs::remove_dir(a.join("d")).unwrap();
    fs::write(a.join("d"), "").unwrap();
    assert!(lower_dirs(&parents, name).is_empty());
    fs::remove_file(a.join("d")).unwrap();
    symlink(c.join("d"), a.join("d")).unwrap();
    assert!(lower_dirs(&parents, name).is_empty());
}

#[test]
fn same_contents_compares_every_byte_and_the_length() {
    let tmp = tempfile::tempdir().unwrap();
    let write = |name: &str, data: &[u8]| {
        let p = tmp.path().join(name);
        fs::write(&p, data).unwrap();
        p
    };
    let big = vec![7u8; 200 * 1024];
    let mut changed = big.clone();
    *changed.last_mut().unwrap() = 8;
    let a = write("a", &big);
    let b = write("b", &big);
    let c = write("c", &changed);
    let short = write("short", &big[..1000]);
    assert!(same_contents(&a, &b).unwrap());
    assert!(!same_contents(&a, &c).unwrap());
    assert!(!same_contents(&short, &a).unwrap());
    // The caller treats this error as "changed".
    assert!(same_contents(&a, &short).is_err());
}

#[test]
fn normalize_strips_overlay_attributes_and_resets_file_times() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("f");
    fs::write(&file, "x").unwrap();
    xattr::set(&file, "user.overlay.origin", b"o").unwrap();
    normalize(&file, &fs::symlink_metadata(&file).unwrap(), false).unwrap();
    assert_eq!(xattr::list(&file).unwrap().count(), 0);
    assert_eq!(mtime(&file), (1, 0));

    let link = tmp.path().join("l");
    symlink("f", &link).unwrap();
    normalize(&link, &fs::symlink_metadata(&link).unwrap(), false).unwrap();
    assert_eq!(mtime(&link), (1, 0));

    let dir = tmp.path().join("d");
    fs::create_dir(&dir).unwrap();
    let before = mtime(&dir);
    xattr::set(&dir, "user.overlay.opaque", b"y").unwrap();
    normalize(&dir, &fs::symlink_metadata(&dir).unwrap(), true).unwrap();
    assert_eq!(
        xattr::get(&dir, "user.overlay.opaque").unwrap().as_deref(),
        Some(&b"y"[..])
    );
    assert_eq!(mtime(&dir), before);
    normalize(&dir, &fs::symlink_metadata(&dir).unwrap(), false).unwrap();
    assert_eq!(xattr::get(&dir, "user.overlay.opaque").unwrap(), None);
}

#[test]
fn normalize_refuses_entries_a_reused_upper_cannot_reproduce() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("f");
    fs::write(&file, "x").unwrap();
    xattr::set(&file, "user.mime_type", b"text/plain").unwrap();
    assert_err(
        normalize(&file, &fs::symlink_metadata(&file).unwrap(), false),
        "extended attributes",
    );

    let linked = tmp.path().join("linked");
    fs::write(&linked, "x").unwrap();
    fs::hard_link(&linked, tmp.path().join("alias")).unwrap();
    assert_err(
        normalize(&linked, &fs::symlink_metadata(&linked).unwrap(), false),
        "non-reusable upper entry",
    );

    let fifo = tmp.path().join("fifo");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o644)).unwrap();
    assert_err(
        normalize(&fifo, &fs::symlink_metadata(&fifo).unwrap(), false),
        "non-reusable upper entry",
    );
}

struct Layers {
    tmp: tempfile::TempDir,
    upper: PathBuf,
}

impl Layers {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let upper = tmp.path().join("upper");
        fs::create_dir(&upper).unwrap();
        Self { tmp, upper }
    }
    fn lower(&self, n: usize) -> PathBuf {
        let path = self.tmp.path().join(format!("lower{n}"));
        fs::create_dir_all(&path).unwrap();
        path
    }
    fn write(&self, base: &Path, rel: &str, data: &str) -> PathBuf {
        let path = base.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        path
    }
    /// What OverlayFS leaves after an open for writing that changed nothing.
    fn copy_up(&self, lower: &Path, rel: &str) -> PathBuf {
        let src = lower.join(rel);
        let dst = self.upper.join(rel);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::copy(&src, &dst).unwrap();
        let modified = fs::metadata(&src).unwrap().modified().unwrap();
        fs::File::options()
            .write(true)
            .open(&dst)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        dst
    }
    fn diff(&self, lowers: &[PathBuf], excluded: &[&str], reuse: bool) -> (Vec<String>, bool) {
        let excluded: Vec<_> = excluded.iter().map(PathBuf::from).collect();
        let (items, reusable) = diff(&self.upper, lowers, &excluded, reuse).unwrap();
        let (_dir, store) = new_store();
        let layer = commit(&store, items, &run(&["true"])).unwrap();
        (entries(&store, &layer), reusable)
    }
}

#[test]
fn diff_omits_unchanged_copy_ups_and_keeps_real_changes() {
    let l = Layers::new();
    let lower = l.lower(0);
    l.write(&lower, "etc/passwd", "root:x:0:0");
    l.write(&lower, "usr/bin/tool", "v1");
    l.copy_up(&lower, "etc/passwd");
    // Same size, mode and time, different bytes.
    let tool = l.copy_up(&lower, "usr/bin/tool");
    let modified = fs::metadata(&tool).unwrap().modified().unwrap();
    fs::write(&tool, "v2").unwrap();
    fs::File::options()
        .write(true)
        .open(&tool)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    l.write(&l.upper, "etc/new", "n");
    let (paths, _) = l.diff(&[lower], &[], false);
    assert_eq!(paths, ["etc", "etc/new", "usr", "usr/bin", "usr/bin/tool"]);
    // Without reuse the upper is left untouched.
    assert!(l.upper.join("etc/passwd").exists());
}

#[test]
fn diff_removes_unchanged_copy_ups_from_a_reusable_upper() {
    let l = Layers::new();
    let lower = l.lower(0);
    l.write(&lower, "etc/passwd", "root:x:0:0");
    l.copy_up(&lower, "etc/passwd");
    let new = l.write(&l.upper, "etc/new", "n");
    let (paths, _) = l.diff(&[lower], &[], true);
    assert_eq!(paths, ["etc", "etc/new"]);
    assert!(!l.upper.join("etc/passwd").exists());
    // A reused upper must match a tar extraction, which has no mtime.
    assert_eq!(mtime(&new), (1, 0));
}

#[test]
fn diff_keeps_a_copy_up_whose_metadata_changed() {
    let l = Layers::new();
    let lower = l.lower(0);
    l.write(&lower, "bin/tool", "same");
    let tool = l.copy_up(&lower, "bin/tool");
    let modified = fs::metadata(&tool).unwrap().modified().unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    fs::File::options()
        .write(true)
        .open(&tool)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let (paths, _) = l.diff(&[lower], &[], false);
    assert_eq!(paths, ["bin", "bin/tool"]);
}

#[test]
fn diff_keeps_new_hard_linked_files_as_one_body_and_a_link() {
    let l = Layers::new();
    let lower = l.lower(0);
    let a = l.write(&l.upper, "a", "data");
    fs::hard_link(&a, l.upper.join("b")).unwrap();
    let (paths, _) = l.diff(&[lower], &[], false);
    assert_eq!(paths, ["a", "b => a"]);
}

/// BuildKit leaves out the unchanged copy-up, so the new name of a lower
/// file is a full copy rather than a link to a body absent from the layer.
#[test]
fn diff_writes_a_new_link_to_an_unchanged_lower_file_as_a_copy() {
    let l = Layers::new();
    let lower = l.lower(0);
    l.write(&lower, "a", "data");
    let a = l.copy_up(&lower, "a");
    fs::hard_link(&a, l.upper.join("b")).unwrap();
    let (paths, _) = l.diff(&[lower], &[], false);
    assert_eq!(paths, ["b"]);
}

#[test]
fn diff_does_not_mistake_an_empty_file_for_a_lower_whiteout() {
    let l = Layers::new();
    let lower = l.lower(0);
    let marker = l.write(&lower, "gone", "");
    xattr::set(&marker, "user.overlay.whiteout", b"y").unwrap();
    // The command recreated "gone" as an empty file with identical metadata.
    let recreated = l.write(&l.upper, "gone", "");
    let modified = fs::metadata(&marker).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&recreated)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let (paths, _) = l.diff(&[lower], &[], false);
    assert_eq!(paths, ["gone"]);
}

#[test]
fn diff_does_not_compare_below_an_opaque_upper_directory() {
    let l = Layers::new();
    let lower = l.lower(0);
    l.write(&lower, "opt/keep", "k");
    l.copy_up(&lower, "opt/keep");
    xattr::set(l.upper.join("opt"), "user.overlay.opaque", b"y").unwrap();
    let (paths, _) = l.diff(&[lower], &[], false);
    assert_eq!(paths, ["opt", "opt/.wh..wh..opq", "opt/keep"]);
}

#[test]
fn diff_compares_copy_ups_with_the_visible_lower_only() {
    // An opaque lower directory hides the identical file below it.
    let l = Layers::new();
    let (top, bottom) = (l.lower(0), l.lower(1));
    fs::create_dir(top.join("d")).unwrap();
    xattr::set(top.join("d"), "user.overlay.opaque", b"y").unwrap();
    l.write(&bottom, "d/f", "f");
    l.copy_up(&bottom, "d/f");
    let (paths, _) = l.diff(&[top, bottom], &[], false);
    assert_eq!(paths, ["d", "d/f"]);

    // A whiteout-parent marker does not.
    let l = Layers::new();
    let (top, bottom) = (l.lower(0), l.lower(1));
    fs::create_dir(top.join("d")).unwrap();
    xattr::set(top.join("d"), "user.overlay.opaque", b"x").unwrap();
    l.write(&bottom, "d/f", "f");
    l.copy_up(&bottom, "d/f");
    let (paths, _) = l.diff(&[top, bottom], &[], false);
    assert_eq!(paths, ["d"]);

    // A file in a newer layer masks an older directory.
    let l = Layers::new();
    let (top, bottom) = (l.lower(0), l.lower(1));
    l.write(&top, "d", "file");
    l.write(&bottom, "d/f", "f");
    l.copy_up(&bottom, "d/f");
    let (paths, _) = l.diff(&[top, bottom], &[], false);
    assert_eq!(paths, ["d", "d/f"]);
}

#[test]
fn diff_skips_mounts_runtime_files_kernel_trees_and_sockets() {
    let l = Layers::new();
    let lower = l.lower(0);
    fs::create_dir(lower.join("mnt")).unwrap();
    for rel in [
        "mnt/cache/data",
        "mnt/other",
        "etc/hosts",
        "etc/resolv.conf",
        "etc/hostname",
        "etc/motd",
        "dev/x",
        "proc/x",
        "sys/x",
    ] {
        l.write(&l.upper, rel, "x");
    }
    let _socket = UnixListener::bind(l.upper.join("etc/agent.sock")).unwrap();
    let (paths, _) = l.diff(&[lower], &["mnt/cache"], false);
    assert_eq!(paths, ["etc", "etc/motd", "mnt", "mnt/other"]);
}

#[test]
fn diff_omits_mount_ancestors_that_crun_created() {
    let l = Layers::new();
    let lower = l.lower(0);
    l.write(&l.upper, "mnt/cache/data", "x");
    l.write(&l.upper, "mnt/other", "x");
    let (paths, reusable) = l.diff(&[lower], &["mnt/cache"], true);
    // "mnt" did not exist below: it is not part of the layer, its genuine
    // contents are, and the upper no longer matches the layer.
    assert_eq!(paths, ["mnt/other"]);
    assert!(!reusable);
}

#[test]
fn diff_refuses_reserved_whiteout_names() {
    let l = Layers::new();
    l.write(&l.upper, "etc/.wh.passwd", "");
    assert_err(
        diff(&l.upper, &[], &[], false),
        "reserved OCI whiteout name",
    );
}

#[test]
fn diff_marks_an_upper_with_foreign_attributes_not_reusable() {
    let l = Layers::new();
    let file = l.write(&l.upper, "f", "x");
    xattr::set(&file, "user.custom", b"v").unwrap();
    let (paths, reusable) = l.diff(&[], &[], true);
    assert_eq!(paths, ["f"]);
    assert!(!reusable);
}

#[test]
fn commit_writes_items_into_a_stored_layer_with_matching_diff_id() {
    let l = Layers::new();
    l.write(&l.upper, "app/main", "hello");
    let (items, _) = diff(&l.upper, &[], &[], false).unwrap();
    let (_dir, store) = new_store();
    let layer = commit(&store, items, &run(&["true"])).unwrap();
    assert!(store.has(&layer.blob).unwrap());
    assert_eq!(layer.blob.media_type, LAYER);
    assert_eq!(layer.diff_id, layer.blob.digest);
    let mut gzip = run(&["true"]);
    gzip.gzip_level = Some(1);
    let (items, _) = diff(&l.upper, &[], &[], false).unwrap();
    let compressed = commit(&store, items, &gzip).unwrap();
    assert_eq!(compressed.blob.media_type, format!("{LAYER}+gzip"));
    assert_eq!(compressed.diff_id, layer.diff_id);
    assert_eq!(entries(&store, &compressed), ["app", "app/main"]);
}

// --------------------------------------------------------------- overlay

#[test]
fn overlay_refuses_more_layers_than_one_mount_option_page() {
    let tmp = tempfile::tempdir().unwrap();
    let lowers: Vec<_> = (0..1000)
        .map(|i| PathBuf::from(format!("/nonexistent/layer-{i}")))
        .collect();
    let cwd = std::env::current_dir().unwrap();
    assert_err(
        overlay(tmp.path(), &lowers, true),
        "too many distinct layers for OverlayFS",
    );
    assert_eq!(std::env::current_dir().unwrap(), cwd);
    // Long lists were given short aliases before measuring.
    assert_eq!(fs::read_link(tmp.path().join("l0")).unwrap(), lowers[0]);
    assert_eq!(fs::read_link(tmp.path().join("l999")).unwrap(), lowers[999]);
    for dir in ["rootfs", "upper", "overlay-work"] {
        assert!(tmp.path().join(dir).is_dir(), "{dir}");
    }
}

// ------------------------------------------------------------- snapshots

fn tar_layer(store: &Store, build: impl FnOnce(&mut RawTar)) -> Descriptor {
    store.put(LAYER, &RawTar::build(build)).unwrap()
}

#[test]
fn snapshot_extracts_a_layer_once_into_the_store() {
    let (_dir, store) = new_store();
    let d = tar_layer(&store, |t| {
        t.file("hello", b"world");
    });
    let path = snapshot(&store, &d, None).unwrap();
    assert_eq!(
        path,
        store.root.join("snapshots").join(d.snapshot_id().unwrap())
    );
    assert_eq!(fs::read(path.join("hello")).unwrap(), b"world");
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o755);
    // An existing snapshot is reused, never extracted again.
    fs::write(path.join("marker"), "").unwrap();
    assert_eq!(snapshot(&store, &d, None).unwrap(), path);
    assert!(path.join("marker").exists());
}

#[test]
fn snapshot_prefers_disk_then_memory_then_extracts_into_memory() {
    let (_dir, store) = new_store();
    let memory = tmpfs();
    let memory = memory.path();
    let d = tar_layer(&store, |t| {
        t.file("hello", b"world");
    });
    let id = d.snapshot_id().unwrap();
    let path = snapshot(&store, &d, Some(memory)).unwrap();
    assert_eq!(path, memory.join(&id));
    assert_eq!(fs::read(path.join("hello")).unwrap(), b"world");
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o755);
    assert!(!store.root.join("snapshots").join(&id).exists());
    fs::write(path.join("marker"), "").unwrap();
    assert_eq!(snapshot(&store, &d, Some(memory)).unwrap(), path);
    assert!(path.join("marker").exists());
    let disk = snapshot(&store, &d, None).unwrap();
    assert_eq!(snapshot(&store, &d, Some(memory)).unwrap(), disk);
}

#[test]
fn snapshot_of_a_corrupt_layer_leaves_nothing_behind() {
    let (_dir, store) = new_store();
    let d = store.put(LAYER, &[0xff; 1536]).unwrap();
    let id = d.snapshot_id().unwrap();
    assert_err(
        snapshot(&store, &d, None),
        &format!("unpacking {}", d.digest),
    );
    assert!(!store.root.join("snapshots").join(&id).exists());
    assert_eq!(fs::read_dir(store.root.join("work")).unwrap().count(), 0);

    let memory = tmpfs();
    let memory = memory.path();
    assert_err(snapshot(&store, &d, Some(memory)), "in tmpfs");
    assert_eq!(fs::read_dir(memory).unwrap().count(), 0);
}

#[test]
fn fits_estimates_the_expanded_size_against_free_space() {
    let (_dir, store) = new_store();
    let dir = tmpfs();
    let stat = nix::sys::statvfs::statvfs(dir.path()).unwrap();
    let available = stat.blocks_available() * stat.fragment_size();
    let fake = |media: &str, size: u64| Descriptor {
        media_type: media.into(),
        digest: format!("sha256:{}", "0".repeat(64)),
        size,
        extra: Default::default(),
    };
    assert!(!fits(&store, &fake(LAYER, u64::MAX), dir.path()).unwrap());
    // Wide margins: other tests may write to the same filesystem meanwhile.
    assert!(fits(&store, &fake(LAYER, available / 4), dir.path()).unwrap());
    let zstd = format!("{LAYER}+zstd");
    assert!(!fits(&store, &fake(&zstd, available / 4 + 1), dir.path()).unwrap());
}

#[test]
fn bundle_writes_runtime_files_once_in_the_retained_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let snapshots = Snapshots {
        base_layers: 0,
        ephemeral: None,
        retained: tmp.path(),
    };
    let dir = snapshots.bundle().unwrap();
    assert_eq!(dir, tmp.path());
    assert_eq!(fs::read(dir.join("hosts")).unwrap(), DEFAULT_HOSTS);
    assert_eq!(
        fs::read(dir.join("hostname")).unwrap(),
        b"buildkitsandbox\n"
    );
    assert_eq!(fs::read(dir.join("empty-resolv.conf")).unwrap(), b"");
    assert!(dir.join("runtime").is_dir());
    fs::write(dir.join("hosts"), "changed").unwrap();
    snapshots.bundle().unwrap();
    assert_eq!(fs::read(dir.join("hosts")).unwrap(), b"changed");

    let memory = tmpfs();
    let snapshots = Snapshots {
        base_layers: 0,
        ephemeral: Some(memory.path()),
        retained: tmp.path(),
    };
    assert_eq!(snapshots.bundle().unwrap(), memory.path());
    assert!(memory.path().join("runtime").is_dir());
}

fn image_of(layers: &[&Descriptor]) -> Image {
    let mut image = Image::empty(&crate::platform::Platform::host().unwrap());
    for d in layers {
        image.append(&Layer {
            blob: (*d).clone(),
            diff_id: d.digest.clone(),
        });
    }
    image
}

#[test]
fn prepare_lists_lowers_top_first_and_skips_shadowed_duplicates() {
    let (dir, store) = new_store();
    let retained = dir.path().join("retained");
    fs::create_dir(&retained).unwrap();
    let a = tar_layer(&store, |t| {
        t.file("a", b"a");
    });
    let b = tar_layer(&store, |t| {
        t.file("b", b"b");
    });
    let snapshots = Snapshots {
        base_layers: 0,
        ephemeral: None,
        retained: &retained,
    };
    let paths = snapshots.prepare(&store, &image_of(&[&a, &b, &a])).unwrap();
    let disk = |d: &Descriptor| store.root.join("snapshots").join(d.snapshot_id().unwrap());
    assert_eq!(paths, [disk(&a), disk(&b)]);
    assert!(disk(&a).join("a").is_file() && disk(&b).join("b").is_file());
}

#[test]
fn prepare_flattens_a_small_deletion_only_base_layer_privately() {
    let (dir, store) = new_store();
    let retained = dir.path().join("retained");
    fs::create_dir(&retained).unwrap();
    let base = tar_layer(&store, |t| {
        t.file("keep", b"k").file("gone", b"g");
    });
    let deletion = tar_layer(&store, |t| {
        t.file(".wh.gone", b"");
    });
    let top = tar_layer(&store, |t| {
        t.file("top", b"t");
    });
    let image = image_of(&[&base, &deletion, &top]);
    let snapshots = Snapshots {
        base_layers: 2,
        ephemeral: None,
        retained: &retained,
    };
    let paths = snapshots.prepare(&store, &image).unwrap();
    let merged = retained.join(format!("merged-{}", key(&image.layers[..2]).unwrap()));
    let disk = |d: &Descriptor| store.root.join("snapshots").join(d.snapshot_id().unwrap());
    assert_eq!(paths, [disk(&top), merged.clone()]);
    assert!(merged.join("keep").is_file());
    assert!(!merged.join("gone").exists());
    // Shared snapshots of the base layers are never created or changed.
    assert!(!disk(&base).exists() && !disk(&deletion).exists());
    fs::write(merged.join("marker"), "").unwrap();
    assert_eq!(snapshots.prepare(&store, &image).unwrap(), paths);
    assert!(merged.join("marker").exists());

    // Above the base, the same layer is an ordinary lower.
    let snapshots = Snapshots {
        base_layers: 0,
        ephemeral: None,
        retained: &retained,
    };
    let paths = snapshots.prepare(&store, &image).unwrap();
    assert_eq!(paths, [disk(&top), disk(&deletion), disk(&base)]);
}

// ------------------------------------------------- speculative transfers

fn speculate(
    store: &Store,
    d: &Descriptor,
    memory: Option<&Path>,
    input: &[u8],
) -> (String, usize) {
    let mut reader = input;
    let mut out = Vec::new();
    receive_layer(store, d, memory, &mut reader, &mut out).unwrap();
    (String::from_utf8(out).unwrap(), input.len() - reader.len())
}

#[test]
fn receive_layer_declines_without_memory_or_with_an_existing_snapshot() {
    let (_dir, store) = new_store();
    let d = tar_layer(&store, |t| {
        t.file("f", b"x");
    });
    let mut input = store.read(&d).unwrap();
    input.push(1);
    assert_eq!(speculate(&store, &d, None, &input), ("false\n".into(), 0));

    let memory = tmpfs();
    let memory = memory.path();
    fs::create_dir(memory.join(d.snapshot_id().unwrap())).unwrap();
    assert_eq!(
        speculate(&store, &d, Some(memory), &input),
        ("false\n".into(), 0)
    );
    fs::remove_dir(memory.join(d.snapshot_id().unwrap())).unwrap();
    snapshot(&store, &d, None).unwrap();
    assert_eq!(
        speculate(&store, &d, Some(memory), &input),
        ("false\n".into(), 0)
    );
}

#[test]
fn receive_layer_publishes_a_verified_stream_in_memory() {
    let (_dir, store) = new_store();
    let memory = tmpfs();
    let memory = memory.path();
    let d = tar_layer(&store, |t| {
        t.file("f", b"x");
    });
    let mut input = store.read(&d).unwrap();
    input.push(1);
    input.extend_from_slice(b"next frame");
    let (out, consumed) = speculate(&store, &d, Some(memory), &input);
    assert_eq!(out, "true\nnull\n");
    assert_eq!(consumed, d.size as usize + 1);
    let target = memory.join(d.snapshot_id().unwrap());
    assert_eq!(fs::read(target.join("f")).unwrap(), b"x");
    assert_eq!(fs::metadata(&target).unwrap().mode() & 0o7777, 0o755);
}

#[test]
fn receive_layer_never_publishes_an_unverified_or_truncated_stream() {
    let (_dir, store) = new_store();
    let memory = tmpfs();
    let memory = memory.path();
    let d = tar_layer(&store, |t| {
        t.file("f", b"x");
    });
    let body = store.read(&d).unwrap();
    for input in [
        [&body[..], &[0]].concat(),
        body.clone(),
        body[..body.len() - 10].to_vec(),
    ] {
        let (out, _) = speculate(&store, &d, Some(memory), &input);
        assert_eq!(out, "true\nnull\n");
        assert_eq!(fs::read_dir(memory).unwrap().count(), 0);
    }
}

// ------------------------------------------------------------------ logs

fn shell(script: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", script]);
    cmd
}

#[test]
fn logged_returns_the_command_status() {
    let r = run(&["true"]);
    let status = logged(shell("exit 3"), &r, |mut c| Ok(c.spawn()?)).unwrap();
    assert_eq!(status.code(), Some(3));
}

#[test]
fn logged_gives_the_command_null_stdin_and_a_private_log_pipe() {
    let r = run(&["true"]);
    let script = "[ /proc/self/fd/0 -ef /dev/null ] || exit 10
        [ /proc/self/fd/1 -ef /proc/self/fd/2 ] || exit 11
        [ /proc/self/fd/1 -ef /proc/$PPID/fd/1 ] && exit 12
        [ /proc/self/fd/2 -ef /proc/$PPID/fd/2 ] && exit 13
        exit 0";
    let status = logged(shell(script), &r, |mut c| Ok(c.spawn()?)).unwrap();
    assert_eq!(status.code(), Some(0));
}

#[test]
fn logged_separates_streams_for_a_progress_vertex() {
    let mut r = run(&["true"]);
    r.log_vertex = Some("sha256:vertex".into());
    let script = "[ /proc/self/fd/1 -ef /proc/self/fd/2 ] && exit 11
        [ -p /proc/self/fd/1 ] && [ -p /proc/self/fd/2 ] || exit 12
        exit 0";
    let status = logged(shell(script), &r, |mut c| Ok(c.spawn()?)).unwrap();
    assert_eq!(status.code(), Some(0));
}

#[test]
fn logged_propagates_spawn_failures() {
    let r = run(&["true"]);
    assert_err(
        logged(shell("true"), &r, |_| anyhow::bail!("install crun")),
        "install crun",
    );
}
