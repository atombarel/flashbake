//! When pod mode refuses to run, what it supports, and the parts of a pod
//! batch that never touch the container root.
use super::*;
use crate::store::{Descriptor, LAYER};

const OVERLAY: &str = "1 2 0:1 / / rw - overlay overlay rw";

fn assert_err<T: std::fmt::Debug>(result: Result<T>, expected: &str) {
    match result {
        Ok(v) => panic!("expected an error containing {expected:?}, got {v:?}"),
        Err(e) => assert!(format!("{e:#}").contains(expected), "{e:#}"),
    }
}

#[test]
fn check_reads_init_names_with_their_trailing_newline() {
    // /proc/1/comm ends with a newline.
    for init in ["systemd\n", "init\n", "\n", "", " systemd "] {
        assert_err(
            check(true, 0, init, OVERLAY),
            "refusing pod mode with host init",
        );
    }
    for init in ["bash\n", "sh", "tini\n", "dumb-init\n"] {
        assert_eq!(
            check(true, 0, init, OVERLAY).unwrap(),
            [PathBuf::from("flashbake")]
        );
    }
}

#[test]
fn check_reports_each_refusal_reason() {
    assert_err(
        check(false, 0, "sh", OVERLAY),
        "pod mode requires /flashbake/.pod-root",
    );
    assert_err(check(true, 1000, "sh", OVERLAY), "pod mode requires root");
    assert_err(
        check(true, 0, "sh", "1 2 0:1 / / rw - ext4 /dev/sda rw"),
        "pod requires a container overlay root",
    );
    assert_err(
        check(true, 0, "sh", "2 1 0:2 / /data rw - tmpfs tmpfs rw"),
        "missing overlay root",
    );
    assert_err(check(true, 0, "sh", ""), "missing overlay root");
}

#[test]
fn check_refuses_a_second_root_mount() {
    // Something mounted over the container root hides what pod mode wipes.
    let stacked = format!("{OVERLAY}\n3 1 0:3 / / rw - overlay overlay rw");
    assert_err(
        check(true, 0, "sh", &stacked),
        "pod requires a container overlay root",
    );
}

#[test]
fn check_refuses_malformed_mountinfo() {
    assert_err(
        check(true, 0, "sh", &format!("{OVERLAY}\n2 1 0:2 /data")),
        "invalid mountinfo",
    );
    assert_err(
        check(
            true,
            0,
            "sh",
            &format!("{OVERLAY}\n2 1 0:2 / - tmpfs tmpfs rw"),
        ),
        "missing mountpoint",
    );
}

#[test]
fn check_returns_every_mount_point_decoded_and_relative() {
    let mounts = [
        OVERLAY,
        r"2 1 0:2 / /job\040dir rw - tmpfs tmpfs rw",
        r"3 1 0:3 / /tab\011name rw - tmpfs tmpfs rw",
        r"4 1 0:4 / /new\012line rw - tmpfs tmpfs rw",
        r"5 1 0:5 / /back\134slash rw - tmpfs tmpfs rw",
        // A literal "\040" in a name is encoded as "\134040".
        r"6 1 0:6 / /literal\134040 rw - tmpfs tmpfs rw",
        "7 1 0:7 / /etc/resolv.conf rw shared:1 - ext4 /dev/sda rw",
    ]
    .join("\n");
    assert_eq!(
        check(true, 0, "sh", &mounts).unwrap(),
        [
            "flashbake",
            "job dir",
            "tab\tname",
            "new\nline",
            "back\\slash",
            "literal\\040",
            "etc/resolv.conf"
        ]
        .map(PathBuf::from)
    );
}

fn build(args: &[&str]) -> Build {
    use clap::Parser;
    let cli = crate::cli::Cli::try_parse_from(
        ["flashbake", "build", "."]
            .into_iter()
            .chain(args.iter().copied()),
    )
    .unwrap();
    let cli::Action::Build(build) = cli.command else {
        unreachable!()
    };
    *build
}

fn run(argv: &[&str]) -> Run {
    Run {
        argv: argv.iter().map(|s| s.to_string()).collect(),
        script: None,
        env: Default::default(),
        proxy_env: Default::default(),
        cwd: "/".into(),
        user: String::new(),
        network: "default".into(),
        gzip_level: None,
        mounts: vec![],
        resources: crate::resources::Resources {
            hosts: String::new(),
            shm: 0,
            limits: vec![],
            cgroups: Default::default(),
            no_new_privileges: false,
            insecure: false,
            seccomp: None,
            devices: vec![],
        },
        inputs: Default::default(),
        log_vertex: None,
    }
}

fn native() -> Image {
    Image::empty(&Platform::host().unwrap())
}

#[test]
fn validate_accepts_a_plain_native_run() {
    validate(&run(&["true"]), &native(), &build(&[])).unwrap();
}

#[test]
fn validate_refuses_what_pod_mode_cannot_enforce() {
    let image = native();
    let plain = build(&[]);
    let mut script = run(&["sh"]);
    script.script = Some("echo".into());
    assert_err(
        validate(&script, &image, &plain),
        "pod mode does not support script heredocs",
    );
    let security = "pod mode does not support security overrides or --device";
    let mut insecure = run(&["true"]);
    insecure.resources.insecure = true;
    assert_err(validate(&insecure, &image, &plain), security);
    let mut device = run(&["true"]);
    device.resources.devices.push(crate::resources::Device {
        name: "/dev/null".into(),
        required: false,
    });
    assert_err(validate(&device, &image, &plain), security);
    assert_err(
        validate(
            &run(&["true"]),
            &image,
            &build(&["--security-opt", "seccomp=unconfined"]),
        ),
        security,
    );
    let limits = "pod mode does not support --add-host, --shm-size or per-RUN resource limits";
    for opts in [
        build(&["--add-host", "db=10.0.0.1"]),
        build(&["--shm-size", "1g"]),
    ] {
        assert_err(validate(&run(&["true"]), &image, &opts), limits);
    }
    let mut ulimit = run(&["true"]);
    ulimit.resources.limits.push(serde_json::json!({}));
    assert_err(validate(&ulimit, &image, &plain), limits);
    let mut memory = run(&["true"]);
    memory
        .resources
        .cgroups
        .insert("memory".into(), serde_json::json!({}));
    assert_err(validate(&memory, &image, &plain), limits);
}

