//! Optional transport for a Docker-compatible local image store.
//! The native solver doesn't need Docker. Use a Unix socket for local
//! imports and keep the real CLI's context and TLS handling for other hosts.
use crate::store::{Committed, Store};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    StatusCode,
    blocking::{Body, Client},
};
use serde_json::Value;
use std::{
    env, fs,
    io::{self, BufRead, BufReader, BufWriter, Write},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};

/// Translate Docker's common global flags before clap parses the build
/// arguments. Re-exec so all children (including Buildx) inherit the same
/// context without mutating the process environment in Rust.
pub fn apply_globals(args: &[String]) -> Result<()> {
    let mut command = Command::new(env::current_exe()?);
    let mut i = 1;
    let mut context = false;
    let mut host = false;
    while let Some(arg) = args.get(i) {
        let (key, value) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        let var = match key {
            "--context" | "-c" => {
                context = true;
                "DOCKER_CONTEXT"
            }
            "--host" | "-H" => {
                host = true;
                "DOCKER_HOST"
            }
            "--config" => "DOCKER_CONFIG",
            _ => break,
        };
        let value = match value {
            Some(s) => s,
            None => {
                i += 1;
                args.get(i).context("missing Docker global option value")?
            }
        };
        command.env(var, value);
        i += 1;
    }
    if i == 1
        || !args.get(i).is_some_and(|s| {
            s == "build"
                || matches!(s.as_str(), "builder" | "image" | "buildx")
                    && args.get(i + 1).is_some_and(|a| a == "build")
        })
    {
        return Ok(());
    }
    ensure!(
        !(host && context),
        "cannot specify both --host and --context"
    );
    if host {
        command.env_remove("DOCKER_CONTEXT");
    }
    if context {
        command.env_remove("DOCKER_HOST");
    }
    Err(command.arg0("docker").args(&args[i..]).exec().into())
}

pub fn binary() -> Result<PathBuf> {
    let this = env::current_exe()?.canonicalize()?;
    for p in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        let candidate = p.join("docker");
        if candidate.is_file() && candidate.canonicalize()? != this {
            return Ok(candidate);
        }
    }
    bail!("Docker CLI not found. Use an OCI output or the Flashbake store without --load")
}

fn custom_context() -> bool {
    if env::var_os("DOCKER_CONTEXT").is_some() {
        return true;
    }
    if env::var_os("DOCKER_HOST").is_some() {
        return false;
    }
    let dir = env::var_os("DOCKER_CONFIG")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".docker")));
    let Some(dir) = dir else { return false };
    let Ok(data) = fs::read(dir.join("config.json")) else {
        return false;
    };
    let Ok(config) = serde_json::from_slice::<Value>(&data) else {
        return true;
    };
    config["currentContext"]
        .as_str()
        .is_some_and(|s| !s.is_empty() && s != "default")
}

pub fn available() -> bool {
    env::var_os("DOCKER_HOST").is_some()
        || custom_context()
        || std::os::unix::net::UnixStream::connect("/var/run/docker.sock").is_ok()
}

pub enum Engine {
    Socket(Client, String),
    Cli(PathBuf),
}

impl Engine {
    pub fn open() -> Result<Self> {
        if !custom_context()
            && env::var_os("DOCKER_API_VERSION").is_none()
            && let Some(host) = env::var("DOCKER_HOST")
                .unwrap_or_else(|_| "unix:///var/run/docker.sock".into())
                .strip_prefix("unix://")
            && let Ok(engine) = Self::socket(host)
        {
            return Ok(engine);
        }
        Ok(Self::Cli(binary()?))
    }

