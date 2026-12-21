use crate::vars::Vars;
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use std::{
    fmt::Arguments,
    io::{self, Write},
    path::PathBuf,
};

/// Consumers like grep -q can finish before the last line of a text result.
/// Archive streams use their own writer and propagate all write errors.
pub fn line(message: Arguments<'_>) -> io::Result<()> {
    match writeln!(io::stdout().lock(), "{message}") {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

// Timings, worker failures and regular progress share stderr. Keep it a
// single stream of BuildKit-style status events when raw JSON was requested.
static RAW_JSON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_raw_json(enabled: bool) {
    RAW_JSON.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

pub fn raw_json() -> bool {
    RAW_JSON.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn vertex(digest: &str, name: &str, started: &str, completed: bool, error: Option<&str>) {
    use serde_json::json;
    let mut event = json!({"digest":digest,"name":name,"started":started});
    if completed {
        event["completed"] = json!(jiff::Timestamp::now().to_string());
    }
    if name.starts_with("[flashbake] CACHED ") {
        event["cached"] = json!(true);
    }
    if let Some(message) = error {
        event["error"] = json!(message);
    }
    let _ = json_event(json!({"vertexes":[event]}));
}

/// Workers and parallel stages share stderr. Format the entire JSON line
/// before writing so individual fields cannot interleave between processes.
pub fn json_event(event: serde_json::Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(&event)?;
    line.push(b'\n');
    io::stderr().lock().write_all(&line)
}

pub fn status(message: Arguments<'_>) {
    if raw_json() {
        let name = message.to_string();
        let digest = format!("sha256:{}", crate::store::hash(&name));
        vertex(
            &digest,
            &name,
            &jiff::Timestamp::now().to_string(),
            true,
            None,
        );
    } else {
        let _ = writeln!(io::stderr().lock(), "{message}");
    }
}

#[derive(Parser)]
#[command(version, about = "Build OCI images without a Docker daemon")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Action,
}
#[derive(Subcommand)]
pub enum Action {
    /// Build a Dockerfile. By default publish to the local Flashbake store.
    Build(Box<Build>),
    /// Fetch a base image. Linux also extracts its layers for future builds.
    Pull {
        image: String,
        /// Fetch one or more platforms, repeated or comma-separated.
        #[arg(long)]
        platform: Vec<String>,
        /// Explicitly request extraction (the default with crun on Linux).
        #[arg(long)]
        unpack: bool,
        /// Fetch only metadata and compressed layers, without extracting them.
        #[arg(long, conflicts_with = "unpack")]
        no_unpack: bool,
    },
    /// Import an OCI archive or a docker save tarball, including legacy archives.
    Load {
        #[arg(short, long)]
        input: Option<PathBuf>,
        #[arg(short, long)]
        tag: Option<String>,
        /// Select the image to import from a multi-platform OCI index.
        #[arg(long)]
        platform: Option<String>,
    },
    /// Push an image from the local store.
    Push {
        image: String,
        #[arg(long)]
        push_by_digest: bool,
        #[arg(long, action=clap::ArgAction::Set, num_args=0..=1, require_equals=true, default_missing_value="true")]
        oci_mediatypes: Option<bool>,
    },
    /// Display a locally built image's OCI configuration.
    Inspect {
        image: String,
        #[arg(long)]
        platform: Option<String>,
    },
    /// Discard build cache, snapshots and unreferenced blobs. Named images are always kept.
    Prune {
        /// Also discard cached bases and untagged images.
        #[arg(short, long)]
        all: bool,
        /// Report what would be removed without deleting anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Export a local image as a Docker-compatible archive.
    Save {
        #[arg(required = true)]
        images: Vec<String>,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    #[cfg(target_os = "linux")]
    /// Serve a trusted Flashbake controller over stdin and stdout.
    Worker,
    #[cfg(target_os = "linux")]
    #[command(name = "__run", hide = true)]
    Run {
        dir: PathBuf,
        #[arg(long)]
        raw_json: bool,
        #[arg(default_value_t = 1)]
        workers: usize,
    },
}

#[derive(Args, Debug, Clone)]
pub struct Build {
    /// Directory, Git URL, HTTP archive, or - for a tar stream or Dockerfile.
    pub context: PathBuf,
    #[arg(skip)]
    pub docker_source: bool,
    #[arg(skip)]
    pub proxies: Vars,
    /// Read this Dockerfile, or use - for stdin.
    #[arg(short, long, value_name = "FILE", help_heading = "Build inputs")]
    pub file: Option<PathBuf>,
    /// Tag the result. Repeat for additional names.
    #[arg(
        short,
        long = "tag",
        value_name = "NAME",
        help_heading = "Images and outputs"
    )]
    pub tags: Vec<String>,
    /// Target OS and architecture with optional variant. Repeat or separate with commas.
    #[arg(long, value_name = "PLATFORM", help_heading = "Build inputs")]
    pub platform: Vec<String>,
    /// Combine all new filesystem layers into one native image layer.
    #[arg(long, help_heading = "Images and outputs")]
    pub single_snapshot: bool,
    /// Omit changes under an absolute image path. Repeat for multiple paths.
    #[arg(long, value_name = "PATH", value_parser = snapshot_path, help_heading = "Images and outputs")]
    pub ignore_path: Vec<PathBuf>,
    /// Build this stage instead of the final stage.
    #[arg(long, value_name = "STAGE", help_heading = "Build inputs")]
    pub target: Option<String>,
    /// Set a build argument or take its value from the environment.
    #[arg(
        long = "build-arg",
        value_name = "KEY[=VALUE]",
        help_heading = "Build inputs"
    )]
    pub args: Vec<String>,
    /// Add an image configuration label.
    #[arg(
        long = "label",
        value_name = "KEY=VALUE",
        help_heading = "Images and outputs"
    )]
    pub labels: Vec<String>,
    /// Write the resulting image ID.
    #[arg(long, value_name = "FILE", help_heading = "Images and outputs")]
    pub iidfile: Option<PathBuf>,
    /// Write export metadata as JSON.
    #[arg(long, value_name = "FILE", help_heading = "Images and outputs")]
    pub metadata_file: Option<PathBuf>,
    /// Export to a directory, -, or type=TYPE,dest=PATH. Repeat for multiple outputs.
    #[arg(short, long, value_name = "SPEC", help_heading = "Images and outputs")]
    pub output: Vec<String>,
    /// Annotate an OCI manifest, index, or descriptor.
    #[arg(
        long = "annotation",
        value_name = "[SCOPE:]KEY=VALUE",
        help_heading = "Images and outputs"
    )]
    pub annotations: Vec<String>,
    /// Bind a directory, URL, docker-image:// reference, or oci-layout:// directory.
    #[arg(
        long = "build-context",
        value_name = "NAME=SOURCE",
        help_heading = "Build inputs"
    )]
    pub contexts: Vec<String>,
    /// Rebuild selected stages. Repeat or separate with commas.
    #[arg(
        long = "no-cache-filter",
        value_delimiter = ',',
        value_name = "STAGE",
        help_heading = "Build cache"
    )]
    pub no_cache_filter: Vec<String>,
    /// Check the Dockerfile without executing any build steps.
    #[arg(
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value = "false",
        hide_default_value = true,
        hide_possible_values = true,
        help_heading = "Checks and progress"
    )]
    pub check: bool,
    /// Select build, check, targets, outline, or subrequests.describe. Append ,format=json for queries.
    #[arg(long, value_name = "METHOD", help_heading = "Checks and progress")]
    pub call: Option<String>,
    /// Supply a secret using id=NAME,src=FILE or id=NAME,env=VARIABLE.
    #[arg(long, value_name = "SPEC", help_heading = "RUN settings")]
    pub secret: Vec<String>,
    /// Forward an SSH agent or key through an SSH mount.
    #[arg(long, value_name = "ID[=PATH]", help_heading = "RUN settings")]
    pub ssh: Vec<String>,
    /// Import cache from a registry reference or a local, registry, gha, or s3 source.
    #[arg(long, value_name = "SOURCE", help_heading = "Build cache")]
    pub cache_from: Vec<String>,
    /// Export cache using type=local, registry, inline, gha, or s3.
    #[arg(long, value_name = "DEST", help_heading = "Build cache")]
    pub cache_to: Vec<String>,
    /// Add an IPv4, IPv6, or host-gateway entry to /etc/hosts.
    #[arg(long, value_name = "NAME=IP", help_heading = "RUN settings")]
    pub add_host: Vec<String>,
    /// Set the size of /dev/shm, for example 128m.
    #[arg(long, value_name = "SIZE", help_heading = "RUN settings")]
    pub shm_size: Option<String>,
    /// Set a process limit, for example nofile=1024:2048.
    #[arg(long, value_name = "LIMIT", help_heading = "RUN settings")]
    pub ulimit: Vec<String>,
    /// Limit memory per command, for example 512m.
    #[arg(long, short = 'm', value_name = "SIZE", help_heading = "RUN settings")]
    pub memory: Option<String>,
    /// Set a CPU quota, including fractional CPUs.
    #[arg(long, value_name = "COUNT", help_heading = "RUN settings")]
    pub cpus: Option<String>,
    /// Limit the number of processes.
    #[arg(long, value_name = "COUNT", help_heading = "RUN settings")]
    pub pids_limit: Option<i64>,
    /// Configure no-new-privileges or a seccomp profile.
    #[arg(long, value_name = "OPTION", help_heading = "RUN settings")]
    pub security_opt: Vec<String>,
    /// Permit security.insecure, network.host, device, or device=SELECTOR.
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "ENTITLEMENT",
        help_heading = "RUN settings"
    )]
    pub allow: Vec<String>,
    /// Generate an SPDX inventory.
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_name = "BOOL",
        help_heading = "Images and outputs"
    )]
    pub sbom: Option<String>,
    /// Attach type=sbom or type=provenance[,mode=max].
    #[arg(long, value_name = "SPEC", help_heading = "Images and outputs")]
    pub attest: Vec<String>,
    /// Use default, none, or host networking.
    #[arg(
        long,
        default_value = "default",
        value_name = "MODE",
        help_heading = "RUN settings"
    )]
    pub network: String,
    /// Choose auto, plain, tty, rawjson, or quiet progress output.
    #[arg(
        long,
        default_value = "auto",
        value_name = "MODE",
        help_heading = "Checks and progress"
    )]
    pub progress: String,
    /// Generate build provenance. Accepts true, false, mode=min, or mode=max.
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_name = "SPEC",
        help_heading = "Images and outputs"
    )]
    pub provenance: Option<String>,
    /// Refresh referenced base images from their registries.
    #[arg(
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_value_t = false,
        default_missing_value = "true",
        hide_default_value = true,
        hide_possible_values = true,
        help_heading = "Build inputs"
    )]
    pub pull: bool,
    /// Rebuild all steps without reading the step cache.
    #[arg(
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_value_t = false,
        default_missing_value = "true",
        hide_default_value = true,
        hide_possible_values = true,
        help_heading = "Build cache"
    )]
    pub no_cache: bool,
    /// Load the first output into Docker. Can be combined with --push.
    #[arg(
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_value_t = false,
        default_missing_value = "true",
        hide_default_value = true,
        hide_possible_values = true,
        help_heading = "Images and outputs"
    )]
    pub load: bool,
    /// Push the first output to its named registries.
    #[arg(
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_value_t = false,
        default_missing_value = "true",
        hide_default_value = true,
        hide_possible_values = true,
        help_heading = "Images and outputs"
    )]
    pub push: bool,
    /// Suppress build status and print the image ID unless stdout carries an export.
    #[arg(
        short,
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_value_t = false,
        default_missing_value = "true",
        hide_default_value = true,
        hide_possible_values = true,
        help_heading = "Checks and progress"
    )]
    pub quiet: bool,
}
pub(crate) const DEFAULT_GZIP_LEVEL: u8 = 2;

