//! Translate only the supported executor flags before normal build dispatch.
use crate::{registry, sources, store};
use anyhow::{Context, Result, ensure};
use clap::{ArgAction, Parser};
use std::{fs, path::PathBuf};

/// Build with the supported subset of Kaniko executor flags.
#[derive(Parser)]
#[command(name = "flashbake kaniko", version)]
struct Executor {
    /// Local directory, dir:// path, tar://stdin or HTTP(S) archive.
    #[arg(short = 'c', long, default_value = "/workspace")]
    context: String,
    #[arg(short = 'f', long)]
    dockerfile: Option<String>,
    /// Repeat to push multiple names unless --no-push is set.
    #[arg(short = 'd', long)]
    destination: Vec<String>,
    #[arg(long)]
    build_arg: Vec<String>,
    #[arg(long)]
    label: Vec<String>,
    #[arg(long)]
    target: Option<String>,
    #[arg(long)]
    custom_platform: Option<String>,
    /// Write the manifest or index digest after successful publication.
    #[arg(long)]
    digest_file: Option<PathBuf>,
    #[arg(long, action=ArgAction::Set, num_args=0..=1, require_equals=true, default_missing_value="true", default_value_t=false)]
    /// Keep the image local. Cache export is controlled separately.
    no_push: bool,
    /// Import and export a Flashbake registry cache.
    #[arg(long, action=ArgAction::Set, num_args=0..=1, require_equals=true, default_missing_value="true", default_value_t=false)]
    cache: bool,
    #[arg(long)]
    cache_repo: Option<String>,
    #[arg(long, action=ArgAction::Set, num_args=0..=1, require_equals=true, default_missing_value="true", default_value_t=false)]
    /// Only read the registry cache.
    no_push_cache: bool,
    #[arg(long, action=ArgAction::Set, num_args=0..=1, require_equals=true, default_missing_value="true", default_value_t=false)]
    single_snapshot: bool,
    #[arg(long)]
    ignore_path: Vec<String>,
}

impl Executor {
    fn build_args(self) -> Result<Vec<String>> {
        ensure!(
            self.no_push || !self.destination.is_empty(),
            "provide --destination or --no-push"
        );
        let mut args = vec!["flashbake".into(), "build".into()];
        let mut tags = Vec::new();
        for name in &self.destination {
            tags.push(registry::tag(name)?);
            args.push(format!("--tag={name}"));
        }
        if !self.no_push {
            args.push("--push".into());
        }
        if self.cache {
            let repo = match self.cache_repo {
                Some(repo) => registry::tag(&repo).context("invalid --cache-repo")?,
                None => {
                    let name = self
                        .destination
                        .first()
                        .context("--cache requires --cache-repo or a destination")?;
                    let image = registry::reference(name)?;
                    format!("{}/{}/cache:latest", image.registry(), image.repository())
                }
            };
            args.push(format!("--cache-from=type=registry,ref={repo}"));
            if !self.no_push_cache {
                ensure!(
                    self.no_push || !tags.contains(&repo),
                    "--cache-repo must differ from the published image destination"
                );
                args.push(format!("--cache-to=type=registry,ref={repo},mode=max"));
            }
        } else {
            ensure!(
                self.cache_repo.is_none(),
                "--cache-repo requires --cache=true"
            );
            args.push("--no-cache".into());
        }
        if self.single_snapshot {
            args.push("--single-snapshot".into());
        }
        for (flag, values) in [
            ("build-arg", self.build_arg),
            ("label", self.label),
            ("ignore-path", self.ignore_path),
        ] {
            args.extend(values.into_iter().map(|v| format!("--{flag}={v}")));
        }
        if let Some(target) = self.target {
            args.push(format!("--target={target}"));
        }
        if let Some(platform) = self.custom_platform {
            args.push(format!("--platform={platform}"));
        }
        let raw = self.context.as_str();
        let remote =
            matches!(raw, "tar://stdin" | "-") || sources::http(raw) || sources::is_git(raw);
        let context = match raw {
            "tar://stdin" => "-",
            _ if remote => raw,
            _ => {
                let path = raw.strip_prefix("dir://").unwrap_or(raw);
                ensure!(
                    !path.contains("://") && !path.is_empty() && path != "-",
                    "unsupported Kaniko context"
                );
                path
            }
        };
        if let Some(file) = self.dockerfile {
            let path = PathBuf::from(&file);
            let path = if remote || path.is_absolute() || path.is_file() || file == "-" {
                path
            } else {
                PathBuf::from(context).join(path)
            };
            args.push(format!("--file={}", path.display()));
        }
        args.extend(["--".into(), context.into()]);
        Ok(args)
    }
}

pub fn run(flags: &[String]) -> Result<()> {
    let mut executor =
        Executor::parse_from(std::iter::once("executor").chain(flags.iter().map(String::as_str)));
    let digest_file = executor.digest_file.take();
    let mut args = executor.build_args()?;
    let Some(path) = digest_file else {
        return crate::dispatch(args);
    };
    // --iidfile can contain the config digest. Read the actual export descriptor.
    let temp = tempfile::tempdir()?;
    let metadata = temp.path().join("metadata.json");
    args.insert(2, format!("--metadata-file={}", metadata.display()));
    crate::dispatch(args)?;
    let result: serde_json::Value = serde_json::from_slice(&fs::read(metadata)?)?;
    let digest = result["containerimage.digest"]
        .as_str()
        .context("missing image digest")?;
    store::hex_digest(digest)?;
    fs::write(&path, digest).with_context(|| format!("writing digest to {}", path.display()))
}

#[cfg(test)]
mod kaniko_tests;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_and_cache_are_independent() {
        let args = Executor::parse_from([
            "executor",
            "-d",
            "localhost:5000/app:v1",
            "--destination=example.org/team/image",
            "--cache=true",
            "--no-push=false",
            "--no-push-cache",
        ])
        .build_args()
        .unwrap();
        assert!(args.contains(&"--push".into()));
        assert!(args.contains(&"--tag=localhost:5000/app:v1".into()));
        assert!(args.contains(&"--tag=example.org/team/image".into()));
        assert!(
            args.contains(&"--cache-from=type=registry,ref=localhost:5000/app/cache:latest".into())
        );
        assert!(!args.iter().any(|a| a.starts_with("--cache-to")));
        let args = Executor::parse_from([
            "executor",
            "--no-push",
            "--cache",
            "--cache-repo=example.org/team/cache:ci",
        ])
        .build_args()
        .unwrap();
        assert!(!args.contains(&"--push".into()));
        assert!(
            args.contains(
                &"--cache-to=type=registry,ref=example.org/team/cache:ci,mode=max".into()
            )
        );
    }

    #[test]
    fn forward_snapshot_options_and_stdin() {
        let args = Executor::parse_from([
            "executor",
            "-c",
            "tar://stdin",
            "--no-push",
            "--single-snapshot",
            "--ignore-path=/a",
            "--ignore-path",
            "/b",
        ])
        .build_args()
        .unwrap();
        assert_eq!(
            args,
            [
                "flashbake",
                "build",
                "--no-cache",
                "--single-snapshot",
                "--ignore-path=/a",
                "--ignore-path=/b",
                "--",
                "-"
            ]
        );
    }
}