    fn socket(path: &str) -> Result<Self> {
        let client = Client::builder()
            .unix_socket(PathBuf::from(path))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(600))
            .build()?;
        let ping = client
            .head("http://localhost/_ping")
            .timeout(Duration::from_secs(2))
            .send()?
            .error_for_status()?;
        let version = ping
            .headers()
            .get("API-Version")
            .context("missing Docker API version")?
            .to_str()?;
        let minor = version
            .strip_prefix("1.")
            .context("unsupported API version")?
            .parse::<u32>()?;
        ensure!(minor >= 48, "Docker API too old for platform selection");
        Ok(Self::Socket(
            client,
            format!("http://localhost/v1.{}/images", minor.min(57)),
        ))
    }

    pub fn inspect(&self, name: &str) -> Result<Option<String>> {
        match self {
            Self::Socket(client, prefix) => {
                let response = client.get(format!("{prefix}/{name}/json")).send()?;
                if response.status() == StatusCode::NOT_FOUND {
                    return Ok(None);
                }
                let obj: Value = serde_json::from_reader(response.error_for_status()?)?;
                Ok(Some(
                    obj["Id"]
                        .as_str()
                        .context("missing Docker image ID")?
                        .to_owned(),
                ))
            }
            Self::Cli(bin) => {
                let output = Command::new(bin)
                    .args(["image", "inspect", "--format", "{{.Id}}", name])
                    .output()?;
                if !output.status.success() {
                    return Ok(None);
                }
                Ok(Some(String::from_utf8(output.stdout)?.trim().to_owned()))
            }
        }
    }

    pub fn base(
        &self,
        store: &Store,
        name: &str,
        arch: &str,
        prefetch: Option<&crate::runtime::Executor>,
    ) -> Result<Option<Committed>> {
        let _elapsed = crate::timing::start("Docker base transfer");
        let import = |input: &mut dyn io::Read| -> Result<_> {
            #[cfg(target_os = "linux")]
            if let Some(executor) = prefetch {
                return store.import_with(input, Some(arch), |d, src, dest| {
                    executor.stream_blob(store, d, src, dest)
                });
            }
            #[cfg(not(target_os = "linux"))]
            let _ = prefetch;
            store.import_oci(input, Some(arch))
        };
        match self {
            Self::Socket(client, prefix) => {
                let platform = serde_json::json!({"os":"linux","architecture":arch}).to_string();
                let response = client
                    .get(format!("{prefix}/{name}/get"))
                    .query(&[("platform", platform)])
                    .send()?;
                if response.status() == StatusCode::NOT_FOUND {
                    return Ok(None);
                }
                Ok(Some(import(&mut response.error_for_status()?)?))
            }
            Self::Cli(bin) => {
                let mut process = Command::new(bin)
                    .args([
                        "image",
                        "save",
                        "--platform",
                        &format!("linux/{arch}"),
                        name,
                    ])
                    .stdout(Stdio::piped())
                    .spawn()?;
                let result = import(&mut process.stdout.take().context("missing Docker stdout")?);
                if !process.wait()?.success() {
                    return Ok(None);
                }
                Ok(Some(result?))
            }
        }
    }

    fn import(
        &self,
        store: &Store,
        image: &Committed,
        tags: &[String],
        omit_prefix: usize,
    ) -> Result<()> {
        let write = |stream: &mut dyn Write| -> Result<()> {
            let mut out = BufWriter::with_capacity(256 * 1024, stream);
            crate::output::write_archive(store, image, tags, true, omit_prefix, &mut out)?;
            out.flush()?;
            Ok(())
        };
        match self {
            Self::Socket(client, prefix) => std::thread::scope(|scope| {
                let (reader, mut writer) = io::pipe()?;
                let task = scope.spawn(move || write(&mut writer));
                let response = client
                    .post(format!("{prefix}/load?quiet=1"))
                    .header("Content-Type", "application/x-tar")
                    .body(Body::new(reader))
                    .send()?
                    .error_for_status()?;
                for line in BufReader::new(response).lines() {
                    let msg: Value = serde_json::from_str(&line?)?;
                    if let Some(message) = msg["error"]
                        .as_str()
                        .or_else(|| msg["errorDetail"]["message"].as_str())
                    {
                        bail!("Docker load: {message}");
                    }
                }
                task.join()
                    .map_err(|_| anyhow::anyhow!("Docker export thread failed"))?
            }),
            Self::Cli(bin) => {
                let mut process = Command::new(bin)
                    .args(["image", "load", "--quiet"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .spawn()?;
                let result = write(&mut process.stdin.take().context("missing Docker stdin")?);
                let status = process.wait()?;
                ensure!(status.success(), "Docker image load failed ({status})");
                result
            }
        }
    }

    fn loaded_id(&self, image: &Committed, tags: &[String]) -> Result<Option<String>> {
        let matches = |s: &str| s == image.manifest.digest || s == image.config.digest;
        if tags.is_empty() {
            for id in [&image.manifest.digest, &image.config.digest] {
                if let Some(found) = self.inspect(id)?.filter(|s| matches(s)) {
                    return Ok(Some(found));
                }
            }
            return Ok(None);
        }
        let mut previous = None;
        for tag in tags {
            let Some(id) = self.inspect(tag)?.filter(|s| matches(s)) else {
                return Ok(None);
            };
            if previous.as_ref().is_some_and(|p| p != &id) {
                return Ok(None);
            }
            previous = Some(id);
        }
        Ok(previous)
    }
}

pub fn load(
    store: &Store,
    image: &Committed,
    tags: &[String],
    confirmed: usize,
    need_id: bool,
) -> Result<String> {
    let engine = Engine::open()?;
    // A previous Flashbake tag is just a hint. Check the real engine before
    // skipping an import, as another tool may have replaced that tag.
    if store
        .root
        .join("images")
        .join(crate::store::hash(
            tags.first().unwrap_or(&image.config.digest),
        ))
        .join("index.json")
        .is_file()
        && let Some(id) = engine.loaded_id(image, tags)?
    {
        return Ok(id);
    }
    if confirmed > 0
        && matches!(engine, Engine::Socket(_, _))
        && env::var("FLASHBAKE_FULL_LOAD").as_deref() != Ok("1")
    {
        let _elapsed = crate::timing::start("Docker incremental import");
        // The base can disappear between the probe and the load. Retry
        // only the import with the complete stream, never the Dockerfile.
        if engine.import(store, image, tags, confirmed).is_ok()
            && let Some(id) = engine.loaded_id(image, tags)?
        {
            return Ok(id);
        }
    }
    let _elapsed = crate::timing::start("Docker full import");
    engine.import(store, image, tags, 0)?;
    if need_id {
        return engine
            .loaded_id(image, tags)?
            .context("Docker did not expose the expected image ID after import");
    }
    Ok(image.manifest.digest.clone())
}
