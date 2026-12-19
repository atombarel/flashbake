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

pub fn status(message: Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "{message}");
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
        #[arg(long)]
        platform: Option<String>,
        /// Explicitly request extraction (the default on Linux).
        #[arg(long)]
        unpack: bool,
        /// Fetch only metadata and compressed layers, without extracting them.
        #[arg(long, conflicts_with = "unpack")]
        no_unpack: bool,
    },
    /// Import an OCI archive or a modern docker save archive into the local store.
    Load {
        #[arg(short, long)]
        input: Option<PathBuf>,
        #[arg(short, long)]
        tag: String,
        /// Select the image to import from a multi-platform OCI index.
        #[arg(long)]
        platform: Option<String>,
    },
    /// Push an image from the local store.
    Push { image: String },
    /// Display a locally built image's OCI configuration.
    Inspect { image: String },
    /// Export a local image as a Docker-compatible archive.
    Save {
        image: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    #[cfg(target_os = "linux")]
    #[command(name = "__run", hide = true)]
    Run { dir: PathBuf },
}

#[derive(Args, Debug)]
pub struct Build {
    pub context: PathBuf,
    #[arg(skip)]
    pub docker_source: bool,
    #[arg(short, long)]
    pub file: Option<PathBuf>,
    #[arg(short, long = "tag")]
    pub tags: Vec<String>,
    #[arg(long)]
    pub platform: Option<String>,
    #[arg(long)]
    pub target: Option<String>,
    #[arg(long = "build-arg")]
    pub args: Vec<String>,
    #[arg(long = "label")]
    pub labels: Vec<String>,
    #[arg(long)]
    pub iidfile: Option<PathBuf>,
    #[arg(long)]
    pub metadata_file: Option<PathBuf>,
    #[arg(short, long, value_name = "type=oci,dest=FILE")]
    pub output: Option<String>,
    #[arg(long, default_value = "default")]
    pub network: String,
    #[arg(long, default_value = "auto")]
    pub progress: String,
    #[arg(long,num_args=0..=1,require_equals=true,default_missing_value="true")]
    pub provenance: Option<String>,
    #[arg(long, action=clap::ArgAction::Set, num_args=0..=1, require_equals=true, default_value_t=false, default_missing_value="true")]
    pub pull: bool,
    #[arg(long, action=clap::ArgAction::Set, num_args=0..=1, require_equals=true, default_value_t=false, default_missing_value="true")]
    pub no_cache: bool,
    #[arg(long, action=clap::ArgAction::Set, num_args=0..=1, require_equals=true, default_value_t=false, default_missing_value="true")]
    pub load: bool,
    #[arg(long, action=clap::ArgAction::Set, num_args=0..=1, require_equals=true, default_value_t=false, default_missing_value="true")]
    pub push: bool,
    #[arg(short, long, action=clap::ArgAction::Set, num_args=0..=1, require_equals=true, default_value_t=false, default_missing_value="true")]
    pub quiet: bool,
}
const DEFAULT_GZIP_LEVEL: u8 = 2;

impl Build {
    pub fn args(&self) -> Vars {
        self.args
            .iter()
            .filter_map(|s| match s.split_once('=') {
                Some((k, v)) => Some((k.into(), v.into())),
                None => std::env::var(s).ok().map(|value| (s.to_owned(), value)),
            })
            .collect()
    }
    pub fn log(&self, message: impl std::fmt::Display) {
        if !self.quiet && self.progress != "quiet" {
            status(format_args!("{message}"));
        }
    }
    pub fn export(&self) -> Result<Export> {
        let mut out = Export::default();
        let mut level = None;
        if let Some(raw) = &self.output {
            if !raw.contains('=') {
                out.kind = if raw == "-" { "tar" } else { "local" }.into();
                out.dest = Some(raw.into());
            } else {
                for part in raw.split(',') {
                    let (key, value) = part.split_once('=').context("invalid output option")?;
                    match key {
                        "type" => out.kind = value.to_owned(),
                        "dest" => out.dest = Some(value.into()),
                        "compression" => {
                            out.gzip_level = match value {
                                "gzip" => Some(DEFAULT_GZIP_LEVEL),
                                "uncompressed" => None,
                                _ => bail!("unsupported compression {value}"),
                            }
                        }
                        "compression-level" => {
                            let n = value
                                .parse::<u8>()
                                .context("invalid gzip compression level")?;
                            ensure!(n <= 9, "gzip compression level must be in 0..=9");
                            level = Some(n);
                        }
                        _ => bail!("unsupported output option {key}"),
                    }
                }
            }
        }
        ensure!(
            matches!(
                out.kind.as_str(),
                "store" | "oci" | "docker" | "local" | "tar" | "registry" | "cacheonly"
            ),
            "unsupported exporter {}",
            out.kind
        );
        if out.kind == "local" {
            ensure!(out.dest.is_some(), "type=local requires dest");
        }
        if out.kind == "oci" || out.kind == "tar" {
            out.dest.get_or_insert_with(|| "-".into());
        }
        if level.is_some() {
            ensure!(out.gzip_level.is_some(), "compression-level requires gzip");
            out.gzip_level = level;
        }
        Ok(out)
    }
}
pub struct Export {
    pub kind: String,
    pub dest: Option<PathBuf>,
    pub gzip_level: Option<u8>,
}
impl Default for Export {
    fn default() -> Self {
        Self {
            kind: "store".into(),
            dest: None,
            gzip_level: Some(DEFAULT_GZIP_LEVEL),
        }
    }
}
pub fn offline() -> bool {
    std::env::var_os("FLASHBAKE_OFFLINE").is_some_and(|v| v == "1")
}
