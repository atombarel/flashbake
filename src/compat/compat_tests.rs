//! What the BuildKit fallback forwards: its default local export and the
//! tags it publishes come from the raw Docker arguments, before Buildx sees
//! them. Nothing here starts buildkitd or Buildx.
use super::*;

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

fn outputs(args: &[&str]) -> bool {
    has_output(&strings(args))
}

#[test]
fn explicit_destinations_disable_the_default_export() {
    for args in [
        &["--output", "type=docker", "."][..],
        &["--output=type=oci,dest=x.tar", "."],
        &["-o", "out", "."],
        &["--push", "."],
        &["--push=true", "."],
        &["--load=true", "."],
        &["--check", "."],
        &["--call", "targets", "."],
        // An empty method is not a build.
        &["--call=", "."],
    ] {
        assert!(outputs(args), "{args:?}");
    }
}

#[test]
fn image_builds_keep_the_default_export() {
    for args in [
        &["."][..],
        &["-t", "app", "--build-arg", "A=1", "."],
        &["--load=false", "."],
        &["--call=build,format=json", "."],
        // A trailing --call has no method to inspect.
        &["--call"],
        &["-q", "--progress", "plain", "."],
        // Arguments after -- belong to the context, not to Buildx.
        &[".", "--", "--push", "-o", "out"],
    ] {
        assert!(!outputs(args), "{args:?}");
    }
}

#[test]
fn tags_accept_every_buildx_spelling_and_normalize_names() {
    let names = tags(&strings(&[
        "-t",
        "app",
        "--tag",
        "registry.example.com:5000/team/app:v1",
        "--tag=b:2",
        "-tc",
        "-t=d",
        "--target",
        "stage",
        "--build-arg",
        "T=1",
        ".",
    ]))
    .unwrap();
    assert_eq!(
        names,
        [
            "docker.io/library/app:latest",
            "registry.example.com:5000/team/app:v1",
            "docker.io/library/b:2",
            "docker.io/library/c:latest",
            "docker.io/library/d:latest",
        ]
    );
    assert!(tags(&strings(&["--target", "x", "."])).unwrap().is_empty());
}

#[test]
fn tags_refuse_missing_invalid_and_digest_names() {
    for args in [&["-t"][..], &[".", "--tag"]] {
        assert_eq!(
            format!("{:#}", tags(&strings(args)).unwrap_err()),
            "missing tag",
            "{args:?}"
        );
    }
    let message = format!("{:#}", tags(&strings(&["-t", "Bad Name"])).unwrap_err());
    assert!(message.starts_with("invalid tag Bad Name"), "{message}");
    let digest = format!("app@sha256:{}", "a".repeat(64));
    let message = format!("{:#}", tags(&strings(&["--tag", &digest])).unwrap_err());
    assert_eq!(message, "cannot tag with a digest");
}

#[test]
fn native_only_snapshot_options_are_refused_before_starting_buildkit() {
    for flag in [
        "--single-snapshot",
        "--single-snapshot=true",
        "--ignore-path",
        "--ignore-path=/var/cache",
    ] {
        let args = strings(&["-t", "app", flag, "."]);
        let Err(e) = build(&args, "Dockerfile syntax", None) else {
            panic!("{flag} reached BuildKit");
        };
        assert_eq!(
            e.to_string(),
            "--single-snapshot and --ignore-path require the native engine (Dockerfile syntax)",
            "{flag}"
        );
    }
}

#[test]
fn dropping_the_worker_stops_buildkitd_and_releases_the_store_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("buildkit.lock");
    let lock = File::create(&path).unwrap();
    lock.lock().unwrap();
    let process = Command::new("/bin/sleep").arg("600").spawn().unwrap();
    let pid = Pid::from_raw(process.id() as i32);
    let worker = Worker {
        process,
        _lock: lock,
    };
    let other = File::open(&path).unwrap();
    assert!(other.try_lock().is_err(), "a running worker holds the lock");
    drop(worker);
    // SIGTERM ends sleep at once, and drop reaps it: the PID is gone.
    assert_eq!(kill(pid, None), Err(nix::errno::Errno::ESRCH));
    other.try_lock().unwrap();
}
