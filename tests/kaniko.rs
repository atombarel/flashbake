use std::{fs, os::unix::process::CommandExt, process::Command};

fn command(dir: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_flashbake"));
    cmd.current_dir(dir)
        .env("FLASHBAKE_CACHE", dir.join("store"))
        .env("FLASHBAKE_ENGINE", "native")
        .env("FLASHBAKE_OFFLINE", "1");
    cmd
}

#[test]
fn both_entry_points_write_the_manifest_digest() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir(dir.join("ctx")).unwrap();
    fs::write(
        dir.join("ctx/Recipe"),
        "FROM scratch AS final\nARG MSG\nLABEL msg=$MSG\n",
    )
    .unwrap();
    for explicit in [false, true] {
        let mut cmd = command(dir);
        if explicit {
            cmd.arg("kaniko");
        } else {
            cmd.arg0("/kaniko/executor");
        }
        let output = cmd
            .args([
                "--context=dir://ctx",
                "-f",
                "Recipe",
                "-d",
                "test:one",
                "-d",
                "test:two",
                "--no-push",
                "--build-arg=MSG=hello world",
                "--target=final",
                "--digest-file=digest",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let digest = fs::read_to_string(dir.join("digest")).unwrap();
        assert_eq!(digest.len(), 71);
        assert!(digest.starts_with("sha256:"));
        assert!(String::from_utf8_lossy(&output.stderr).contains(&digest));
        fs::remove_file(dir.join("digest")).unwrap();
        for tag in ["test:one", "test:two"] {
            let inspect = command(dir).args(["inspect", tag]).output().unwrap();
            assert!(inspect.status.success());
            assert!(String::from_utf8_lossy(&inspect.stdout).contains("hello world"));
        }
    }
}

#[test]
fn reject_unsupported_flags_and_missing_destinations_before_build() {
    let temp = tempfile::tempdir().unwrap();
    for (flags, reason) in [
        (
            vec!["kaniko", "--snapshot-mode=redo", "--no-push"],
            "--snapshot-mode",
        ),
        (
            vec!["kaniko", "--context=gs://bucket", "--no-push"],
            "unsupported Kaniko context",
        ),
        (vec!["kaniko"], "--destination"),
        (
            vec![
                "kaniko",
                "-d",
                "example.org/team/image",
                "--cache",
                "--cache-repo=example.org/team/image:latest",
            ],
            "--cache-repo must differ",
        ),
        (vec!["build", "--destination=test"], "--destination"),
    ] {
        let output = command(temp.path()).args(flags).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(reason));
    }
}