fn snapshot_path(raw: &str) -> Result<PathBuf> {
    let path = std::path::Path::new(raw);
    ensure!(
        path.is_absolute(),
        "--ignore-path requires an absolute image path"
    );
    let relative = crate::rootfs::clean(path)?;
    ensure!(
        !relative.as_os_str().is_empty(),
        "--ignore-path cannot exclude /"
    );
    Ok(relative)
}

impl Build {
    pub fn args(&self) -> Vars {
        let mut args = self.proxies.clone();
        args.extend(self.args.iter().filter_map(|s| match s.split_once('=') {
            Some((k, v)) => Some((k.into(), v.into())),
            None => std::env::var(s).ok().map(|value| (s.to_owned(), value)),
        }));
        args
    }
    pub fn log(&self, message: impl std::fmt::Display) {
        if !self.quiet && self.progress != "quiet" {
            use std::io::IsTerminal;
            if self.progress == "tty" || self.progress == "auto" && io::stderr().is_terminal() {
                status(format_args!("\r\x1b[2K\x1b[36m=>\x1b[0m {message}"));
            } else {
                status(format_args!("{message}"));
            }
        }
    }
    pub fn exports(&self) -> Result<Vec<Export>> {
        let mut exports = if self.output.is_empty() {
            let mut out = Export::default();
            if self.load && !self.push {
                // The local daemon consumes tar directly. Explicit archives,
                // compression choices and registry publications keep their encoding.
                out.compression = "uncompressed".into();
                out.gzip_level = None;
            }
            vec![out]
        } else {
            self.output
                .iter()
                .enumerate()
                .map(|(i, s)| Export::parse(s, i == 0 && self.push))
                .collect::<Result<Vec<_>>>()?
        };
        if exports.len() == 1 && self.load && !self.push && exports[0].kind == "store" {
            exports[0].compression = "uncompressed".into();
            exports[0].gzip_level = None;
        }
        let mut dests = std::collections::HashSet::new();
        for dest in exports.iter().filter_map(|e| e.dest.as_ref()) {
            ensure!(
                dests.insert(dest),
                "duplicate output destination {}",
                dest.display()
            );
        }
        Ok(exports)
    }
}