#[test]
fn validate_requires_the_native_architecture() {
    let host = Platform::host().unwrap();
    let foreign = if host.arch == "amd64" {
        "linux/arm64"
    } else {
        "linux/amd64"
    };
    let image = Image::empty(&foreign.parse().unwrap());
    assert_err(
        validate(&run(&["true"]), &image, &build(&[])),
        &format!("pod mode requires a native architecture, got {foreign}"),
    );
}

#[test]
fn supervise_requires_user_network_cwd_and_program() {
    for args in [&[][..], &["root", "default", "/"]] {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        assert_err(supervise(&args), "missing pod command");
    }
}

fn new_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::locked_in(&dir.path().join("store"), false).unwrap();
    (dir, store)
}

#[test]
fn check_space_compares_the_expanded_estimate_with_free_space() {
    let (_dir, store) = new_store();
    check_space(&store, &[], 0).unwrap();
    let small = store.put(LAYER, b"small").unwrap();
    check_space(&store, &[small], 0).unwrap();
    let huge = Descriptor {
        media_type: LAYER.into(),
        digest: format!("sha256:{}", "0".repeat(64)),
        size: u64::MAX / 2 + 1,
        extra: Default::default(),
    };
    // Two huge layers saturate instead of wrapping around to a small sum.
    assert_err(
        check_space(&store, &[huge.clone(), huge], 0),
        &format!("insufficient pod storage: estimated {} bytes", u64::MAX),
    );
}

#[test]
fn check_space_counts_staged_bytes_as_available() {
    let (_dir, store) = new_store();
    let layer = Descriptor {
        media_type: LAYER.into(),
        digest: format!("sha256:{}", "0".repeat(64)),
        size: u64::MAX / 4,
        extra: Default::default(),
    };
    assert!(check_space(&store, std::slice::from_ref(&layer), 0).is_err());
    check_space(&store, std::slice::from_ref(&layer), layer.size).unwrap();
}

#[test]
fn check_space_reads_the_gzip_size_trailer() {
    let (_dir, store) = new_store();
    let (mut gzip, _) = crate::store::fixture::gzip_layer(&[("f", b"x")]);
    let n = gzip.len();
    gzip[n - 4..].copy_from_slice(&u32::MAX.to_le_bytes());
    let gzip = store.put(&format!("{LAYER}+gzip"), &gzip).unwrap();
    // No disk holds the plain layer; the error shows the exact estimate.
    let plain = Descriptor {
        media_type: LAYER.into(),
        digest: format!("sha256:{}", "0".repeat(64)),
        size: u64::MAX / 4,
        extra: Default::default(),
    };
    assert_err(
        check_space(&store, &[plain, gzip], 0),
        &format!("estimated {} bytes", u64::MAX / 4 + u64::from(u32::MAX)),
    );
}

#[test]
fn freeze_returns_a_rewound_tar_and_its_digest() {
    use std::io::Read;
    let (dir, store) = new_store();
    let src = dir.path().join("hello");
    fs::write(&src, "world").unwrap();
    let meta = fs::symlink_metadata(&src).unwrap();
    let item = Item::with_metadata(&src, "app/hello".into(), Some((0, 0)), None, &meta).unwrap();
    let (mut file, _, digest) = freeze(&store, vec![item]).unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(digest, format!("sha256:{}", crate::store::hash(&bytes)));
    let mut archive = tar::Archive::new(&bytes[..]);
    let mut entries = archive.entries().unwrap();
    let mut entry = entries.next().unwrap().unwrap();
    assert_eq!(entry.path().unwrap(), Path::new("app/hello"));
    let mut body = String::new();
    entry.read_to_string(&mut body).unwrap();
    assert_eq!(body, "world");
    assert!(entries.next().is_none());
}

#[test]
fn batch_of_cache_hits_never_executes_and_chains_keys_in_order() {
    let (_dir, store) = new_store();
    let runs = [run(&["first"]), run(&["second"])];
    let layers: Vec<Layer> = (0..2u8)
        .map(|i| {
            let blob = store.put(LAYER, &[i; 16]).unwrap();
            Layer {
                diff_id: blob.digest.clone(),
                blob,
            }
        })
        .collect();
    // The second key depends on the image after the first layer.
    let mut image = native();
    store
        .remember(&runs[0].cache_key(&image).unwrap(), &layers[0])
        .unwrap();
    image.append(&layers[0]);
    store
        .remember(&runs[1].cache_key(&image).unwrap(), &layers[1])
        .unwrap();

    let mut image = native();
    let mut seen = Vec::new();
    batch(
        &store,
        &mut image,
        &runs,
        false,
        |image, r, layer, cached| {
            seen.push((r.argv[0].clone(), layer.blob.digest.clone(), cached));
            image.append(&layer);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        seen,
        [
            ("first".to_owned(), layers[0].blob.digest.clone(), true),
            ("second".to_owned(), layers[1].blob.digest.clone(), true),
        ]
    );
    assert_eq!(image.layers.len(), 2);
}
