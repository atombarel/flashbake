use flate2::read::GzDecoder;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use tempfile::{TempDir, tempdir};

struct Lab(TempDir);
impl Lab {
    fn new(recipe: &str) -> Self {
        let lab = Self(tempdir().unwrap());
        lab.write("ctx/Dockerfile", recipe);
        lab
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }
    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_flashbake"));
        cmd.current_dir(self.0.path())
            .env("FLASHBAKE_CACHE", self.path("store"))
            .env("FLASHBAKE_ENGINE", "native")
            .env("FLASHBAKE_OFFLINE", "1")
            .env_remove("DOCKER_HOST");
        cmd
    }
    fn ok(&self, args: &[&str]) -> Output {
        let result = self.command().args(args).output().unwrap();
        assert!(
            result.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result
    }
    fn build(&self) -> Output {
        self.ok(&[
            "build",
            "-q",
            "-t",
            "demo",
            "-o",
            "type=oci,dest=image.tar",
            "ctx",
        ])
    }
    fn inspect(&self, name: &str) -> Value {
        serde_json::from_slice(&self.ok(&["inspect", name]).stdout).unwrap()
    }
    fn fails(&self, args: &[&str]) {
        let output = self.command().args(args).output().unwrap();
        assert!(!output.status.success(), "unexpected success: {args:?}");
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("panicked"),
            "{output:?}"
        );
    }
}

fn blob(root: &Path, d: &Value) -> Vec<u8> {
    let id = d["digest"]
        .as_str()
        .unwrap()
        .strip_prefix("sha256:")
        .unwrap();
    let data = fs::read(root.join("blobs/sha256").join(id)).unwrap();
    assert_eq!(hex::encode(Sha256::digest(&data)), id);
    assert_eq!(d["size"], data.len() as u64);
    data
}

#[test]
fn pull_extraction_flags() {
    let lab = Lab::new("FROM scratch");
    lab.build();
    lab.fails(&["pull", "--unpack", "--no-unpack", "demo"]);
    lab.ok(&["pull", "--no-unpack", "demo"]);
    assert_eq!(
        fs::read_dir(lab.path("store/v2/snapshots"))
            .unwrap()
            .count(),
        0
    );
    #[cfg(not(target_os = "linux"))]
    {
        lab.ok(&["pull", "demo"]);
        lab.fails(&["pull", "--unpack", "demo"]);
    }
}

#[test]
fn closed_pipes_allow_text_but_reject_truncated_archives() {
    fn closed_pipe() -> Stdio {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        writer.into()
    }
    let lab = Lab::new("FROM scratch\nCOPY message /message");
    lab.write("ctx/message", "ok");
    let build = lab
        .command()
        .args(["build", "-t", "demo", "ctx"])
        .env("FLASHBAKE_TIMINGS", "1")
        .stderr(closed_pipe())
        .output()
        .unwrap();
    assert!(build.status.success(), "{build:?}");
    for (command, success) in [("inspect", true), ("save", false)] {
        let result = lab
            .command()
            .args([command, "demo"])
            .stdout(closed_pipe())
            .output()
            .unwrap();
        assert_eq!(result.status.success(), success, "{result:?}");
        assert!(
            !String::from_utf8_lossy(&result.stderr).contains("panicked"),
            "{result:?}"
        );
    }
}

#[test]
fn export_and_invalidate() {
    let lab = Lab::new("FROM scratch\nCOPY --link app /app\nENTRYPOINT [\"/app\"]");
    lab.write("ctx/app", "one");
    let first = lab.build();
    let archive = fs::read(lab.path("image.tar")).unwrap();
    assert_eq!(first.stdout, lab.build().stdout);
    assert_eq!(archive, fs::read(lab.path("image.tar")).unwrap());
    lab.write("ctx/app", "two");
    let second = lab.build();
    assert_ne!(first.stdout, second.stdout);
    let export = lab.path("unpacked");
    tar::Archive::new(fs::File::open(lab.path("image.tar")).unwrap())
        .unpack(&export)
        .unwrap();
    let index: Value =
        serde_json::from_slice(&fs::read(export.join("index.json")).unwrap()).unwrap();
    let desc = &index["manifests"][0];
    assert_eq!(
        desc["annotations"]["io.containerd.image.name"],
        "docker.io/library/demo:latest"
    );
    let manifest: Value = serde_json::from_slice(&blob(&export, desc)).unwrap();
    let config: Value = serde_json::from_slice(&blob(&export, &manifest["config"])).unwrap();
    assert_eq!(config, lab.inspect("demo"));
    let data = blob(&export, &manifest["layers"][0]);
    let mut uncompressed = Vec::new();
    GzDecoder::new(&data[..])
        .read_to_end(&mut uncompressed)
        .unwrap();
    assert_eq!(
        config["rootfs"]["diff_ids"][0],
        format!("sha256:{}", hex::encode(Sha256::digest(&uncompressed)))
    );
    tar::Archive::new(&uncompressed[..])
        .unpack(lab.path("rootfs"))
        .unwrap();
    assert_eq!(fs::read(lab.path("rootfs/app")).unwrap(), b"two");
}

#[test]
fn reject_paths_escaping_context_or_ignored_files() {
    let lab = Lab::new("FROM scratch");
    lab.write("secret", "outside");
    lab.write("ctx/ignored.env", "ignored");
    lab.write("ctx/.dockerignore", "**/*.env\n");
    symlink("../secret", lab.path("ctx/link")).unwrap();
    symlink("ignored.env", lab.path("ctx/link2")).unwrap();
    symlink("/etc/passwd", lab.path("ctx/passwd")).unwrap();
    for op in [
        "COPY link /x",
        "COPY link2 /x",
        "COPY passwd /x",
        "COPY ../secret /x",
        "COPY Dockerfile /.wh.foo",
        "COPY ignored.env /x",
        "COPY --from=0 /x /y",
        "COPY --chmod=9999 Dockerfile /x",
        "RUN --mount=type=secret,id=x true",
        "NOT_AN_INSTRUCTION true",
    ] {
        lab.write("ctx/Dockerfile", &format!("FROM scratch\n{op}"));
        lab.fails(&["build", "ctx"]);
    }
}