#[derive(Clone, Debug)]
pub struct Export {
    pub kind: String,
    pub dest: Option<PathBuf>,
    pub gzip_level: Option<u8>,
    pub compression: String,
    pub level: Option<i32>,
    pub force: bool,
    pub oci: bool,
    pub rewrite: bool,
    pub push: bool,
    pub by_digest: bool,
    pub names: Vec<String>,
    pub annotations: Vec<String>,
}
impl Default for Export {
    fn default() -> Self {
        Self {
            kind: "store".into(),
            dest: None,
            gzip_level: Some(DEFAULT_GZIP_LEVEL),
            compression: "gzip".into(),
            level: None,
            force: false,
            oci: true,
            rewrite: false,
            push: false,
            by_digest: false,
            names: vec![],
            annotations: vec![],
        }
    }
}

impl Export {
    pub fn parse(raw: &str, push_flag: bool) -> Result<Self> {
        let mut out = Self::default();
        let mut compression_set = false;
        if !raw.contains('=') {
            out.kind = if raw == "-" { "tar" } else { "local" }.into();
            out.dest = Some(raw.into());
        } else {
            for part in options(raw)? {
                let (key, value) = part.split_once('=').context("invalid output option")?;
                match key {
                    "type" => out.kind = value.to_owned(),
                    "dest" => out.dest = Some(value.into()),
                    "name" => out.names.extend(value.split(',').map(str::to_owned)),
                    "push" => out.push = value.parse()?,
                    "push-by-digest" => out.by_digest = value.parse()?,
                    "compression" => {
                        compression_set = true;
                        out.compression = value.to_owned();
                    }
                    "compression-level" => out.level = Some(value.parse()?),
                    "force-compression" => out.force = value.parse()?,
                    "oci-mediatypes" => out.oci = value.parse()?,
                    "rewrite-timestamp" => out.rewrite = value.parse()?,
                    key if key.starts_with("annotation.") => {
                        out.annotations.push(part[11..].to_owned())
                    }
                    key if key.starts_with("annotation-") => {
                        let (scope, name) = key[11..]
                            .split_once('.')
                            .context("expected annotation-SCOPE.KEY")?;
                        out.annotations.push(format!("{scope}:{name}={value}"));
                    }
                    _ => bail!("unsupported output option {key}"),
                }
            }
        }
        if !compression_set
            && out.level.is_none()
            && !out.push
            && !push_flag
            && out.dest.is_none()
            && out.kind == "docker"
        {
            out.compression = "uncompressed".into();
        }
        out.gzip_level = match out.compression.as_str() {
            "gzip" | "estargz" => {
                let level = out.level.unwrap_or(DEFAULT_GZIP_LEVEL as i32);
                ensure!(
                    (0..=9).contains(&level),
                    "gzip compression level must be in 0..=9"
                );
                Some(level as u8)
            }
            "zstd" => {
                ensure!(
                    (0..=22).contains(&out.level.unwrap_or(3)),
                    "zstd compression level must be in 0..=22"
                );
                ensure!(out.oci, "zstd requires OCI media types");
                None
            }
            "uncompressed" => {
                ensure!(
                    out.level.is_none(),
                    "compression-level requires compression"
                );
                None
            }
            name => bail!("unsupported compression {name}"),
        };
        ensure!(
            matches!(
                out.kind.as_str(),
                "store" | "image" | "oci" | "docker" | "local" | "tar" | "registry" | "cacheonly"
            ),
            "unsupported exporter {}",
            out.kind
        );
        match out.kind.as_str() {
            "local" => ensure!(out.dest.is_some(), "type=local requires dest"),
            "oci" | "tar" => {
                out.dest.get_or_insert_with(|| "-".into());
            }
            "docker" => {}
            _ => ensure!(
                out.dest.is_none(),
                "output {} cannot have a destination",
                out.kind
            ),
        }
        out.push |= out.kind == "registry";
        Ok(out)
    }
}

