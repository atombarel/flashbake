//! Use the upstream Dockerfile frontend for options the native solver cannot
//! implement faithfully. Buildx connects to a remote driver, not to dockerd.
use crate::{cli, registry, store::Store};
use anyhow::{Context, Result, bail, ensure};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};

use std::{
    env,
    fs::{self, File},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Worker {
    process: Child,
    _lock: File,
}
impl Drop for Worker {
    fn drop(&mut self) {
        if let Ok(None) = self.process.try_wait() {
            let _ = kill(Pid::from_raw(self.process.id() as i32), Signal::SIGTERM);
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(8) {
                if self.process.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }
}

fn start(store: &Store, dir: &Path) -> Result<(String, Option<Worker>)> {
    if let Ok(host) = env::var("BUILDKIT_HOST") {
        return Ok((host, None));
    }
    ensure!(
        cfg!(target_os = "linux"),
        "set BUILDKIT_HOST to a Linux BuildKit worker"
    );
    let socket = dir.join("buildkitd.sock");
    let host = format!("unix://{}", socket.display());
    let lock = File::create(store.root.join("buildkit.lock"))?;
    lock.lock()?;
    let log = dir.join("buildkitd.log");
    let mut command = if nix::unistd::geteuid().is_root() {
        Command::new("buildkitd")
    } else {
        let mut c = Command::new("rootlesskit");
        c.arg("buildkitd");
        c
    };
    let process = command
        .arg("--root")
        .arg(store.root.join("buildkit"))
        .args([
            "--addr",
            &host,
            "--oci-worker=true",
            "--containerd-worker=false",
        ])
        .env("XDG_RUNTIME_DIR", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(&log)?)
        .spawn()
        .context(
            "compatibility mode needs rootlesskit, buildkitd and an OCI runtime or BUILDKIT_HOST",
        )?;
    let mut worker = Worker {
        process,
        _lock: lock,
    };
    let start = Instant::now();
    loop {
        if UnixStream::connect(&socket).is_ok() {
            return Ok((host, Some(worker)));
        }
        if worker.process.try_wait()?.is_some() || start.elapsed() > Duration::from_secs(30) {
            bail!("BuildKit failed to start: {}", fs::read_to_string(&log)?);
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn buildx() -> Result<PathBuf> {
    let mut paths = Vec::new();
    if let Some(p) = env::var_os("FLASHBAKE_BUILDX") {
        paths.push(p.into());
    }
    if let Some(home) = env::var_os("HOME") {
        paths.push(PathBuf::from(home).join(".docker/cli-plugins/docker-buildx"));
    }
    for dir in [
        "/usr/local/lib/docker/cli-plugins",
        "/usr/local/libexec/docker/cli-plugins",
        "/usr/lib/docker/cli-plugins",
        "/usr/libexec/docker/cli-plugins",
    ] {
        paths.push(Path::new(dir).join("docker-buildx"));
    }
    paths.extend(
        env::split_paths(&env::var_os("PATH").unwrap_or_default()).map(|p| p.join("docker-buildx")),
    );
    paths
        .into_iter()
        .find(|p| p.is_file())
        .context("install the standalone docker-buildx plugin or set FLASHBAKE_BUILDX")
}

// Both the Docker shim and the compatibility engine choose a default
// destination only for a build without explicit outputs. Query methods
// produce text or JSON. An explicit --call=build still produces an image.
pub fn has_output(args: &[String]) -> bool {
    args.iter()
        .enumerate()
        .take_while(|(_, a)| *a != "--")
        .any(|(i, a)| {
            let method = if a == "--call" {
                args.get(i + 1).map(String::as_str)
            } else {
                a.strip_prefix("--call=")
            };
            matches!(
                a.as_str(),
                "--output"
                    | "--load"
                    | "--push"
                    | "--push=true"
                    | "--load=true"
                    | "--check"
                    | "--check=true"
            ) || a.starts_with("--output=")
                || a.starts_with("-o")
                || method.is_some_and(|s| s.split(',').next() != Some("build"))
        })
}

fn tags(args: &[String]) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if matches!(a.as_str(), "-t" | "--tag") {
            names.push(registry::tag(it.next().context("missing tag")?)?);
        } else if let Some(name) = a.strip_prefix("--tag=").or_else(|| a.strip_prefix("-t")) {
            names.push(registry::tag(name.trim_start_matches('='))?);
        }
    }
    Ok(names)
}

pub fn build(args: &[String], reason: &str, stdin: Option<&Path>) -> Result<()> {
    ensure!(
        !args.iter().any(|arg| matches!(
            arg.split('=').next(),
            Some("--single-snapshot" | "--ignore-path")
        )),
        "--single-snapshot and --ignore-path require the native engine ({reason})"
    );
    ensure!(
        !crate::runtime::use_pod(),
        "{reason} is unsupported in pod mode"
    );
    ensure!(
        !cli::offline(),
        "offline mode cannot use the compatibility engine ({reason})"
    );
    ensure!(
        env::var("FLASHBAKE_ENGINE").as_deref() != Ok("native"),
        "{reason} requires BuildKit (FLASHBAKE_ENGINE=native)"
    );
    crate::cli::status(format_args!(
        "[flashbake] BuildKit compatibility mode ({reason})"
    ));
    let bx = buildx()?;
    let store = Store::open()?;
    let tmp = tempfile::Builder::new()
        .prefix("flashbake-buildkit-")
        .tempdir_in("/tmp")?;
    let config = tmp.path().join("buildx");
    let (host, _worker) = start(&store, tmp.path())?;
    let buildx = || {
        let mut cmd = Command::new(&bx);
        cmd.env("BUILDX_CONFIG", &config)
            .env("BUILDKIT_HOST", &host)
            .env_remove("BUILDX_BUILDER");
        cmd
    };
    let made = buildx()
        .args(["create", "--driver", "remote", "--name", "flashbake", &host])
        .stdout(Stdio::null())
        .status()?;
    ensure!(made.success(), "cannot initialize the remote Buildx driver");
    let mut command = buildx();
    command.args(["build", "--builder", "flashbake"]);
    let local = !has_output(args);
    let output = tmp.path().join("result.tar");
    if local {
        command
            .arg("--output")
            .arg(format!("type=oci,dest={}", output.display()));
    }
    let names = if local { tags(args)? } else { Vec::new() };
    if let Some(path) = stdin {
        command.stdin(File::open(path)?);
    }
    let status = command.args(args).status()?;
    ensure!(status.success(), "BuildKit exited with {status}");
    if local {
        let bundle = crate::archive::only(store.import(File::open(output)?, None)?)?;
        bundle.publish(&store, &names)?;
    }
    Ok(())
}

#[cfg(test)]
mod compat_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_export_is_only_for_image_builds() {
        let handles_output =
            |args: &[&str]| has_output(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(!handles_output(&["--call=build", "-t", "app", "."]));
        assert!(!handles_output(&["--call", "build", "."]));
        assert!(!handles_output(&["--check=false", "--push=false", "."]));
        assert!(handles_output(&["--check=true", "."]));
        assert!(handles_output(&["--call", "check,format=json", "."]));
        assert!(handles_output(&["--call=outline", "."]));
        assert!(handles_output(&["--call=build", "-odist", "."]));
        assert!(handles_output(&["--call", "build", "--load", "."]));
    }
}
