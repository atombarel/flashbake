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
    let lab = Lab::new("FROM scratch\nADD f /f");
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