// Buildx accepts double-quoted CSV fields such as "name=a,b".
pub fn options(raw: &str) -> Result<Vec<String>> {
    let mut fields = vec![];
    let mut value = String::new();
    let mut quoted = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                value.push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => fields.push(std::mem::take(&mut value)),
            _ => value.push(c),
        }
    }
    ensure!(!quoted, "unclosed quote in options");
    fields.push(value);
    Ok(fields)
}

pub fn offline() -> bool {
    std::env::var_os("FLASHBAKE_OFFLINE").is_some_and(|v| v == "1")
}

#[cfg(test)]
mod cli_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_implicit_local_daemon_outputs_skip_compression() {
        let encoding = |args: &[&str]| {
            let cli = Cli::try_parse_from(
                ["flashbake", "build", "."]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .unwrap();
            let Action::Build(build) = cli.command else {
                unreachable!()
            };
            build.exports().unwrap()[0].gzip_level
        };
        assert_eq!(encoding(&["--load"]), None);
        assert_eq!(encoding(&["-o", "type=docker"]), None);
        assert_eq!(encoding(&["-o", "type=docker,compression=gzip"]), Some(2));
        assert_eq!(
            encoding(&["-o", "type=docker,compression-level=7"]),
            Some(7)
        );
        for args in [
            &[][..],
            &["--push"],
            &["--load", "-o", "type=oci,dest=image.tar"],
            &["-o", "type=docker,dest=image.tar"],
            &["-o", "type=registry"],
        ] {
            assert_eq!(encoding(args), Some(2), "{args:?}");
        }
    }
}
