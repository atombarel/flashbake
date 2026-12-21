//! Step descriptions, their cache identity and the worker control pipe.
//! These tests assume FLASHBAKE_RUNTIME and FLASHBAKE_WORKER are unset.
use super::*;
use crate::mounts::Mount;
use serde_json::json;

fn build(args: &[&str]) -> crate::cli::Build {
    use clap::Parser;
    let cli = crate::cli::Cli::try_parse_from(
        ["flashbake", "build", "."]
            .into_iter()
            .chain(args.iter().copied()),
    )
    .unwrap();
    let crate::cli::Action::Build(build) = cli.command else {
        unreachable!()
    };
    *build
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
            hosts: String::new(),
            shm: 64 << 20,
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

fn linux() -> Image {
    Image::empty(&"linux/amd64".parse().unwrap())
}

fn assert_err<T>(result: Result<T>, expected: &str) {
    match result {
        Ok(_) => panic!("expected an error containing {expected:?}"),
        Err(e) => assert!(format!("{e:#}").contains(expected), "{e:#}"),
    }
}

#[test]
fn validate_accepts_only_known_networks() {
    let opts = build(&[]);
    for network in ["default", "none", "host"] {
        let mut r = run(&["true"]);
        r.network = network.into();
        r.validate(&linux(), &opts).unwrap();
    }
    for network in ["bridge", "", "None"] {
        let mut r = run(&["true"]);
        r.network = network.into();
        assert_err(
            r.validate(&linux(), &opts),
            &format!("invalid network {network}"),
        );
    }
}

#[test]
fn validate_requires_a_linux_image() {
    let windows = Image::empty(&"windows/amd64".parse().unwrap());
    assert_err(
        run(&["true"]).validate(&windows, &build(&[])),
        "RUN requires a Linux image",
    );
}

#[test]
fn cache_key_changes_with_every_execution_input() {
    let image = linux();
    let base = run(&["true"]).cache_key(&image).unwrap();
    assert_eq!(run(&["true"]).cache_key(&image).unwrap(), base);
    type Change = Box<dyn Fn(&mut Run)>;
    let variants: Vec<(&str, Change)> = vec![
        ("argv", Box::new(|r| r.argv.push("x".into()))),
        ("script", Box::new(|r| r.script = Some("echo".into()))),
        (
            "env",
            Box::new(|r| {
                r.env.insert("A".into(), "1".into());
            }),
        ),
        ("cwd", Box::new(|r| r.cwd = "/src".into())),
        ("user", Box::new(|r| r.user = "app".into())),
        ("network", Box::new(|r| r.network = "none".into())),
        ("gzip", Box::new(|r| r.gzip_level = Some(6))),
        ("shm", Box::new(|r| r.resources.shm = 1)),
        ("insecure", Box::new(|r| r.resources.insecure = true)),
        (
            "mount",
            Box::new(|r| {
                r.mounts
                    .push(Mount::parse("type=tmpfs,target=/t", "/", 0).unwrap())
            }),
        ),
    ];
    for (name, change) in variants {
        let mut r = run(&["true"]);
        change(&mut r);
        assert_ne!(r.cache_key(&image).unwrap(), base, "{name}");
    }
    let mut layered = linux();
    layered.append(&Layer {
        blob: crate::store::Descriptor {
            media_type: crate::store::LAYER.into(),
            digest: format!("sha256:{}", "a".repeat(64)),
            size: 1,
            extra: Default::default(),
        },
        diff_id: format!("sha256:{}", "a".repeat(64)),
    });
    assert_ne!(run(&["true"]).cache_key(&layered).unwrap(), base);
    let arm = Image::empty(&"linux/arm64".parse().unwrap());
    assert_ne!(run(&["true"]).cache_key(&arm).unwrap(), base);
}

#[test]
fn cache_key_ignores_proxies_logs_and_secret_values() {
    let image = linux();
    let base = run(&["true"]).cache_key(&image).unwrap();
    let mut r = run(&["true"]);
    r.proxy_env
        .insert("HTTP_PROXY".into(), "http://proxy:3128".into());
    r.log_vertex = Some("sha256:vertex".into());
    r.inputs = serde_json::from_value(json!({"secrets":{"tok":[1,2,3]},"ssh":{}})).unwrap();
    assert_eq!(r.cache_key(&image).unwrap(), base);
}

#[test]
fn cache_key_uses_mount_seed_diff_ids_when_known() {
    let image = linux();
    let descriptor = |hex: char| crate::store::Descriptor {
        media_type: crate::store::LAYER.into(),
        digest: format!("sha256:{}", hex.to_string().repeat(64)),
        size: 1,
        extra: Default::default(),
    };
    let with_seed = |seed: char, diff: Option<&str>| {
        let mut r = run(&["true"]);
        let mut m = Mount::parse("type=bind,from=deps,target=/deps", "/", 0).unwrap();
        m.seed = Some(vec![descriptor(seed)]);
        m.seed_diff_ids = diff.map(|d| vec![d.to_owned()]);
        r.mounts.push(m);
        r.cache_key(&image).unwrap()
    };
    // Recompressing a seed layer keeps its diff ID and the step key.
    assert_eq!(with_seed('a', Some("d")), with_seed('b', Some("d")));
    assert_ne!(with_seed('a', Some("d")), with_seed('a', Some("e")));
    assert_ne!(with_seed('a', None), with_seed('b', None));
}

#[test]
fn prepare_adopts_proxy_build_args_without_overriding() {
    let opts = build(&[
        "--build-arg",
        "HTTP_PROXY=http://a",
        "--build-arg",
        "https_proxy=http://b",
        "--build-arg",
        "NO_PROXY=argument",
        "--build-arg",
        "FOO=bar",
    ]);
    let mut r = run(&["true"]);
    r.proxy_env.insert("NO_PROXY".into(), "kept".into());
    r.prepare(&opts).unwrap();
    assert_eq!(
        r.proxy_env.into_iter().collect::<Vec<_>>(),
        [
            ("HTTP_PROXY", "http://a"),
            ("NO_PROXY", "kept"),
            ("https_proxy", "http://b"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
    );
}

#[test]
fn prepare_fails_when_a_required_secret_is_not_supplied() {
    let mut r = run(&["true"]);
    r.mounts
        .push(Mount::parse("type=secret,id=tok,required", "/", 0).unwrap());
    assert_err(r.prepare(&build(&[])), "missing required Secret mount tok");
}

#[test]
fn run_without_proxy_env_deserializes_from_an_older_controller() {
    let mut value = serde_json::to_value(run(&["true"])).unwrap();
    value.as_object_mut().unwrap().remove("proxy_env");
    let r: Run = serde_json::from_value(value).unwrap();
    assert!(r.proxy_env.is_empty());
    assert_eq!(r.argv, ["true"]);
}

#[cfg(target_os = "linux")]
mod session {
    use super::*;
    use std::process::{Command, Stdio};

    fn session(script: &str, args: &[&std::path::Path]) -> Session {
        let mut process = Command::new("sh")
            .arg("-c")
            .arg(script)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = std::io::BufReader::new(process.stdout.take().unwrap());
        Session {
            process,
            output,
            temp: tempfile::tempdir().unwrap(),
        }
    }

    #[test]
    fn messages_are_single_json_lines_in_order() {
        let mut s = session("exec cat", &[]);
        s.send(&json!({"a": "multi\nline"})).unwrap();
        s.send(&[1, 2, 3]).unwrap();
        assert_eq!(
            s.reply::<serde_json::Value>().unwrap(),
            json!({"a": "multi\nline"})
        );
        assert_eq!(s.reply::<Vec<u8>>().unwrap(), [1, 2, 3]);
    }

    #[test]
    fn reply_reports_the_worker_exit_status() {
        let mut s = session("exit 7", &[]);
        assert_err(s.reply::<()>(), "RUN worker exited with exit status: 7");
    }

    fn layer(n: char) -> Layer {
        Layer {
            blob: crate::store::Descriptor {
                media_type: crate::store::LAYER.into(),
                digest: format!("sha256:{}", n.to_string().repeat(64)),
                size: 1,
                extra: Default::default(),
            },
            diff_id: format!("sha256:{}", n.to_string().repeat(64)),
        }
    }

    struct Fake {
        dir: tempfile::TempDir,
        store: Store,
        executor: Executor,
    }

    /// A worker that records one request line and answers with `replies`.
    fn fake_raw(replies: &str) -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::locked_in(&dir.path().join("store"), false).unwrap();
        let path = dir.path().join("replies");
        std::fs::write(&path, replies).unwrap();
        let request = dir.path().join("request");
        let executor = Executor::default();
        *executor.worker.borrow_mut() = Some(session(
            r#"IFS= read -r line || exit 0; printf '%s\n' "$line" > "$0"; cat "$1""#,
            &[&request, &path],
        ));
        Fake {
            dir,
            store,
            executor,
        }
    }

    fn fake(replies: &[Layer]) -> Fake {
        let mut lines = String::new();
        for l in replies {
            lines.push_str(&serde_json::to_string(l).unwrap());
            lines.push('\n');
        }
        fake_raw(&lines)
    }

    /// What the controller sends a worker: image, runs, base layers, retain.
    type Request = (Image, Vec<Run>, usize, bool);

    impl Fake {
        /// The request the worker received, once the session is closed.
        fn request(self) -> Option<Request> {
            drop(self.executor);
            let bytes = std::fs::read(self.dir.path().join("request")).ok()?;
            Some(serde_json::from_slice(&bytes).unwrap())
        }

        fn image_with_layer(&self) -> Image {
            let d = self
                .store
                .put(
                    crate::store::LAYER,
                    &crate::testing::RawTar::build(|t| {
                        t.file("f", b"x");
                    }),
                )
                .unwrap();
            let mut image = linux();
            image.append(&Layer {
                diff_id: d.digest.clone(),
                blob: d,
            });
            image
        }
    }

    #[test]
    fn launch_sends_one_batch_and_completes_runs_in_order() {
        let f = fake(&[layer('a'), layer('b')]);
        let mut image = linux();
        let runs = [run(&["first"]), run(&["second"])];
        let mut seen = Vec::new();
        f.executor
            .launch(&f.store, &mut image, &runs, 3, true, |image, r, l| {
                seen.push((r.argv[0].clone(), l.blob.digest.clone()));
                image.append(&l);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            seen,
            [
                ("first".to_owned(), layer('a').blob.digest),
                ("second".to_owned(), layer('b').blob.digest)
            ]
        );
        assert_eq!(image.layers.len(), 2);
        let (sent, runs, base_layers, retain) = f.request().unwrap();
        assert!(sent.layers.is_empty());
        assert_eq!(
            runs.iter().map(|r| r.argv[0].as_str()).collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!((base_layers, retain), (3, true));
    }

    #[test]
    fn launch_names_the_run_a_worker_did_not_finish() {
        let f = fake(&[layer('a')]);
        let mut image = linux();
        let runs = [run(&["first"]), run(&["second"])];
        let mut completed = 0;
        let result = f
            .executor
            .launch(&f.store, &mut image, &runs, 0, false, |_, _, _| {
                completed += 1;
                Ok(())
            });
        assert_err(result, "executing RUN 2 in sequence: RUN worker exited");
        assert_eq!(completed, 1);
    }

    #[test]
    fn launch_stops_when_the_caller_rejects_a_layer() {
        let f = fake(&[layer('a'), layer('b')]);
        let mut image = linux();
        let runs = [run(&["first"]), run(&["second"])];
        let mut completed = 0;
        let result = f
            .executor
            .launch(&f.store, &mut image, &runs, 0, false, |_, _, _| {
                completed += 1;
                anyhow::bail!("cache write failed")
            });
        assert_err(result, "cache write failed");
        assert_eq!(completed, 1);
    }

    #[test]
    fn prepare_asks_the_worker_to_unpack_unindexed_layers() {
        let f = fake_raw("null\n");
        let image = f.image_with_layer();
        f.executor.prepare(&f.store, &image, 1).unwrap();
        let (sent, runs, base_layers, retain) = f.request().unwrap();
        assert_eq!(sent.layers, image.layers);
        assert!(runs.is_empty());
        assert_eq!((base_layers, retain), (1, false));
    }

    #[test]
    fn prepare_leaves_remote_layers_to_the_catalog_scan() {
        let f = fake_raw("null\n");
        let mut image = linux();
        let remote = crate::store::Descriptor {
            media_type: crate::store::LAYER.into(),
            digest: format!("sha256:{}", "c".repeat(64)),
            size: 10,
            extra: Default::default(),
        };
        f.store
            .remote(&remote, &"registry.invalid/base:1".parse().unwrap());
        image.append(&Layer {
            diff_id: remote.digest.clone(),
            blob: remote,
        });
        f.executor.prepare(&f.store, &image, 1).unwrap();
        assert!(f.request().is_none());
    }

    #[test]
    fn unpack_prepares_missing_snapshots_then_indexes() {
        let f = fake_raw("null\n");
        let image = f.image_with_layer();
        f.executor.unpack(&f.store, &image).unwrap();
        assert!(!crate::rootfs::needs_index(&f.store, &image).unwrap());
        let (sent, runs, base_layers, _) = f.request().unwrap();
        assert_eq!(sent.layers, image.layers);
        assert!(runs.is_empty());
        assert_eq!(base_layers, 1);
    }

    #[test]
    fn unpack_with_existing_snapshots_only_indexes() {
        let f = fake_raw("");
        let image = f.image_with_layer();
        let id = image.layers[0].snapshot_id().unwrap();
        std::fs::create_dir(f.store.root.join("snapshots").join(id)).unwrap();
        f.executor.unpack(&f.store, &image).unwrap();
        assert!(!crate::rootfs::needs_index(&f.store, &image).unwrap());
        assert!(f.request().is_none());
    }
}
