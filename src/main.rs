mod cli;
mod compat;
mod context;
mod docker;
mod frontend;
mod mounts;
mod output;
mod registry;
mod rootfs;
mod runtime;
mod store;
mod timing;
mod vars;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use cli::{Action, Cli};
use std::{env, fs, io, os::unix::process::CommandExt, path::Path, process::Command};
use store::Store;

fn main() -> Result<()> {
    let mut args: Vec<_> = env::args().collect();
    let shim = Path::new(&args[0])
        .file_name()
        .is_some_and(|s| s == "docker");
    if shim {
        docker::apply_globals(&args)?;
    }
    if args
        .get(1)
        .is_some_and(|s| s == "buildx" || shim && matches!(s.as_str(), "builder" | "image"))
        && args.get(2).is_some_and(|s| s == "build")
    {
        args.remove(1);
    }
    let docker_source = shim && docker::available();
    if shim {
        if !args.get(1).is_some_and(|s| s == "build") {
            return Err(Command::new(docker::binary()?)
                .args(&args[1..])
                .exec()
                .into());
        }
        if !compat::has_output(&args[2..])
            && !args.iter().any(|a| a == "--load=false")
            && docker_source
        {
            args.insert(2, "--load".to_owned());
        }
    }
    let engine = env::var("FLASHBAKE_ENGINE").unwrap_or_else(|_| "auto".into());
    ensure!(
        matches!(engine.as_str(), "auto" | "native" | "buildkit"),
        "FLASHBAKE_ENGINE must be auto, native or buildkit"
    );
    let build = args.get(1).is_some_and(|s| s == "build");
    if build && engine == "buildkit" {
        return compat::build(&args[2..], "FLASHBAKE_ENGINE=buildkit", None);
    }
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(e)
            if build
                && matches!(
                    e.kind(),
                    clap::error::ErrorKind::UnknownArgument
                        | clap::error::ErrorKind::ArgumentConflict
                )
                && engine == "auto" =>
        {
            return compat::build(&args[2..], "extended build options", None);
        }
        Err(e) => e.exit(),
    };
    match cli.command {
        Action::Build(mut opts) => {
            let _elapsed = timing::start("build");
            opts.docker_source = docker_source;
            if opts.platform.is_none() {
                opts.platform = env::var("DOCKER_DEFAULT_PLATFORM")
                    .ok()
                    .filter(|s| !s.is_empty());
            }
            let raw = &args[2..];
            if opts.context == Path::new("-")
                || opts.context.to_string_lossy().contains("://")
                || opts.context.to_string_lossy().starts_with("git@")
            {
                return compat::build(raw, "stdin or remote build context", None);
            }
            let file = opts.file.clone().unwrap_or_else(|| {
                let p = opts.context.join("Dockerfile");
                if !p.exists() && opts.context.join("dockerfile").exists() {
                    opts.context.join("dockerfile")
                } else {
                    p
                }
            });
            let stdin = if file == Path::new("-") {
                let mut temp = tempfile::NamedTempFile::new()?;
                io::copy(&mut io::stdin().lock(), &mut temp)?;
                Some(temp)
            } else {
                None
            };
            let input = stdin.as_ref().map(|t| t.path());
            let text = fs::read_to_string(input.unwrap_or(&file))
                .with_context(|| format!("reading {}", file.display()))?;
            let text = text.trim_start_matches('\u{feff}');
            let dockerfile = match parse_dockerfile::parse(text) {
                Ok(f) => f,
                Err(_) if engine == "auto" => {
                    return compat::build(raw, "Dockerfile syntax", input);
                }
                Err(e) => return Err(e.into()),
            };
            if let Some(reason) = frontend::compatibility(&dockerfile, &opts) {
                return compat::build(raw, reason, input);
            }
            output::names(&opts)?;
            ensure!(
                !opts.pull || !cli::offline(),
                "--pull conflicts with FLASHBAKE_OFFLINE=1"
            );
            let store = Store::open()?;
            let image = match frontend::build(&store, &opts, &dockerfile, &file) {
                Err(e) if e.is::<frontend::InheritedOnBuild>() => {
                    return compat::build(raw, "inherited ONBUILD", input);
                }
                result => result?,
            };
            let _export = timing::start("publish");
            output::publish(&store, &image, &opts)?;
        }
        Action::Pull {
            image,
            platform,
            unpack,
            no_unpack,
        } => {
            let unpack = unpack || (cfg!(target_os = "linux") && !no_unpack);
            ensure!(
                !unpack || cfg!(target_os = "linux"),
                "pull --unpack requires Linux"
            );
            let store = Store::open()?;
            let arch = registry::arch(platform.as_deref())?;
            let executor = runtime::Executor::default();
            let base = registry::base(
                &store,
                &image,
                arch,
                !cli::offline(),
                cli::offline(),
                false,
                unpack.then_some(&executor),
            )?;
            #[cfg(target_os = "linux")]
            if unpack {
                executor.unpack(&store, &base).context(
                    "preparing the base filesystem (use pull --no-unpack for blobs only)",
                )?;
            }
            cli::line(format_args!(
                "{image} linux/{arch} ({} layers)",
                base.layers.len()
            ))?;
        }
        Action::Load {
            input,
            tag,
            platform,
        } => {
            let store = Store::open()?;
            let name = registry::tag(&tag)?;
            let arch = platform
                .as_deref()
                .map(|p| registry::arch(Some(p)))
                .transpose()?;
            let built = if let Some(path) = input {
                store.import_oci(fs::File::open(path)?, arch)?
            } else {
                store.import_oci(io::stdin().lock(), arch)?
            };
            store.tag(&built.config.digest, &built)?;
            store.tag(&name, &built)?;
            cli::line(format_args!("{} {name}", built.manifest.digest))?;
        }
        Action::Push { image } => {
            ensure!(!cli::offline(), "cannot push in offline mode");
            let store = Store::open()?;
            let name = registry::tag(&image)?;
            let built = registry::local(&store, &name)?.context("unknown local image")?;
            registry::push(&store, &name, &built.commit(&store)?)?;
        }
        Action::Inspect { image } => {
            let store = Store::open()?;
            let name = registry::local_name(&image)?;
            let built = registry::local(&store, &name)?.context("unknown local image")?;
            cli::line(format_args!(
                "{}",
                serde_json::to_string_pretty(&built.config)?
            ))?;
        }
        Action::Save { image, output } => {
            let store = Store::open()?;
            let name = registry::local_name(&image)?;
            let built = registry::local(&store, &name)?.context("unknown local image")?;
            let committed = built.commit(&store)?;
            output::write_to(output.as_deref().unwrap_or(Path::new("-")), |out| {
                let tags = if store::hex_digest(&name).is_ok() {
                    vec![]
                } else {
                    vec![name]
                };
                output::archive(&store, &committed, &tags, true, out)
            })?;
        }
        #[cfg(target_os = "linux")]
        Action::Run { dir } => runtime::worker(&dir)?,
    }
    Ok(())
}