#[test]
fn recurse_filter_and_keep_file_modes() {
    let lab =
        Lab::new("FROM scratch\nWORKDIR /app\nCOPY . .\nCOPY [\"src/with space\", \"/named\"]");
    lab.write("ctx/src/with space", "test");
    lab.write(
        "ctx/.dockerignore",
        "**/*.env\n!src/public.env\n.git\nDockerfile\n.dockerignore\n",
    );
    lab.write("ctx/.git/config", "internal");
    lab.write("ctx/src/private.env", "not for image");
    lab.write("ctx/src/public.env", "ok");
    fs::set_permissions(
        lab.path("ctx/src/with space"),
        fs::Permissions::from_mode(0o751),
    )
    .unwrap();
    symlink("with space", lab.path("ctx/src/symlink")).unwrap();
    lab.ok(&["build", "-o", "type=local,dest=out", "ctx"]);
    assert_eq!(fs::read_to_string(lab.path("out/named")).unwrap(), "test");
    assert_eq!(
        fs::metadata(lab.path("out/named"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o751
    );
    assert_eq!(
        fs::read_link(lab.path("out/app/src/symlink")).unwrap(),
        Path::new("with space")
    );
    assert!(lab.path("out/app/src/public.env").exists());
    for name in [
        ".git/config",
        "src/private.env",
        "Dockerfile",
        ".dockerignore",
    ] {
        assert!(!lab.path(&format!("out/app/{name}")).exists());
    }
}

#[test]
fn multi_stage_target_and_metadata() {
    let lab = Lab::new(
        r#"ARG BASE=scratch
FROM $BASE AS unused
RUN false
COPY missing /missing
FROM $BASE AS builder
ARG STAGE=default
ENV CODE=$STAGE
COPY --chmod=0755 tool /out/tool
FROM builder AS inherited
WORKDIR /opt
WORKDIR nested
ENV MSG="hello $CODE" STAGE=$STAGE
COPY --from=1 /out/tool ./binary
LABEL example="test words"
EXPOSE 80 1234/udp
VOLUME ["/data"]
USER 123:456
STOPSIGNAL SIGINT
SHELL ["/bin/ash","-ec"]
HEALTHCHECK --interval=10s --retries=2 CMD test -e binary
CMD echo "$MSG"
"#,
    );
    lab.write("ctx/tool", "one");
    lab.ok(&[
        "build",
        "--build-arg",
        "STAGE=custom",
        "--label",
        "a=b",
        "--iidfile",
        "iid",
        "--metadata-file",
        "meta",
        "-t",
        "a",
        "-t",
        "demo/a:v1",
        "ctx",
    ]);
    let cfg = lab.inspect("a");
    assert_eq!(cfg, lab.inspect("demo/a:v1"));
    let config = &cfg["config"];
    assert_eq!(config["WorkingDir"], "/opt/nested");
    assert_eq!(
        config["Cmd"],
        serde_json::json!(["/bin/ash", "-ec", "echo \"$MSG\""])
    );
    assert_eq!(config["Labels"]["example"], "test words");
    assert_eq!(config["Labels"]["a"], "b");
    assert_eq!(config["StopSignal"], "SIGINT");
    assert_eq!(config["User"], "123:456");
    assert_eq!(config["Healthcheck"]["Interval"], 10_000_000_000_u64);
    assert_eq!(config["Healthcheck"]["Retries"], 2);
    assert!(
        config["Env"]
            .as_array()
            .unwrap()
            .contains(&Value::from("MSG=hello custom"))
    );
    assert!(config["Volumes"]["/data"].is_object());
    assert!(config["ExposedPorts"]["1234/udp"].is_object());
    let meta: Value = serde_json::from_slice(&fs::read(lab.path("meta")).unwrap()).unwrap();
    assert_eq!(
        meta["containerimage.config.digest"],
        fs::read_to_string(lab.path("iid")).unwrap()
    );
    lab.ok(&["build", "--target", "builder", "-t", "intermediate", "ctx"]);
    assert!(lab.inspect("intermediate")["config"]["Cmd"].is_null());
    lab.fails(&["build", "--target", "absent", "ctx"]);
}

#[test]
fn cross_stage_cache_tracks_changed_content() {
    let lab = Lab::new(
        "FROM scratch AS source\nCOPY app /app\nFROM scratch\nCOPY --from=source /app /app",
    );
    lab.write("ctx/app", "abc");
    let first = lab.build().stdout;
    assert_eq!(first, lab.build().stdout);
    lab.write("ctx/app", "def");
    assert_ne!(first, lab.build().stdout);
    lab.ok(&["build", "-o", "out", "ctx"]);
    assert_eq!(fs::read_to_string(lab.path("out/app")).unwrap(), "def");
}

#[test]
fn streamed_stage_copy_matches_general_copy_and_cache() {
    let lab = Lab::new("");
    // Cross multiple read-ahead boundaries with data that doesn't compress well.
    let mut x = 1729u32;
    let bytes: Vec<_> = (0..1_500_001)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    fs::write(lab.path("ctx/tool"), bytes).unwrap();
    for (flags, dest) in [
        ("", "/bin/renamed"),
        ("--link --chown=42:43 --chmod=0711", "/nested/bin/"),
    ] {
        let copy = |source: &str| {
            let recipe = format!(
                "FROM scratch AS build\n\
                 COPY --chown=12:13 --chmod=0751 tool /out/tool\n\
                 FROM scratch\n\
                 COPY --from=build {flags} {source} {dest}\n"
            );
            lab.write("ctx/Dockerfile", &recipe);
            let result = lab
                .command()
                .env("FLASHBAKE_TIMINGS", "1")
                .args(["build", "--no-cache", "-t", "demo", "ctx"])
                .output()
                .unwrap();
            let logs = String::from_utf8_lossy(&result.stderr);
            assert!(result.status.success(), "{logs}");
            assert_eq!(
                logs.contains("stream stage file"),
                source == "/out/tool",
                "{logs}"
            );
            let key = hex::encode(Sha256::digest(b"docker.io/library/demo:latest"));
            let root = lab.path(&format!("store/v2/images/{key}"));
            let index: Value =
                serde_json::from_slice(&fs::read(root.join("index.json")).unwrap()).unwrap();
            let manifest: Value =
                serde_json::from_slice(&blob(&root, &index["manifests"][0])).unwrap();
            manifest["layers"][0].clone()
        };
        // A glob exercises the existing materialized path. The tar headers
        // and compressed output must match even when the binary is renamed.
        assert_eq!(copy("/out/to*"), copy("/out/tool"));
        let hit = lab.ok(&["build", "ctx"]);
        assert!(String::from_utf8_lossy(&hit.stderr).contains("CACHED COPY /out/tool"));
    }
}

#[test]
fn stage_copy_falls_back_for_older_files_and_links() {
    let lab = Lab::new(
        "FROM scratch AS build\nCOPY tool /older\nCOPY folder/ /folder/\nFROM scratch\nCOPY --from=build /older /first\nCOPY --from=build /folder/alias /second\n",
    );
    lab.write("ctx/tool", "one");
    lab.write("ctx/folder/tool", "two");
    symlink("tool", lab.path("ctx/folder/alias")).unwrap();
    lab.ok(&["build", "-o", "out", "ctx"]);
    assert_eq!(fs::read(lab.path("out/first")).unwrap(), b"one");
    assert_eq!(fs::read(lab.path("out/second")).unwrap(), b"two");
    lab.write(
        "ctx/Dockerfile",
        "FROM scratch AS build\nCOPY tool /tool\nFROM scratch\nCOPY --from=build /tool /.wh.forbidden\n",
    );
    lab.fails(&["build", "ctx"]);
}

#[test]
fn stdin_dockerfile_and_globs() {
    let lab = Lab::new("unreadable");
    lab.write("ctx/one.txt", "1");
    lab.write("ctx/two.txt", "2");
    let mut child = lab
        .command()
        .args(["build", "-f", "-", "-o", "type=tar,dest=-", "ctx"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"FROM scratch\nCOPY *.txt /texts/")
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success(), "{result:?}");
    tar::Archive::new(&result.stdout[..])
        .unpack(lab.path("export"))
        .unwrap();
    for n in ["one", "two"] {
        assert!(lab.path(&format!("export/texts/{n}.txt")).exists());
    }
}

#[test]
fn build_failure_does_not_replace_a_tag() {
    let lab = Lab::new("FROM scratch\nCMD [\"ok\"]");
    lab.build();
    let first = lab.inspect("demo");
    lab.write("ctx/Dockerfile", "FROM scratch\nCOPY missing /missing");
    lab.fails(&["build", "-t", "demo", "ctx"]);
    assert_eq!(first, lab.inspect("demo"));
    lab.write("ctx/Dockerfile", "FROM demo\nENTRYPOINT [\"new\"]");
    lab.ok(&["build", "-t", "next", "ctx"]);
    let next = lab.inspect("next");
    assert!(next["config"]["Cmd"].is_null());
    assert_eq!(next["config"]["Entrypoint"][0], "new");
}

#[test]
fn dockerfile_specific_exclusions_and_modes_invalidate_cache() {
    let lab = Lab::new("FROM scratch\nCOPY src/ /");
    lab.write("ctx/src/data", "a");
    lab.write("ctx/.dockerignore", "src");
    lab.write("ctx/Dockerfile.dockerignore", "src/ignored");
    lab.write("ctx/src/ignored", "ignored");
    let id = lab.build().stdout;
    lab.write("ctx/src/ignored", "other");
    assert_eq!(id, lab.build().stdout);
    fs::set_permissions(lab.path("ctx/src/data"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_ne!(id, lab.build().stdout);
}

#[test]
fn parallel_builds_do_not_publish_partial_blobs() {
    let lab = Lab::new("FROM scratch\nCOPY app /app");
    lab.write("ctx/app", &"data".repeat(256 * 1024));
    let jobs: Vec<_> = (0..8)
        .map(|_| {
            lab.command()
                .args(["build", "-q", "-t", "demo", "ctx"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let ids: Vec<_> = jobs
        .into_iter()
        .map(|j| {
            let o = j.wait_with_output().unwrap();
            assert!(o.status.success());
            o.stdout
        })
        .collect();
    assert!(ids.iter().all(|id| *id == ids[0]));
    assert_eq!(
        lab.inspect("demo")["rootfs"]["diff_ids"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn roundtrip_by_id_and_platform() {
    let lab = Lab::new("FROM scratch\nCOPY data /data\nCMD [\"/data\"]");
    lab.write("ctx/data", "hello");
    let result = lab.ok(&[
        "build",
        "--platform=linux/arm64",
        "-t",
        "example:v1",
        "-q",
        "ctx",
    ]);
    let id = String::from_utf8(result.stdout).unwrap();
    let id = id.trim();
    let original = lab.inspect("example:v1");
    assert_eq!(original, lab.inspect(id));
    lab.ok(&["save", "-o", "saved.tar", id]);
    let other = Lab::new("FROM imported\nCOPY file /next");
    other.write("ctx/file", "test");
    fs::copy(lab.path("saved.tar"), other.path("saved.tar")).unwrap();
    other.fails(&[
        "load",
        "-i",
        "saved.tar",
        "--platform=linux/amd64",
        "-t",
        "imported",
    ]);
    other.fails(&["inspect", "imported"]);
    other.ok(&[
        "load",
        "-i",
        "saved.tar",
        "--platform=linux/arm64",
        "-t",
        "imported",
    ]);
    assert_eq!(original, other.inspect("imported"));
    assert_eq!(original, other.inspect(id));
    other.ok(&["build", "--platform=linux/arm64", "-o", "out", "ctx"]);
    assert_eq!(fs::read(other.path("out/data")).unwrap(), b"hello");
    assert_eq!(fs::read(other.path("out/next")).unwrap(), b"test");
}

#[test]
fn wildcard_links_are_resolved_in_the_context() {
    let lab = Lab::new("FROM scratch\nCOPY link* /dest/");
    lab.write("outside/secret", "private");
    symlink("../outside", lab.path("ctx/linkdir")).unwrap();
    lab.fails(&["build", "-o", "out", "ctx"]);
    fs::remove_file(lab.path("ctx/linkdir")).unwrap();
    lab.write("ctx/payload", "ok");
    symlink("payload", lab.path("ctx/linkname")).unwrap();
    lab.ok(&["build", "-o", "out", "ctx"]);
    assert!(!lab.path("out/dest/linkname").is_symlink());
    assert_eq!(fs::read(lab.path("out/dest/linkname")).unwrap(), b"ok");
}

#[test]
fn accepts_docker_boolean_flags_and_rejects_damaged_imports() {
    let lab = Lab::new("FROM scratch\nCOPY data /data");
    lab.write("ctx/data", "abc");
    lab.ok(&[
        "build",
        "--pull=false",
        "--load=false",
        "--no-cache=true",
        "-t",
        "keep",
        "-o",
        "type=oci,dest=image.tar",
        "ctx",
    ]);
    let original = lab.inspect("keep");
    let mut image = fs::read(lab.path("image.tar")).unwrap();
    // A previous build already left all blobs in this store. An archive
    // missing a referenced blob is still incomplete and must not publish a tag.
    let mut partial = tar::Builder::new(Vec::new());
    let mut entries = tar::Archive::new(&image[..]);
    let mut skipped = false;
    for entry in entries.entries().unwrap() {
        let mut entry = entry.unwrap();
        if !skipped && entry.path().unwrap().starts_with("blobs/sha256") {
            skipped = true;
            continue;
        }
        partial.append(&entry.header().clone(), &mut entry).unwrap();
    }
    assert!(skipped);
    fs::write(lab.path("incomplete.tar"), partial.into_inner().unwrap()).unwrap();
    lab.fails(&["load", "-i", "incomplete.tar", "-t", "missing"]);
    lab.fails(&["inspect", "missing"]);
    let mut archive = tar::Archive::new(&image[..]);
    let entries = archive.entries().unwrap();
    let start = entries
        .map(|e| e.unwrap())
        .find(|e| e.path().unwrap().starts_with("blobs/sha256"))
        .unwrap()
        .raw_file_position() as usize;
    image[start] ^= 0x40;
    fs::write(lab.path("corrupt.tar"), image).unwrap();
    lab.fails(&["load", "-i", "corrupt.tar", "-t", "keep"]);
    assert_eq!(original, lab.inspect("keep"));
}

#[test]
fn untagged_local_images_can_be_used_in_from() {
    let lab = Lab::new("FROM scratch\nCOPY msg /message");
    lab.write("ctx/msg", "one");
    let id = String::from_utf8(lab.ok(&["build", "-q", "ctx"]).stdout).unwrap();
    lab.write(
        "ctx/Dockerfile",
        &format!("FROM {}\nCOPY msg /next", id.trim()),
    );
    lab.write("ctx/msg", "two");
    lab.ok(&["build", "-o", "out", "ctx"]);
    assert_eq!(fs::read(lab.path("out/message")).unwrap(), b"one");
    assert_eq!(fs::read(lab.path("out/next")).unwrap(), b"two");
}

#[test]
fn build_help_documents_native_options() {
    let lab = Lab::new("FROM scratch");
    let help = String::from_utf8(lab.ok(&["build", "--help"]).stdout).unwrap();
    for flag in [
        "--build-context",
        "--secret",
        "--cache-to",
        "rawjson",
        "--attest",
        "--allow",
    ] {
        assert!(help.contains(flag), "missing {flag} in build help");
    }
}

#[test]
fn docker_compatible_entrypoints_go_to_the_native_cli() {
    let lab = Lab::new("FROM scratch\nCOPY data /file");
    lab.write("ctx/data", "hello");
    let docker = lab.path("docker");
    symlink(env!("CARGO_BIN_EXE_flashbake"), &docker).unwrap();
    // An explicitly empty PATH makes calling another docker executable impossible.
    for prefix in [
        vec!["build"],
        vec!["image", "build"],
        vec!["builder", "build"],
        vec!["--host=unix:///nonexistent", "buildx", "build"],
        vec!["--context", "example", "build"],
        vec!["--config", "config-dir", "build"],
    ] {
        let output = Command::new(&docker)
            .current_dir(lab.0.path())
            .env("FLASHBAKE_CACHE", lab.path("store"))
            .env("FLASHBAKE_ENGINE", "native")
            .env("FLASHBAKE_OFFLINE", "1")
            .env("PATH", lab.path("empty-bin"))
            .args(prefix)
            .args(["--load=false", "-q", "-t", "result", "ctx"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout.len(), 72);
        assert!(output.stdout.starts_with(b"sha256:"));
        assert_eq!(
            lab.inspect("result")["rootfs"]["diff_ids"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn gzip_levels_follow_from_ancestry_and_separate_cache_entries() {
    let lab = Lab::new(
        "FROM scratch AS source\nCOPY data /source\n\
         FROM scratch AS base\nCOPY data /parent\n\
         FROM base\nCOPY --from=source /source /child",
    );
    lab.write("ctx/data", &"compression test\n".repeat(8192));
    let build = |suffix: &str| {
        let out = format!("type=oci,dest=image.tar{suffix}");
        let result = lab.ok(&["build", "-t", "demo", "-o", &out, "ctx"]);
        let root = tempdir().unwrap();
        tar::Archive::new(fs::File::open(lab.path("image.tar")).unwrap())
            .unpack(root.path())
            .unwrap();
        let index: Value =
            serde_json::from_slice(&fs::read(root.path().join("index.json")).unwrap()).unwrap();
        let manifest: Value =
            serde_json::from_slice(&blob(root.path(), &index["manifests"][0])).unwrap();
        (
            manifest["layers"].clone(),
            String::from_utf8(result.stderr).unwrap(),
        )
    };
    let (default, _) = build("");
    let config = lab.inspect("demo");
    let (two, log) = build(",compression-level=2,compression=gzip");
    assert_eq!(default, two);
    assert_eq!(log.matches("CACHED COPY").count(), 3);
    let (six, log) = build(",compression=gzip,compression-level=6");
    assert!(log.contains("CACHED COPY data /source"), "{log}");
    assert_eq!(log.matches("BUILT COPY").count(), 2);
    assert_eq!(config["rootfs"], lab.inspect("demo")["rootfs"]);
    for i in 0..2 {
        assert_ne!(two[i]["digest"], six[i]["digest"]);
    }
    assert_eq!(build(",compression-level=6").0, six);
    assert_eq!(build("").0, default);
    for invalid in [
        "compression-level=10",
        "compression-level=-1",
        "compression-level=x",
        "compression=uncompressed,compression-level=0",
        "compression-level=1,compression=uncompressed",
    ] {
        lab.fails(&[
            "build",
            "-o",
            &format!("type=oci,dest=out.tar,{invalid}"),
            "ctx",
        ]);
    }
}

#[test]
fn plain_and_gzip_layers_share_uncompressed_digests() {
    let lab = Lab::new("FROM scratch\nCOPY data /file");
    lab.write("ctx/data", "gzip test");
    lab.ok(&[
        "build",
        "-t",
        "compressed",
        "-o",
        "type=oci,dest=gz.tar,compression=gzip",
        "ctx",
    ]);
    lab.ok(&[
        "build",
        "-t",
        "plain",
        "-o",
        "type=oci,dest=plain.tar,compression=uncompressed",
        "ctx",
    ]);
    let compressed = lab.inspect("compressed");
    assert_eq!(compressed["rootfs"], lab.inspect("plain")["rootfs"]);
    for (name, gzip) in [("plain", false), ("gz", true)] {
        let root = lab.path(name);
        tar::Archive::new(fs::File::open(lab.path(&format!("{name}.tar"))).unwrap())
            .unpack(&root)
            .unwrap();
        let index: Value =
            serde_json::from_slice(&fs::read(root.join("index.json")).unwrap()).unwrap();
        let manifest: Value = serde_json::from_slice(&blob(&root, &index["manifests"][0])).unwrap();
        assert_eq!(
            manifest["layers"][0]["mediaType"]
                .as_str()
                .unwrap()
                .ends_with("+gzip"),
            gzip
        );
        if !gzip {
            assert_eq!(
                compressed["rootfs"]["diff_ids"][0],
                manifest["layers"][0]["digest"]
            );
        }
    }
}

#[test]
fn extended_features_fail_closed_when_offline() {
    let lab = Lab::new("# syntax=example.invalid/custom:latest\nFROM scratch\nCOPY f /f");
    lab.write("ctx/f", "content");
    let offline = lab
        .command()
        .env("FLASHBAKE_ENGINE", "auto")
        .args(["build", "-t", "unused", "ctx"])
        .output()
        .unwrap();
    assert!(!offline.status.success());
    assert!(String::from_utf8_lossy(&offline.stderr).contains("offline mode"));
    lab.fails(&["inspect", "unused"]);
    let native = lab
        .command()
        .env_remove("FLASHBAKE_OFFLINE")
        .args(["build", "ctx"])
        .output()
        .unwrap();
    assert!(!native.status.success());
    assert!(String::from_utf8_lossy(&native.stderr).contains("requires BuildKit"));
}

#[test]
fn multi_platform_round_trip_and_prune() {
    let lab = Lab::new(
        "FROM scratch\nARG TARGETPLATFORM\nARG TARGETVARIANT\nLABEL platform=$TARGETPLATFORM variant=$TARGETVARIANT\nCOPY file /file\n",
    );
    lab.write("ctx/file", "portable");
    let list = "linux/amd64,linux/arm/v6,linux/arm/v7,linux/arm64/v8,linux/386,linux/ppc64le,linux/s390x,linux/riscv64,windows(10.0.20348.1)/amd64";
    let args = [
        "build",
        "--platform",
        list,
        "-t",
        "combo",
        "--annotation",
        "index:kind=release",
        "--annotation",
        "manifest[linux/arm/v7]:test=ok",
        "-o",
        "type=oci,dest=out.tar",
        "--iidfile",
        "id",
        "ctx",
    ];
    lab.ok(&args);
    let index = lab.inspect("combo");
    assert_eq!(index["manifests"].as_array().unwrap().len(), 9);
    assert_eq!(index["annotations"]["kind"], "release");
    assert_eq!(index["manifests"][2]["platform"]["variant"], "v7");
    assert_eq!(
        lab.inspect(&fs::read_to_string(lab.path("id")).unwrap()),
        index
    );
    lab.fails(&["inspect", "combo", "--platform=linux/arm/v5"]);
    lab.fails(&["inspect", "combo", "--platform=windows(10.0.1)/amd64"]);
    let other = Lab::new("FROM combo\n");
    fs::copy(lab.path("out.tar"), other.path("out.tar")).unwrap();
    other.ok(&["load", "-i", "out.tar"]);
    assert_eq!(other.inspect("combo"), index);
    for platform in list.split(',') {
        let config: Value = serde_json::from_slice(
            &other
                .ok(&["inspect", "--platform", platform, "combo"])
                .stdout,
        )
        .unwrap();
        assert_eq!(config["config"]["Labels"]["platform"], platform);
    }
    other.ok(&["build", "--platform=linux/arm/v7", "-t", "one", "ctx"]);
    assert_eq!(other.inspect("one")["config"]["Labels"]["variant"], "v7");
    other.ok(&["save", "one", "combo", "-o", "saved.tar"]);
    let third = Lab::new("FROM combo");
    fs::copy(other.path("saved.tar"), third.path("saved.tar")).unwrap();
    third.ok(&["load", "-i", "saved.tar"]);
    assert_eq!(third.inspect("one"), other.inspect("one"));
    assert_eq!(third.inspect("combo"), index);
    third.write("store/v2/steps/dummy", "stale");
    third.write("store/v2/blobs/sha256/garbage", "junk");
    third.ok(&["prune", "--all", "--dry-run"]);
    assert!(third.path("store/v2/steps/dummy").is_file());
    third.ok(&["prune", "--all"]);
    assert!(!third.path("store/v2/steps/dummy").exists());
    assert!(!third.path("store/v2/blobs/sha256/garbage").exists());
    assert_eq!(third.inspect("combo"), index);
    third.ok(&[
        "build",
        "--platform=linux/386,linux/amd64",
        "-o",
        "out",
        "ctx",
    ]);
    assert_eq!(
        fs::read(third.path("out/linux_386/file")).unwrap(),
        b"portable"
    );
}

#[test]
fn multiple_exporters_compression_and_seekable_toc() {
    let lab = Lab::new("FROM scratch\nCOPY file /foo/file\n");
    lab.write("ctx/file", "test payload");
    let run = lab.ok(&[
        "build",
        "--build-arg",
        "SOURCE_DATE_EPOCH=1234567890",
        "-o",
        "type=oci,dest=zstd.tar,compression=zstd,rewrite-timestamp=true,name=demo:zstd",
        "-o",
        "type=oci,dest=sg.tar,compression=estargz,name=demo:sg",
        "-o",
        "type=docker,dest=docker.tar,oci-mediatypes=false,name=demo:docker",
        "--progress=rawjson",
        "ctx",
    ]);
    for line in String::from_utf8(run.stderr).unwrap().lines() {
        serde_json::from_str::<Value>(line).unwrap();
    }
    let layer = |file: &str| {
        let root = tempdir().unwrap();
        tar::Archive::new(fs::File::open(lab.path(file)).unwrap())
            .unpack(root.path())
            .unwrap();
        let index: Value =
            serde_json::from_slice(&fs::read(root.path().join("index.json")).unwrap()).unwrap();
        let doc: Value =
            serde_json::from_slice(&blob(root.path(), &index["manifests"][0])).unwrap();
        let data = blob(root.path(), &doc["layers"][0]);
        (doc, data)
    };
    let (doc, z) = layer("zstd.tar");
    assert!(
        doc["layers"][0]["mediaType"]
            .as_str()
            .unwrap()
            .ends_with("+zstd")
    );
    let bytes = zstd::decode_all(&z[..]).unwrap();
    for entry in tar::Archive::new(&bytes[..]).entries().unwrap() {
        assert_eq!(entry.unwrap().header().mtime().unwrap(), 1234567890);
    }
    assert_eq!(lab.inspect("demo:zstd")["created"], "2009-02-13T23:31:30Z");
    let (doc, _) = layer("docker.tar");
    assert_eq!(
        doc["mediaType"],
        "application/vnd.docker.distribution.manifest.v2+json"
    );
    assert_eq!(
        doc["layers"][0]["mediaType"],
        "application/vnd.docker.image.rootfs.diff.tar.gzip"
    );
    let (doc, sg) = layer("sg.tar");
    let footer = &sg[sg.len() - 51..];
    assert_eq!(&footer[32..38], b"STARGZ");
    let off = usize::from_str_radix(std::str::from_utf8(&footer[16..32]).unwrap(), 16).unwrap();
    let mut tar = tar::Archive::new(GzDecoder::new(&sg[off..]));
    let mut toc = tar.entries().unwrap().next().unwrap().unwrap();
    assert_eq!(toc.path().unwrap().as_ref(), Path::new("stargz.index.json"));
    let mut body = vec![];
    toc.read_to_end(&mut body).unwrap();
    assert_eq!(
        doc["layers"][0]["annotations"]["containerd.io/snapshot/stargz/toc.digest"],
        format!("sha256:{}", hex::encode(Sha256::digest(&body)))
    );
    let toc: Value = serde_json::from_slice(&body).unwrap();
    let file = toc["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "foo/file")
        .unwrap();
    let offset = file["offset"].as_u64().unwrap() as usize;
    let mut content = vec![];
    GzDecoder::new(&sg[offset..])
        .take(file["size"].as_u64().unwrap())
        .read_to_end(&mut content)
        .unwrap();
    assert_eq!(content, b"test payload");
    let mut bytes = vec![];
    flate2::read::MultiGzDecoder::new(&sg[..])
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(
        lab.inspect("demo:sg")["rootfs"]["diff_ids"][0],
        format!("sha256:{}", hex::encode(Sha256::digest(&bytes)))
    );

    lab.write("ctx/Dockerfile", "FROM demo:sg\n");
    lab.ok(&[
        "build",
        "-o",
        "rootfs",
        "-o",
        "type=oci,dest=regenerated.tar,compression=estargz,force-compression=true",
        "-o",
        "type=oci,dest=plain.tar,compression=uncompressed,force-compression=true",
        "ctx",
    ]);
    assert!(!lab.path("rootfs/.no.prefetch.landmark").exists());
    assert!(!lab.path("rootfs/stargz.index.json").exists());
    assert_eq!(
        fs::read(lab.path("rootfs/foo/file")).unwrap(),
        b"test payload"
    );
    let (_, plain) = layer("plain.tar");
    assert_eq!(tar::Archive::new(&plain[..]).entries().unwrap().count(), 2);
    let (_, regenerated) = layer("regenerated.tar");
    assert_eq!(&regenerated[regenerated.len() - 19..][..6], b"STARGZ");
}

#[test]
fn legacy_docker_archive_validates_diff_ids_and_keeps_tags() {
    let lab = Lab::new("FROM legacy\n");
    let add = |tar: &mut tar::Builder<Vec<u8>>, name: &str, data: &[u8]| {
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o644);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        h.set_size(data.len() as u64);
        tar.append_data(&mut h, name, data).unwrap();
    };
    let mut layer = tar::Builder::new(Vec::new());
    add(&mut layer, "data", b"old");
    let bytes = layer.into_inner().unwrap();
    let sha = hex::encode(Sha256::digest(&bytes));
    let config = format!(
        r#"{{"os":"linux","architecture":"amd64","rootfs":{{"type":"layers","diff_ids":["sha256:{sha}"]}},"config":{{}}}}"#
    );
    let id = hex::encode(Sha256::digest(config.as_bytes()));
    let name = format!("{id}.json");
    let manifest = serde_json::json!([{"Config":name,"RepoTags":["legacy:latest","legacy:test"],"Layers":["dir/layer.tar"]}]);
    for valid in [false, true] {
        let mut tar = tar::Builder::new(Vec::new());
        add(
            &mut tar,
            "dir/layer.tar",
            if valid { &bytes } else { b"wrong" },
        );
        add(&mut tar, &name, config.as_bytes());
        add(
            &mut tar,
            "manifest.json",
            &serde_json::to_vec(&manifest).unwrap(),
        );
        fs::write(lab.path("legacy.tar"), tar.into_inner().unwrap()).unwrap();
        if valid {
            lab.ok(&["load", "-i", "legacy.tar"]);
        } else {
            lab.fails(&["load", "-i", "legacy.tar"]);
            lab.fails(&["inspect", "legacy"]);
        }
    }
    assert_eq!(lab.inspect("legacy"), lab.inspect("legacy:test"));
    assert_eq!(lab.inspect("legacy"), lab.inspect(&format!("sha256:{id}")));
    lab.ok(&["build", "--platform=linux/amd64", "-o", "out", "ctx"]);
    assert_eq!(fs::read(lab.path("out/data")).unwrap(), b"old");
}

#[test]
fn local_add_inline_copy_parents_and_named_contexts() {
    let lab = Lab::new(
        r#"FROM scratch
ARG NAME=world
COPY <<END /message
hello "$NAME"
END
COPY <<'EOF' /literal
$NAME
EOF
ADD <<-EOF /add
	add $NAME
EOF
COPY --parents --chmod=u=rw,g=r,o= code/./src/file /app/
COPY --exclude=*.log --exclude=tmp code/ /filtered/
ADD bundle /expanded/
COPY --from=assets /style /assets/style
"#,
    );
    lab.write("ctx/code/src/file", "value");
    lab.write("ctx/code/debug.log", "secret");
    lab.write("ctx/code/tmp/log", "gone");
    lab.write("assets/style", "CSS");
    lab.write("pack/doc", "archive");
    let mut tar = tar::Builder::new(Vec::new());
    tar.append_path_with_name(lab.path("pack/doc"), "doc")
        .unwrap();
    let mut gz = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    fs::write(lab.path("ctx/bundle"), gz.finish().unwrap()).unwrap();
    lab.ok(&[
        "build",
        "--build-context",
        "assets=assets",
        "-o",
        "out",
        "ctx",
    ]);
    for (name, value) in [
        ("message", "hello \"world\"\n"),
        ("literal", "$NAME\n"),
        ("add", "add world\n"),
        ("app/src/file", "value"),
        ("filtered/src/file", "value"),
        ("expanded/doc", "archive"),
        ("assets/style", "CSS"),
    ] {
        assert_eq!(
            fs::read_to_string(lab.path(&format!("out/{name}"))).unwrap(),
            value
        );
    }
    assert_eq!(
        fs::metadata(lab.path("out/app/src/file"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
    assert!(!lab.path("out/filtered/tmp").exists());
    assert!(!lab.path("out/filtered/debug.log").exists());
    lab.write("ctx/Dockerfile", "FROM assets\nCOPY code/src/file /value\n");
    lab.ok(&[
        "build",
        "--build-context",
        "assets=assets",
        "-o",
        "from",
        "ctx",
    ]);
    assert_eq!(fs::read(lab.path("from/style")).unwrap(), b"CSS");
}

#[test]
fn context_hardlinks_fifos_and_xattrs() {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let lab = Lab::new(
        "FROM scratch AS source\nCOPY dir/ /dir/\nFROM scratch\nCOPY --from=source /dir /copied\n",
    );
    lab.write("ctx/dir/a", "linked");
    fs::hard_link(lab.path("ctx/dir/a"), lab.path("ctx/dir/b")).unwrap();
    nix::unistd::mkfifo(
        lab.path("ctx/dir/fifo").as_path(),
        nix::sys::stat::Mode::S_IRWXU,
    )
    .unwrap();
    let attrs = xattr::set(lab.path("ctx/dir/a"), "user.example", b"a\0b").is_ok();
    lab.ok(&[
        "build",
        "-o",
        "out",
        "-o",
        "type=tar,dest=fs.tar",
        "-t",
        "first",
        "ctx",
    ]);
    assert_eq!(
        fs::metadata(lab.path("out/copied/a")).unwrap().ino(),
        fs::metadata(lab.path("out/copied/b")).unwrap().ino()
    );
    assert!(
        fs::metadata(lab.path("out/copied/fifo"))
            .unwrap()
            .file_type()
            .is_fifo()
    );
    let mut tar = tar::Archive::new(fs::File::open(lab.path("fs.tar")).unwrap());
    assert_eq!(
        tar.entries()
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.header().entry_type().is_hard_link())
            .count(),
        1
    );
    if attrs {
        assert_eq!(
            xattr::get(lab.path("out/copied/b"), "user.example")
                .unwrap()
                .unwrap(),
            b"a\0b"
        );
        let a = lab.build().stdout;
        xattr::set(lab.path("ctx/dir/a"), "user.example", b"different").unwrap();
        assert_ne!(a, lab.build().stdout);
    }
}

#[test]
fn stdin_tar_context_and_raw_recipe() {
    let lab = Lab::new("FROM scratch\nCOPY data /result\n");
    lab.write("ctx/data", "from tar");
    let mut tar = tar::Builder::new(Vec::new());
    tar.append_dir_all("", lab.path("ctx")).unwrap();
    let run = |args: &[&str], data: &[u8]| {
        let mut child = lab
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(data).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let archive = tar.into_inner().unwrap();
    run(&["build", "-o", "out", "-"], &archive);
    assert_eq!(fs::read(lab.path("out/result")).unwrap(), b"from tar");
    let mut padded = Vec::new();
    for data in archive.chunks(700) {
        let mut gz = flate2::write::GzEncoder::new(&mut padded, flate2::Compression::fast());
        gz.write_all(data).unwrap();
        gz.finish().unwrap();
    }
    padded.resize(padded.len().next_multiple_of(10240), 0);
    run(&["build", "-o", "padded", "-"], &padded);
    assert_eq!(fs::read(lab.path("padded/result")).unwrap(), b"from tar");
    padded.push(1);
    lab.write("ctx/Dockerfile", "FROM scratch\nADD invalid.tgz /\n");
    fs::write(lab.path("ctx/invalid.tgz"), padded).unwrap();
    lab.fails(&["build", "ctx"]);
    run(
        &["build", "-t", "inline", "-"],
        b"FROM scratch\nLABEL src=stdin",
    );
    assert_eq!(lab.inspect("inline")["config"]["Labels"]["src"], "stdin");
    lab.fails(&["build", "-f", "-", "-"]);
}

#[test]
fn triggers_execute_once_with_child_context_and_stage_dependencies() {
    let lab = Lab::new(
        "FROM scratch\nONBUILD ARG WHO=world\nONBUILD COPY msg /message\nONBUILD LABEL child=$WHO\n",
    );
    lab.ok(&["build", "-t", "parent", "ctx"]);
    let parent = lab.inspect("parent");
    assert_eq!(parent["config"]["OnBuild"][1], "COPY msg /message");
    lab.write("ctx/msg", "child");
    lab.write("ctx/Dockerfile", "FROM parent AS child\nFROM child\n");
    lab.ok(&[
        "build",
        "--build-arg",
        "WHO=test",
        "-t",
        "child",
        "-o",
        "out",
        "-o",
        "type=image",
        "ctx",
    ]);
    assert_eq!(fs::read(lab.path("out/message")).unwrap(), b"child");
    assert!(lab.inspect("child")["config"]["OnBuild"].is_null());
    assert_eq!(lab.inspect("child")["config"]["Labels"]["child"], "test");
    assert_eq!(
        lab.inspect("child")["rootfs"]["diff_ids"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    lab.write("ctx/Dockerfile","FROM scratch AS prep\nCOPY msg /file\nFROM scratch AS base\nONBUILD COPY --from=prep /file /triggered\nFROM base\n");
    lab.ok(&["build", "-o", "trigger", "ctx"]);
    assert_eq!(fs::read(lab.path("trigger/triggered")).unwrap(), b"child");
}

#[test]
fn variables_modes_and_stage_cache_filter() {
    let lab = Lab::new(
        "FROM scratch AS a\nARG EMPTY=\nLABEL result=${EMPTY=unused}:${EMPTY:=default}:$EMPTY\nCOPY passwd /etc/passwd\nCOPY --chown=person payload /a\nFROM scratch AS b\nCOPY payload /b\nFROM a\nCOPY --from=b /b /b\n",
    );
    lab.write("ctx/passwd", "person:x:210:777:Example:/tmp:/bin/sh\n");
    lab.write("ctx/payload", "value");
    lab.build();
    assert_eq!(
        lab.inspect("demo")["config"]["Labels"]["result"],
        ":default:default"
    );
    let result = lab.ok(&[
        "build",
        "--no-cache-filter=b",
        "-o",
        "type=tar,dest=fs.tar",
        "ctx",
    ]);
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(log.contains("CACHED COPY payload /a"), "{log}");
    assert!(log.contains("BUILT COPY payload /b"), "{log}");
    let mut tar = tar::Archive::new(fs::File::open(lab.path("fs.tar")).unwrap());
    let file = tar
        .entries()
        .unwrap()
        .map(|e| e.unwrap())
        .find(|e| e.path().unwrap().ends_with("a"))
        .unwrap();
    assert_eq!(
        (file.header().uid().unwrap(), file.header().gid().unwrap()),
        (210, 777)
    );
    lab.write(
        "ctx/Dockerfile",
        "FROM scratch\nENV NEED=${MISSING:?supply_a_value}",
    );
    let output = lab.command().args(["build", "ctx"]).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("supply_a_value"));
}

#[test]
fn scoped_external_and_inline_cache() {
    let lab = Lab::new("FROM scratch\nCOPY unrelated /secret\n");
    lab.write("ctx/unrelated", "unrelated");
    lab.build();
    lab.write(
        "ctx/Dockerfile",
        "FROM scratch AS first\nCOPY data /work\nFROM scratch\nCOPY --from=first /work /app\n",
    );
    lab.write("ctx/data", "payload");
    lab.ok(&[
        "build",
        "-t",
        "cached",
        "--cache-to=type=local,dest=min",
        "--cache-to=type=local,dest=max,mode=max",
        "--cache-to=type=inline",
        "-o",
        "type=oci,dest=archive.tar",
        "ctx",
    ]);
    for (mode, count) in [("min", 1), ("max", 2)] {
        let path = lab.path(mode);
        let index: Value =
            serde_json::from_slice(&fs::read(path.join("index.json")).unwrap()).unwrap();
        let body: Value = serde_json::from_slice(&blob(&path, &index["manifests"][0])).unwrap();
        assert_eq!(body["layers"].as_array().unwrap().len(), count);
        let records: Value = serde_json::from_slice(&blob(&path, &body["config"])).unwrap();
        assert!(records.as_object().unwrap().keys().all(|k| k.len() == 64));
        let result = lab
            .command()
            .env("FLASHBAKE_CACHE", lab.path(&format!("new-{mode}")))
            .args([
                "build",
                "--cache-from",
                &format!("type=local,src={mode}"),
                "ctx",
            ])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{log}");
        assert_eq!(log.matches("CACHED COPY").count(), count, "{log}");
    }
    fs::rename(lab.path("store"), lab.path("old")).unwrap();
    lab.ok(&["load", "-i", "archive.tar"]);
    let hit = lab.ok(&["build", "--cache-from=cached", "-t", "new", "ctx"]);
    assert_eq!(
        String::from_utf8_lossy(&hit.stderr)
            .matches("CACHED COPY")
            .count(),
        1
    );
    assert!(lab.inspect("new").get("io.flashbake.cache.v1").is_none());
    let index: Value =
        serde_json::from_slice(&fs::read(lab.path("min/index.json")).unwrap()).unwrap();
    let body: Value =
        serde_json::from_slice(&blob(&lab.path("min"), &index["manifests"][0])).unwrap();
    let bad = body["layers"][0]["digest"]
        .as_str()
        .unwrap()
        .strip_prefix("sha256:")
        .unwrap();
    lab.write(&format!("min/blobs/sha256/{bad}"), "corrupt");
    fs::rename(lab.path("store"), lab.path("older")).unwrap();
    lab.fails(&["build", "--cache-from=type=local,src=min", "ctx"]);
    assert_eq!(fs::read_dir(lab.path("store/v2/steps")).unwrap().count(), 0);
    lab.ok(&[
        "build",
        "--cache-from=type=local,src=min,ignore-error=true",
        "ctx",
    ]);
}

#[test]
fn queries_and_check_directives_do_not_execute_builds() {
    let lab = Lab::new(
        r#"# check=skip=JSONArgsRecommended;error=true
# base toolchain
FROM unavailable.invalid/image AS base
# LANG language used for compilation
ARG LANG=rust
RUN exit 9
# final consumer
FROM base AS final
CMD echo ok
"#,
    );
    lab.ok(&["build", "--check", "-t", "should-not-exist", "ctx"]);
    lab.fails(&["inspect", "should-not-exist"]);
    let targets = lab.ok(&["build", "--call=targets,format=json", "ctx"]);
    let info: Value = serde_json::from_slice(&targets.stdout).unwrap();
    assert_eq!(info["targets"][0]["description"], "toolchain");
    assert_eq!(info["targets"][1]["default"], true);
    let text = lab.ok(&[
        "build",
        "--call=outline",
        "--build-arg",
        "LANG=private",
        "ctx",
    ]);
    let outline = String::from_utf8_lossy(&text.stdout);
    assert!(
        outline.contains("LANG\trust\tlanguage used for compilation"),
        "{outline}"
    );
    assert!(!outline.contains("private"));
    lab.ok(&["build", "--call=subrequests.describe", "ctx"]);
    lab.fails(&["build", "--call=unknown", "ctx"]);
    let failed = lab
        .command()
        .args([
            "build",
            "--call=check,format=json",
            "--build-arg",
            "BUILDKIT_DOCKERFILE_CHECK=error=false",
            "ctx",
        ])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let json: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(json["warnings"][0]["rule"], "JSONArgsRecommended");
    assert_eq!(json["warnings"][0]["line"], 9);
    lab.write(
        "ctx/Dockerfile",
        "# check=error=true\nFROM scratch as Bad\nCMD echo x\n",
    );
    lab.fails(&["build", "ctx"]);
    lab.ok(&[
        "build",
        "--build-arg",
        "BUILDKIT_DOCKERFILE_CHECK=skip=all;error=true",
        "ctx",
    ]);
    lab.write("ctx/Dockerfile", "FROM scratch\nCOPY --from=2 /x /out\n");
    lab.fails(&["build", "--check", "ctx"]);
    for folder in ["steps", "bases", "snapshots"] {
        assert_eq!(
            fs::read_dir(lab.path(&format!("store/v2/{folder}")))
                .unwrap()
                .count(),
            0
        );
    }
}

#[test]
fn backtick_directive_and_machine_progress() {
    let lab = Lab::new(
        r#"# escape=`
FROM scratch
ARG FILE=test
ENV ROOT=C:\work\data `
    LITERAL=`$FILE
LABEL VALUE="C:\path\to\file"
CMD echo one `
  # ignored continuation comment
  two
"#,
    );
    let out = lab.ok(&[
        "build",
        "-t",
        "win",
        "--platform=windows/amd64",
        "--progress=rawjson",
        "ctx",
    ]);
    for event in String::from_utf8_lossy(&out.stderr).lines() {
        let v: Value = serde_json::from_str(event).unwrap();
        assert!(v["vertexes"].is_array());
    }
    let config = lab.inspect("win");
    let env = config["config"]["Env"].as_array().unwrap();
    assert!(env.contains(&Value::from(r"ROOT=C:\work\data")), "{env:?}");
    assert!(env.contains(&Value::from("LITERAL=$FILE")));
    assert_eq!(config["config"]["Labels"]["VALUE"], r"C:\path\to\file");
    assert_eq!(config["config"]["Cmd"][0], "cmd");
    assert_eq!(config["config"]["Cmd"][3], "echo one   two");
    let invalid = lab
        .command()
        .args(["build", "--progress=rawjson", "--platform"])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    // A status event, such as the selected runtime, can come first.
    let errors: Vec<String> = String::from_utf8_lossy(&invalid.stderr)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter_map(|v| v["vertexes"][0]["error"].as_str().map(str::to_owned))
        .collect();
    assert!(
        errors.len() == 1 && errors[0].contains("--platform"),
        "{errors:?}"
    );
    let tty = lab.ok(&["build", "--progress=tty", "ctx"]);
    assert!(String::from_utf8_lossy(&tty.stderr).contains("\x1b[2K"));
}

#[test]
fn explicit_frontend_adapter_is_exact_and_isolated() {
    let lab = Lab::new("# syntax=example.invalid/local:v2\nCUSTOM FORMAT\n");
    lab.write(
        "adapter",
        r#"#!/bin/sh
set -eu
test -z "${UNRELATED_SECRET-}"
grep -q 'CUSTOM FORMAT'
echo 'FROM scratch'
echo 'LABEL adapter=ok'
"#,
    );
    fs::set_permissions(lab.path("adapter"), fs::Permissions::from_mode(0o755)).unwrap();
    lab.write(
        "adapters.json",
        &serde_json::json!({"example.invalid/local:v2":lab.path("adapter")}).to_string(),
    );
    let run = || {
        lab.command()
            .env("FLASHBAKE_FRONTENDS", lab.path("adapters.json"))
            .env("UNRELATED_SECRET", "not-for-adapter")
            .args(["build", "-t", "adapted", "ctx"])
            .output()
            .unwrap()
    };
    let result = run();
    assert!(result.status.success(), "{:?}", result);
    assert_eq!(lab.inspect("adapted")["config"]["Labels"]["adapter"], "ok");
    lab.write(
        "ctx/Dockerfile",
        "# syntax=example.invalid/local:v3\nCUSTOM FORMAT\n",
    );
    assert!(!run().status.success());
    // An unrecognized frontend can assign a different meaning to a valid
    // Dockerfile. Native checks cannot silently certify that input.
    lab.write(
        "ctx/Dockerfile",
        "# syntax=example.invalid/local:v3\nFROM scratch\n",
    );
    lab.fails(&["build", "--check", "ctx"]);
    lab.fails(&["build", "--call=targets", "ctx"]);
}

#[test]
fn attestations_bind_platform_manifests_and_describe_real_files() {
    let lab = Lab::new("FROM scratch\nCOPY tree /\n");
    lab.write("ctx/tree/file", "data");
    lab.write("ctx/tree/lib/apk/db/installed", "P:busybox\nV:1.37.0\n\n");
    lab.write("ctx/tree/var/lib/dpkg/status","Package: example\nVersion: 2\nStatus: install ok installed\n\nPackage: removed\nVersion: 1\nStatus: deinstall ok config-files\n");
    let build = [
        "build",
        "--platform=linux/arm64",
        "--platform=linux/amd64",
        "--provenance=mode=max",
        "--attest=type=sbom",
        "--build-arg=SOURCE_DATE_EPOCH=12345678",
        "--build-arg=TOKEN=argument-private",
        "--build-arg=HTTP_PROXY=http://private.invalid:3128",
        "-t",
        "inventory",
        "-o",
        "type=oci,dest=attest.tar",
        "-o",
        "type=local,dest=files",
        "ctx",
    ];
    lab.ok(&build);
    let bytes = fs::read(lab.path("attest.tar")).unwrap();
    lab.ok(&build);
    assert_eq!(bytes, fs::read(lab.path("attest.tar")).unwrap());
    let root = lab.path("layout");
    tar::Archive::new(&bytes[..]).unpack(&root).unwrap();
    let index = lab.inspect("inventory");
    assert_eq!(index["manifests"].as_array().unwrap().len(), 4);
    for (i, p) in ["arm64", "amd64"].into_iter().enumerate() {
        let subject = index["manifests"][i]["digest"].as_str().unwrap();
        let pointer = &index["manifests"][2 + i];
        assert_eq!(
            pointer["annotations"]["vnd.docker.reference.digest"],
            subject
        );
        assert_eq!(pointer["platform"]["os"], "unknown");
        let body: Value = serde_json::from_slice(&blob(&root, pointer)).unwrap();
        for (j, name) in ["provenance.json", "sbom.spdx.json"]
            .into_iter()
            .enumerate()
        {
            let layer = &body["layers"][j];
            assert_eq!(layer["mediaType"], "application/vnd.in-toto+json");
            let raw = blob(&root, layer);
            assert_eq!(
                raw,
                fs::read(lab.path(&format!("files/linux_{p}/{name}"))).unwrap()
            );
            let text = String::from_utf8_lossy(&raw);
            assert!(!text.contains("argument-private") && !text.contains("private.invalid"));
            let statement: Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(statement["subject"][0]["digest"]["sha256"], &subject[7..]);
            assert_eq!(
                statement["predicateType"],
                layer["annotations"]["in-toto.io/predicate-type"]
            );
            let predicate = &statement["predicate"];
            if j == 0 {
                assert_eq!(
                    predicate["buildDefinition"]["externalParameters"]["platform"],
                    format!("linux/{p}")
                );
                assert_eq!(
                    predicate["buildDefinition"]["resolvedDependencies"][0]["digest"]["sha256"],
                    hex::encode(Sha256::digest("FROM scratch\nCOPY tree /\n"))
                );
                assert!(text.contains("TOKEN"));
            } else {
                assert_eq!(predicate["spdxVersion"], "SPDX-2.3");
                assert_eq!(predicate["files"].as_array().unwrap().len(), 3);
                let file = &predicate["files"][0];
                assert_eq!(file["fileName"], "./file");
                assert_eq!(
                    file["checksums"][1]["checksumValue"],
                    hex::encode(Sha256::digest("data"))
                );
                assert_eq!(predicate["packages"][1]["name"], "busybox");
                assert_eq!(predicate["packages"][2]["name"], "example");
                assert!(!text.contains("removed"));
            }
        }
    }
    fs::rename(lab.path("store"), lab.path("old-store")).unwrap();
    lab.ok(&["load", "-i", "attest.tar"]);
    assert_eq!(lab.inspect("inventory"), index);
    lab.ok(&["prune", "--all"]);
    lab.ok(&["save", "inventory", "-o", "again.tar"]);
    lab.ok(&["inspect", "inventory", "--platform=linux/amd64"]);
    lab.write("ctx/Dockerfile", "FROM inventory\nLABEL derived=true\n");
    lab.ok(&[
        "build",
        "--sbom=false",
        "--attest=type=provenance,mode=min",
        "--platform=linux/amd64",
        "-o",
        "type=local,dest=derived",
        "ctx",
    ]);
    let doc: Value =
        serde_json::from_slice(&fs::read(lab.path("derived/provenance.json")).unwrap()).unwrap();
    assert_eq!(
        doc["predicate"]["buildDefinition"]["resolvedDependencies"][1]["digest"]["sha256"],
        &index["manifests"][1]["digest"].as_str().unwrap()[7..]
    );
    assert!(!lab.path("derived/sbom.spdx.json").exists());
    lab.fails(&["build", "--attest=type=made-up", "ctx"]);
}

#[test]
fn excluded_parent_can_select_only_reincluded_descendants() {
    let lab = Lab::new("FROM scratch\nCOPY dir /all\nCOPY dir/deep /deep\nCOPY dir/* /wildcard\n");
    lab.write("ctx/dir/deep/tmp/a.log", "keep");
    lab.write("ctx/dir/deep/tmp/b.log", "ignored");
    lab.write("ctx/dir/deep/file", "ignored");
    lab.write("ctx/dir/other/file", "ignored");
    lab.write(
        "ctx/.dockerignore",
        "\u{feff}# initial exclude\ndir/\n!dir/deep/**\n**/file\n**/*.log\n!dir/deep/tmp/a.log\n",
    );
    lab.ok(&["build", "-o", "out", "ctx"]);
    for prefix in ["all/deep", "deep", "wildcard"] {
        let root = lab.path(&format!("out/{prefix}"));
        assert_eq!(fs::read(root.join("tmp/a.log")).unwrap(), b"keep");
        assert!(!root.join("tmp/b.log").exists() && !root.join("file").exists());
    }
    assert!(!lab.path("out/all/other").exists());
    lab.write("ctx/.dockerignore", "dir\n!dir/deep/tmp/a.log\n");
    lab.ok(&["build", "-o", "nested", "ctx"]);
    assert_eq!(
        fs::read(lab.path("nested/wildcard/tmp/a.log")).unwrap(),
        b"keep"
    );
    lab.write("ctx/Dockerfile", "FROM scratch\nCOPY dir/other /leak\n");
    lab.fails(&["build", "ctx"]);
}

#[test]
fn windows_copy_uses_windows_layers_and_logical_paths() {
    let lab = Lab::new(
        r#"# escape=`
FROM --platform=windows/amd64 scratch AS windows
USER ContainerUser
WORKDIR C:\first
WORKDIR ..\app
COPY message .\
COPY links C:\app\links\
FROM scratch
COPY --from=windows C:\app\message /message
"#,
    );
    lab.write("ctx/message", "from Windows");
    lab.write("ctx/links/one", "linked");
    fs::hard_link(lab.path("ctx/links/one"), lab.path("ctx/links/two")).unwrap();
    lab.ok(&[
        "build",
        "--platform=windows/amd64",
        "--target=windows",
        "-t",
        "win",
        "-o",
        "type=oci,dest=win.tar",
        "-o",
        "type=local,dest=win",
        "ctx",
    ]);
    assert_eq!(lab.inspect("win")["config"]["WorkingDir"], r"C:\app");
    assert_eq!(
        fs::read_to_string(lab.path("win/app/message")).unwrap(),
        "from Windows"
    );
    assert!(!lab.path("win/Files").exists());
    assert!(!lab.path("win/Hives").exists());
    let root = lab.path("archive");
    tar::Archive::new(fs::File::open(lab.path("win.tar")).unwrap())
        .unpack(&root)
        .unwrap();
    let index: Value = serde_json::from_slice(&fs::read(root.join("index.json")).unwrap()).unwrap();
    let manifest: Value = serde_json::from_slice(&blob(&root, &index["manifests"][0])).unwrap();
    let mut linked = false;
    for desc in manifest["layers"].as_array().unwrap() {
        let data = blob(&root, desc);
        let mut archive = tar::Archive::new(GzDecoder::new(&data[..]));
        let mut names = Vec::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().into_owned();
            let dir = entry.header().entry_type().is_dir();
            let attrs = entry
                .pax_extensions()
                .unwrap()
                .unwrap()
                .map(|attr| {
                    let attr = attr.unwrap();
                    (
                        attr.key().unwrap().to_owned(),
                        attr.value().unwrap().to_owned(),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>();
            assert_eq!(attrs["MSWINDOWS.fileattr"], if dir { "16" } else { "32" });
            if name == Path::new("Files/app/message") {
                assert!(attrs.contains_key("MSWINDOWS.rawsd"));
            }
            if entry.header().entry_type().is_hard_link() {
                linked = true;
                assert_eq!(
                    entry.link_name().unwrap().unwrap().as_ref(),
                    Path::new("Files/app/links/one")
                );
            }
            names.push(name);
        }
        assert_eq!(names[0], Path::new("Hives"));
        assert_eq!(names[1], Path::new("Files"));
        assert!(names[2..].iter().all(|n| n.starts_with("Files")));
    }
    assert!(linked);
    lab.ok(&[
        "build",
        "--platform=linux/amd64",
        "-o",
        "type=local,dest=out",
        "ctx",
    ]);
    assert_eq!(
        fs::read_to_string(lab.path("out/message")).unwrap(),
        "from Windows"
    );
    lab.write("ctx/Dockerfile", "FROM scratch\nWORKDIR D:/invalid");
    lab.fails(&["build", "--platform=windows/amd64", "ctx"]);
}

#[test]
fn populated_local_export_preserves_neighbors_and_handles_conflicts() {
    let lab = Lab::new("FROM scratch\nCOPY src /folder\n");
    lab.write("ctx/src/data", &"0123456789".repeat(128 * 1024));
    fs::hard_link(lab.path("ctx/src/data"), lab.path("ctx/src/link")).unwrap();
    lab.write("out/folder/neighbor", "untouched");
    lab.write("outside/data", "untouched");
    symlink("../../outside/data", lab.path("out/folder/data")).unwrap();
    let args = [
        "build",
        "--build-arg=SOURCE_DATE_EPOCH=1234567890",
        "-o",
        "type=local,dest=out",
        "ctx",
    ];
    lab.ok(&args);
    use std::os::unix::fs::MetadataExt;
    let data = fs::metadata(lab.path("out/folder/data")).unwrap();
    assert_eq!(data.len(), 10 * 128 * 1024);
    assert_eq!(
        data.ino(),
        fs::metadata(lab.path("out/folder/link")).unwrap().ino()
    );
    assert_eq!(data.mtime(), 1234567890);
    for file in ["out/folder/neighbor", "outside/data"] {
        assert_eq!(fs::read_to_string(lab.path(file)).unwrap(), "untouched");
    }
    fs::remove_file(lab.path("out/folder/data")).unwrap();
    lab.write("out/folder/data/keep", "important");
    lab.fails(&args);
    assert_eq!(
        fs::read_to_string(lab.path("out/folder/data/keep")).unwrap(),
        "important"
    );
    symlink("outside", lab.path("redirect")).unwrap();
    lab.fails(&["build", "-o", "redirect", "ctx"]);
    assert!(!lab.path("outside/folder").exists());
}

#[test]
fn readonly_layers_survive_local_and_tar_exports() {
    let lab = Lab::new(
        "FROM scratch\nCOPY --chmod=0555 src /ro\nCOPY --chmod=0000 payload /ro/sub/hidden\n",
    );
    lab.write("ctx/src/sub/visible", "visible");
    lab.write("ctx/payload", "hidden");
    let args = [
        "build",
        "-o",
        "type=local,dest=out",
        "-o",
        "type=tar,dest=out.tar",
        "ctx",
    ];
    for _ in 0..2 {
        lab.ok(&args);
        let mut archive = tar::Archive::new(fs::File::open(lab.path("out.tar")).unwrap());
        let mut count = 0;
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let rel = entry.path().unwrap().into_owned();
            let mode = if rel == Path::new("ro/sub/hidden") {
                0
            } else {
                0o555
            };
            let md = fs::symlink_metadata(lab.path("out").join(&rel)).unwrap();
            assert_eq!(md.permissions().mode() & 0o777, mode, "{rel:?}");
            assert_eq!(entry.header().mode().unwrap() & 0o777, mode, "{rel:?}");
            if mode == 0 {
                let mut payload = String::new();
                entry.read_to_string(&mut payload).unwrap();
                assert_eq!(payload, "hidden");
            }
            count += 1;
        }
        assert_eq!(count, 4);
    }
    for dir in ["out/ro", "out/ro/sub"] {
        fs::set_permissions(lab.path(dir), fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn portable_devices_survive_add_stage_copy_and_tar_without_mknod() {
    let lab = Lab::new(
        "FROM scratch AS source\nADD devices.tar /devs/\nFROM scratch\nCOPY --from=source /devs /result/\n",
    );
    let mut tar = tar::Builder::new(fs::File::create(lab.path("ctx/devices.tar")).unwrap());
    for (name, kind, major, minor) in [
        ("char", tar::EntryType::Char, 1, 3),
        ("block", tar::EntryType::Block, 7, 42),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_device_major(major).unwrap();
        h.set_device_minor(minor).unwrap();
        h.set_mode(0o640);
        h.set_uid(13);
        h.set_gid(14);
        h.set_mtime(0);
        h.set_size(0);
        tar.append_data(&mut h, name, std::io::empty()).unwrap();
    }
    tar.finish().unwrap();
    lab.ok(&["build", "-o", "type=tar,dest=out.tar", "ctx"]);
    let mut archive = tar::Archive::new(fs::File::open(lab.path("out.tar")).unwrap());
    let mut devices = 0;
    for entry in archive.entries().unwrap() {
        let entry = entry.unwrap();
        let h = entry.header();
        let (kind, major, minor) = match entry.path().unwrap().to_str().unwrap() {
            "result/char" => (tar::EntryType::Char, 1, 3),
            "result/block" => (tar::EntryType::Block, 7, 42),
            _ => continue,
        };
        assert_eq!(h.entry_type(), kind);
        assert_eq!(h.device_major().unwrap(), Some(major));
        assert_eq!(h.device_minor().unwrap(), Some(minor));
        assert_eq!((h.uid().unwrap(), h.gid().unwrap()), (13, 14));
        assert_eq!(h.mode().unwrap(), 0o640);
        devices += 1;
    }
    assert_eq!(devices, 2);
}

#[test]
fn build_checks_report_source_rules_without_exposing_values() {
    // These rules and counts are also exercised against Docker Buildx.
    let lab = Lab::new(
        r#"FROM scratch AS prep
ARG MY_SECRET
ENV PASSWORD sensitive-value
LABEL k hello
ARG TOKEN
Env test=ok
ENV PATH=$PAHT:/foo
RUN echo $FROM_RUNTIME
EXPOSE 80/TCP 8080:80
COPY file /x
"#,
    );
    lab.write("ctx/.dockerignore", "file\nhidden\n!hidden/kept\n");
    lab.write("ctx/file", "payload");
    lab.write("ctx/hidden/kept", "payload");
    let check = || {
        let out = lab
            .command()
            .args(["build", "--call=check,format=json", "ctx"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(!parsed.to_string().contains("sensitive-value"));
        let mut counts = std::collections::BTreeMap::new();
        for warning in parsed["warnings"].as_array().unwrap() {
            assert!(warning["line"].as_u64().unwrap() > 0);
            *counts
                .entry(warning["rule"].as_str().unwrap().to_owned())
                .or_insert(0) += 1;
        }
        counts
    };
    let counts = check();
    assert_eq!(counts.len(), 7, "{counts:?}");
    assert_eq!(counts["SecretsUsedInArgOrEnv"], 3);
    assert_eq!(counts["LegacyKeyValueFormat"], 2);
    for rule in [
        "ExposeProtoCasing",
        "ExposeInvalidFormat",
        "ConsistentInstructionCasing",
        "CopyIgnoredFile",
        "UndefinedVar",
    ] {
        assert_eq!(counts[rule], 1, "{counts:?}");
    }
    lab.write(
        "ctx/Dockerfile",
        r#"# check=experimental=all

# Bad
FROM scratch AS prep
ARG MY_SECRET_FILE
ARG PASSWORDS
ARG API_KEY
ARG SOME_TOKEN_ID
ARG PRIVATE_KEY
ARG TOKEN
ARG SIGNING_KEY
ARG AWS_ACCESS_KEY_ID
ARG SECRET_KEY
ARG FLOW
ENV TEST=$UNKNOWN ALT=${FALLBACK:-fallback} LITERAL='$LIT' FOO=\$FOO
ENV HOME=$HOME PATH=$PATH
RUN echo hey \

  && echo "$ANY"
FROM prep AS another
ENV MORE=$TEST AA=$FLOW
EXPOSE 80/TCP 8080:80
COPY file /x
"#,
    );
    let counts = check();
    assert_eq!(counts.values().sum::<i32>(), 15, "{counts:?}");
    assert_eq!(counts["InvalidDefinitionDescription"], 1);
    assert_eq!(counts["SecretsUsedInArgOrEnv"], 7);
    assert_eq!(counts["NoEmptyContinuation"], 1);
    assert_eq!(counts["UndefinedVar"], 3);
    lab.write("ctx/Dockerfile", "# check=skip=all;experimental=InvalidDefinitionDescription\n\n# Bad\nFROM scratch AS test\nENV SECRET=sensitive-value\n");
    assert_eq!(
        check(),
        std::collections::BTreeMap::from([("InvalidDefinitionDescription".into(), 1)])
    );
    lab.write("ctx/Dockerfile", "ARG BASE\nFROM $BASE\n");
    assert_eq!(check()["InvalidDefaultArgInFrom"], 1);
    lab.write(
        "ctx/Dockerfile",
        "FROM scratch\nCOPY hidden/ /public/\nCOPY hidden/kept /x\nEXPOSE 80/tcp\n",
    );
    lab.ok(&["build", "--check", "ctx"]);
    lab.write("ctx/Dockerfile", "FROM scratch\nEXPOSE 445/TCP\n");
    lab.ok(&["build", "-t", "exposed", "ctx"]);
    assert!(lab.inspect("exposed")["config"]["ExposedPorts"]["445/tcp"].is_object());
}

#[test]
fn no_cache_copy_seeds_normal_cache_and_records_accounts() {
    let lab =
        Lab::new("FROM scratch\nCOPY accounts/ /etc/\nCOPY --chown=app:team data /app/data\n");
    lab.write(
        "ctx/accounts/passwd",
        "app:x:123:456:app:/home/app:/bin/sh\n",
    );
    lab.write("ctx/accounts/group", "team:x:321:app\n");
    lab.write("ctx/data", "content");
    symlink("passwd", lab.path("ctx/accounts/link")).unwrap();
    let first = lab.ok(&["build", "--no-cache", "-t", "demo", "ctx"]);
    assert_eq!(
        String::from_utf8_lossy(&first.stderr)
            .matches("BUILT COPY")
            .count(),
        2
    );
    let indexes = fs::read_dir(lab.path("store/v2/indexes")).unwrap();
    assert_eq!(indexes.count(), 2);
    let hit = lab.ok(&[
        "build",
        "-t",
        "demo",
        "-o",
        "type=oci,dest=image.tar",
        "ctx",
    ]);
    assert_eq!(
        String::from_utf8_lossy(&hit.stderr)
            .matches("CACHED COPY")
            .count(),
        2
    );
    let root = tempdir().unwrap();
    tar::Archive::new(fs::File::open(lab.path("image.tar")).unwrap())
        .unpack(root.path())
        .unwrap();
    let index: Value =
        serde_json::from_slice(&fs::read(root.path().join("index.json")).unwrap()).unwrap();
    let manifest: Value =
        serde_json::from_slice(&blob(root.path(), &index["manifests"][0])).unwrap();
    let data = blob(root.path(), &manifest["layers"][1]);
    let mut layer = tar::Archive::new(GzDecoder::new(&data[..]));
    for entry in layer.entries().unwrap() {
        let entry = entry.unwrap();
        assert_eq!(entry.header().uid().unwrap(), 123);
        assert_eq!(entry.header().gid().unwrap(), 321);
    }
}

#[test]
fn stat_cache_invalidates_same_size_edits_and_is_optional() {
    let lab = Lab::new("FROM scratch\nCOPY data /data");
    lab.write("ctx/data", "first");
    let build = |skip: bool| {
        let mut cmd = lab.command();
        cmd.env("FLASHBAKE_STAT_CACHE", "1").args(["build", "-q"]);
        if skip {
            cmd.arg("--no-cache");
        }
        let out = cmd.arg("ctx").output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    let first = build(false);
    assert_eq!(first, build(false));
    let path = lab.path("ctx/data");
    let modified = path.metadata().unwrap().modified().unwrap();
    lab.write("ctx/data", "other");
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let changed = build(false);
    assert_ne!(first, changed);
    assert_eq!(changed, build(true));
    assert_eq!(changed, lab.ok(&["build", "-q", "ctx"]).stdout);
    let sidecar = fs::read_dir(lab.path("store/v2/context"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(sidecar, b"damaged").unwrap();
    assert_eq!(changed, build(false));
}

#[test]
fn nested_ignore_rules_keep_late_reinclusions_and_merge_local_output() {
    let lab = Lab::new("FROM scratch\nCOPY . /");
    lab.write(
        "ctx/.dockerignore",
        "subtree\n!subtree/deep/keep\nsubtree/deep/keep/private\n*.tmp\n!final.tmp\n",
    );
    lab.write("ctx/subtree/deep/keep/public", "ok");
    lab.write("ctx/subtree/deep/keep/private/x", "hidden");
    lab.write("ctx/subtree/other", "hidden");
    lab.write("ctx/final.tmp", "yes");
    lab.write("ctx/other.tmp", "hidden");
    lab.write("out/unrelated", "old");
    lab.ok(&["build", "-o", "out", "ctx"]);
    for missing in [
        "out/subtree/deep/keep/private",
        "out/subtree/other",
        "out/other.tmp",
    ] {
        assert!(!lab.path(missing).exists(), "{missing}");
    }
    for (name, value) in [
        ("out/subtree/deep/keep/public", "ok"),
        ("out/final.tmp", "yes"),
        ("out/unrelated", "old"),
    ] {
        assert_eq!(fs::read_to_string(lab.path(name)).unwrap(), value);
    }
}

#[test]
fn parallel_gzip_is_reproducible_and_decodes_as_one_member() {
    let lab = Lab::new("FROM scratch\nCOPY data /file");
    let payload: Vec<u8> = (0..2_100_001u32)
        .map(|i| (i.wrapping_mul(1234567) >> 12) as u8)
        .collect();
    fs::write(lab.path("ctx/data"), &payload).unwrap();
    for level in [0, 2, 9] {
        let build = || {
            lab.ok(&[
                "build",
                "--no-cache",
                "-o",
                &format!("type=oci,dest=image.tar,compression-level={level}"),
                "ctx",
            ]);
            fs::read(lab.path("image.tar")).unwrap()
        };
        let bytes = build();
        assert_eq!(bytes, build());
        let root = tempdir().unwrap();
        tar::Archive::new(&bytes[..]).unpack(root.path()).unwrap();
        let index: Value =
            serde_json::from_slice(&fs::read(root.path().join("index.json")).unwrap()).unwrap();
        let manifest: Value =
            serde_json::from_slice(&blob(root.path(), &index["manifests"][0])).unwrap();
        let config: Value =
            serde_json::from_slice(&blob(root.path(), &manifest["config"])).unwrap();
        let data = blob(root.path(), &manifest["layers"][0]);
        let mut raw = Vec::new();
        GzDecoder::new(&data[..]).read_to_end(&mut raw).unwrap();
        assert_eq!(
            config["rootfs"]["diff_ids"][0],
            format!("sha256:{}", hex::encode(Sha256::digest(&raw)))
        );
        assert_eq!(&raw[512..512 + payload.len()], &payload);
    }
}

#[test]
fn seekable_stage_copy_handles_long_names_and_rebuilds_an_invalid_index() {
    let lab = Lab::new("");
    let name = "tool".repeat(36);
    lab.write("ctx/tree/a", "first");
    lab.write(&format!("ctx/tree/{name}"), "wanted");
    lab.write("ctx/tree/z", "last");
    for dest in ["first", "second"] {
        lab.write(
            "ctx/Dockerfile",
            &format!(
                "FROM scratch AS source\nCOPY tree /out\nFROM scratch\nCOPY --from=source /out/{name} /{dest}\n"
            ),
        );
        let run = lab
            .command()
            .env("FLASHBAKE_TIMINGS", "1")
            .args(["build", "-o", dest, "ctx"])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&run.stderr);
        assert!(
            run.status.success() && log.contains("stream stage file"),
            "{log}"
        );
        assert_eq!(
            fs::read_to_string(lab.path(&format!("{dest}/{dest}"))).unwrap(),
            "wanted"
        );
        if dest == "first" {
            for path in fs::read_dir(lab.path("store/v2/indexes")).unwrap() {
                fs::write(path.unwrap().path(), b"broken index").unwrap();
            }
        } else {
            assert!(log.contains("CACHED COPY tree"), "{log}");
        }
    }
}

#[test]
fn independent_stages_share_an_ancestor_and_preserve_copy_order() {
    let lab = Lab::new(
        "FROM scratch AS common\nCOPY shared /shared\n\
         FROM common AS left\nCOPY left /output\n\
         FROM common AS right\nCOPY right /output\n\
         FROM scratch AS unused\nCOPY missing /missing\n\
         FROM common\nCOPY --from=left /output /both\n\
         COPY --from=right /output /both\nCOPY --from=left /shared /again\n",
    );
    lab.write("ctx/shared", "same");
    lab.write("ctx/left", "one");
    lab.write("ctx/right", "two");
    let cold = lab.ok(&["build", "-q", "--no-cache", "-o", "out", "ctx"]);
    assert_eq!(fs::read_to_string(lab.path("out/both")).unwrap(), "two");
    assert_eq!(fs::read_to_string(lab.path("out/again")).unwrap(), "same");
    assert_eq!(lab.ok(&["build", "-q", "ctx"]).stdout, cold.stdout);
}

type Entry = (String, u8, u32, u64, u64, u64, Vec<u8>, Option<String>);

fn entries(reader: impl Read) -> Vec<Entry> {
    let mut list = Vec::new();
    for entry in tar::Archive::new(reader).entries().unwrap() {
        let mut entry = entry.unwrap();
        let mut content = Vec::new();
        entry.read_to_end(&mut content).unwrap();
        let h = entry.header();
        list.push((
            entry.path().unwrap().display().to_string(),
            h.entry_type().as_byte(),
            h.mode().unwrap(),
            h.uid().unwrap(),
            h.gid().unwrap(),
            h.mtime().unwrap(),
            content,
            entry.link_name().unwrap().map(|l| l.display().to_string()),
        ));
    }
    list
}

/// Compressed size and entries of every layer in an OCI archive.
fn oci_layers(archive: &Path) -> Vec<(u64, Vec<Entry>)> {
    let root = tempdir().unwrap();
    tar::Archive::new(fs::File::open(archive).unwrap())
        .unpack(root.path())
        .unwrap();
    let index: Value =
        serde_json::from_slice(&fs::read(root.path().join("index.json")).unwrap()).unwrap();
    let manifest: Value =
        serde_json::from_slice(&blob(root.path(), &index["manifests"][0])).unwrap();
    manifest["layers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            let data = blob(root.path(), d);
            (data.len() as u64, entries(GzDecoder::new(&data[..])))
        })
        .collect()
}

fn names(layer: &[Entry]) -> Vec<&str> {
    layer.iter().map(|e| e.0.trim_end_matches('/')).collect()
}

/// Build with a recipe kept outside the context, so every variant copies
/// exactly the same context. Returns the layers and the flattened rootfs.
fn build_variant(lab: &Lab, name: &str, recipe: &str) -> (Vec<(u64, Vec<Entry>)>, Vec<Entry>) {
    lab.write(&format!("{name}.Dockerfile"), recipe);
    lab.ok(&[
        "build",
        "-q",
        "-f",
        &format!("{name}.Dockerfile"),
        "-o",
        &format!("type=oci,dest={name}.tar"),
        "-o",
        &format!("type=tar,dest={name}-fs.tar"),
        "ctx",
    ]);
    let mut fs = entries(fs::File::open(lab.path(&format!("{name}-fs.tar"))).unwrap());
    fs.sort_by(|a, b| a.0.cmp(&b.0));
    (oci_layers(&lab.path(&format!("{name}.tar"))), fs)
}

fn dependency_context(lab: &Lab) {
    let noise: Vec<u8> = (0..300_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    fs::create_dir_all(lab.path("ctx/a/sub")).unwrap();
    fs::write(lab.path("ctx/a/big"), &noise).unwrap();
    for i in 0..40 {
        lab.write(&format!("ctx/a/sub/f{i}"), &format!("module {i}"));
    }
    symlink("big", lab.path("ctx/a/alias")).unwrap();
    lab.write("ctx/a/h1", "shared inode");
    fs::hard_link(lab.path("ctx/a/h1"), lab.path("ctx/a/h2")).unwrap();
    lab.write("ctx/server.js", "console.log(1)");
    // Directories with a non-default mode are kept in the layer. Do not let
    // the umask of the machine decide that (Debian gives users 002).
    for dir in ["ctx/a", "ctx/a/sub"] {
        fs::set_permissions(lab.path(dir), fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn copy_leaves_out_files_the_parent_layer_already_has() {
    let lab = Lab::new("");
    dependency_context(&lab);
    let (layers, rootfs) = build_variant(&lab, "dedup", "FROM scratch\nCOPY a ./a\nCOPY . .\n");
    let (reference, expected) = build_variant(
        &lab,
        "reference",
        "FROM scratch\nCOPY a ./a\nCOPY --link . .\n",
    );
    // COPY --link keeps every file; the merged trees are identical anyway.
    assert_eq!(rootfs, expected);
    assert_eq!(layers[0].1, reference[0].1);
    let full = names(&reference[1].1);
    for path in ["a/big", "a/alias", "a/sub/f7", "a/h1", "server.js"] {
        assert!(full.contains(&path), "{path} in {full:?}");
    }
    let kept = names(&layers[1].1);
    for path in ["a/big", "a/alias", "a/sub", "a/sub/f7"] {
        assert!(!kept.contains(&path), "{path} in {kept:?}");
    }
    // Shared inodes are written as a hard link pair and always kept.
    for path in ["a/h1", "a/h2", "server.js"] {
        assert!(kept.contains(&path), "{path} in {kept:?}");
    }
    assert!(layers[1].0 * 10 < reference[1].0, "{layers:?}");

    // A dependency change reaches the first layer only, an application
    // change the second layer only. Both trees stay complete.
    lab.write("ctx/a/sub/f3", "changed");
    let (changed, rootfs) = build_variant(&lab, "dedup", "FROM scratch\nCOPY a ./a\nCOPY . .\n");
    let (_, expected) = build_variant(
        &lab,
        "reference",
        "FROM scratch\nCOPY a ./a\nCOPY --link . .\n",
    );
    assert_eq!(rootfs, expected);
    assert_ne!(changed[0].1, layers[0].1);
    assert!(!names(&changed[1].1).contains(&"a/sub/f3"));
    let f3 = rootfs.iter().find(|e| e.0 == "a/sub/f3").unwrap();
    assert_eq!(f3.6, b"changed");
    lab.write("ctx/server.js", "console.log(2)");
    let (app, rootfs) = build_variant(&lab, "dedup", "FROM scratch\nCOPY a ./a\nCOPY . .\n");
    assert_eq!(app[0].1, changed[0].1);
    assert_eq!(names(&app[1].1), names(&changed[1].1));
    let server = rootfs.iter().find(|e| e.0 == "server.js").unwrap();
    assert_eq!(server.6, b"console.log(2)");
}

#[test]
fn copy_keeps_files_whose_metadata_or_parent_differs() {
    let lab = Lab::new("");
    dependency_context(&lab);
    // Different mode or owner: the second layer must carry the files.
    for (name, recipe) in [
        ("chmod", "FROM scratch\nCOPY a ./a\nCOPY --chmod=600 . .\n"),
        ("chown", "FROM scratch\nCOPY a ./a\nCOPY --chown=5:6 . .\n"),
        ("elsewhere", "FROM scratch\nCOPY a ./b\nCOPY . .\n"),
    ] {
        let (layers, _) = build_variant(&lab, name, recipe);
        let kept = names(&layers[1].1);
        assert!(kept.contains(&"a/big"), "{name}: {kept:?}");
        assert!(kept.contains(&"a/sub/f7"), "{name}: {kept:?}");
    }
    // A directory replaced by a symlink in between hides its old files.
    fs::create_dir(lab.path("ctx/swap")).unwrap();
    symlink("elsewhere", lab.path("ctx/swap/sub")).unwrap();
    let (layers, rootfs) = build_variant(
        &lab,
        "replaced",
        "FROM scratch\nCOPY a ./a\nCOPY swap/ ./a/\nCOPY . .\n",
    );
    let (_, expected) = build_variant(
        &lab,
        "replaced-reference",
        "FROM scratch\nCOPY a ./a\nCOPY swap/ ./a/\nCOPY --link . .\n",
    );
    assert_eq!(rootfs, expected);
    let kept = names(&layers[2].1);
    assert!(!kept.contains(&"a/big"), "{kept:?}");
    assert!(
        kept.contains(&"a/sub") && kept.contains(&"a/sub/f7"),
        "{kept:?}"
    );
}

#[test]
fn copy_cache_entries_never_cross_parent_layers() {
    let lab = Lab::new("");
    dependency_context(&lab);
    let (deduplicated, _) = build_variant(&lab, "dedup", "FROM scratch\nCOPY a ./a\nCOPY . .\n");
    assert!(!names(&deduplicated[1].1).contains(&"a/big"));
    // Same instruction, same context, different parent: a separate layer.
    let (alone, rootfs) = build_variant(&lab, "alone", "FROM scratch\nCOPY . .\n");
    assert!(names(&alone[0].1).contains(&"a/big"));
    assert!(rootfs.iter().any(|e| e.0 == "a/sub/f7"));
    // And the other way around, from the populated cache.
    let (again, _) = build_variant(&lab, "dedup", "FROM scratch\nCOPY a ./a\nCOPY . .\n");
    assert_eq!(again[1].1, deduplicated[1].1);
    // Same path, type and metadata but other contents: never a match.
    let (other, rootfs) = build_variant(
        &lab,
        "other",
        "FROM scratch\nCOPY server.js ./a/big\nCOPY . .\n",
    );
    assert!(names(&other[1].1).contains(&"a/big"));
    let big = rootfs.iter().find(|e| e.0 == "a/big").unwrap();
    assert_eq!(big.6.len(), 300_000);
}

#[test]
fn native_snapshot_projection_and_cache_scope() {
    let lab = Lab::new("FROM scratch\nCOPY first /base\n");
    lab.write("ctx/first", "first");
    lab.write("ctx/second", "second");
    lab.ok(&["build", "-t", "parent", "ctx"]);
    let parent = lab.inspect("parent");
    lab.write(
        "ctx/Dockerfile",
        "FROM parent AS previous
COPY first /data
COPY first /private/file
FROM previous
COPY second /data
COPY second /private2/file
COPY second /base
ENV RESULT=ok
",
    );
    let build = |name: &str, flags: &[&str]| {
        let dest = format!("type=local,dest={name}");
        let mut args = vec!["build", "-t", name, "-o", "type=image", "-o", &dest];
        args.extend_from_slice(flags);
        args.push("ctx");
        lab.ok(&args)
    };
    build("normal", &[]);
    let flags = [
        "--single-snapshot",
        "--ignore-path=/private/",
        "--ignore-path",
        "/base",
    ];
    let first = build("combined", &flags);
    let warm = build(
        "warm",
        &[
            "--ignore-path=/base",
            "--ignore-path=/private",
            "--single-snapshot",
        ],
    );
    assert!(!String::from_utf8_lossy(&first.stderr).contains("CACHED"));
    assert!(String::from_utf8_lossy(&warm.stderr).contains("CACHED"));
    let config = lab.inspect("combined");
    assert_eq!(config, lab.inspect("warm"));
    assert_eq!(
        config["rootfs"]["diff_ids"][0],
        parent["rootfs"]["diff_ids"][0]
    );
    assert_eq!(config["rootfs"]["diff_ids"].as_array().unwrap().len(), 2);
    assert_eq!(
        config["history"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["empty_layer"] != true)
            .count(),
        2
    );
    assert_eq!(
        fs::read_to_string(lab.path("combined/base")).unwrap(),
        "first"
    );
    assert_eq!(
        fs::read_to_string(lab.path("combined/data")).unwrap(),
        "second"
    );
    assert_eq!(
        fs::read_to_string(lab.path("combined/private2/file")).unwrap(),
        "second"
    );
    assert!(!lab.path("combined/private").exists());
    build("filtered", &["--ignore-path=/private"]);
    assert_eq!(
        lab.inspect("filtered")["rootfs"]["diff_ids"]
            .as_array()
            .unwrap()
            .len(),
        6
    );
    assert!(!lab.path("filtered/private").exists());
    assert_eq!(
        fs::read_to_string(lab.path("filtered/base")).unwrap(),
        "second"
    );
    build("again", &[]);
    assert_eq!(lab.inspect("normal"), lab.inspect("again"));
    assert!(lab.path("again/private/file").exists());
    for path in ["/", "relative", "/a/../b"] {
        lab.fails(&["build", "--ignore-path", path, "ctx"]);
    }
}

#[test]
fn ignored_hardlink_source_and_private_snapshot_cache() {
    let lab = Lab::new("FROM scratch\nCOPY files/ /\n");
    lab.write("ctx/files/a", "shared");
    fs::hard_link(lab.path("ctx/files/a"), lab.path("ctx/files/b")).unwrap();
    lab.write("ctx/files/private", "sensitive");
    lab.ok(&[
        "build",
        "--ignore-path=/a",
        "--ignore-path=/private",
        "--single-snapshot",
        "--cache-to=type=local,dest=max,mode=max",
        "-o",
        "type=local,dest=out",
        "ctx",
    ]);
    assert!(!lab.path("out/a").exists());
    assert!(!lab.path("out/private").exists());
    assert_eq!(fs::read_to_string(lab.path("out/b")).unwrap(), "shared");
    let path = lab.path("max");
    let index: Value = serde_json::from_slice(&fs::read(path.join("index.json")).unwrap()).unwrap();
    let body: Value = serde_json::from_slice(&blob(&path, &index["manifests"][0])).unwrap();
    assert!(body["layers"].as_array().unwrap().is_empty());
}

#[test]
fn empty_entrypoint_resets_inherited_command() {
    let lab = Lab::new(
        r#"FROM scratch AS base
ENTRYPOINT ["/old"]
CMD ["old"]
FROM base
COPY <<EOF /literal
ENTRYPOINT []
EOF
  entrypoint [ ]
CMD ["new"]
"#,
    );
    lab.ok(&["build", "-t", "reset", "ctx"]);
    let config = lab.inspect("reset");
    assert_eq!(config["config"]["Entrypoint"], serde_json::json!([]));
    assert_eq!(config["config"]["Cmd"], serde_json::json!(["new"]));
}
