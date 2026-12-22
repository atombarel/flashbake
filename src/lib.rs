mod add;
mod archive;
mod attest;
mod bundle;
mod cache;
mod checks;
mod cli;
mod compat;
mod context;
mod docker;
mod encoding;
mod frontend;
#[cfg(any(test, fuzzing))]
pub mod fuzz;
mod gc;
mod kaniko;
mod metadata;
mod mounts;
mod output;
mod parallel;
mod permissions;
mod platform;
mod registry;
mod registry_config;
mod resources;
mod rootfs;
mod runtime;
mod sources;
mod stargz;
mod store;
mod syntax;
#[cfg(any(test, fuzzing))]
pub(crate) mod testing;
mod timing;
mod vars;
mod winlayers;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use cli::{Action, Cli};
use platform::Platform;
use std::{env, fs, io, os::unix::process::CommandExt, path::Path, process::Command};
use store::Store;

/// The `flashbake` command line. The binary target is a thin wrapper around
/// this function, so fuzz targets can link the same code as a library.
pub fn main() -> Result<()> {
    match run() {
        Err(err) if cli::raw_json() => {
            let error = format!("{err:#}");
            let digest = format!("sha256:{}", store::hash(&error));
            cli::vertex(
                &digest,
                "build failed",
                &jiff::Timestamp::now().to_string(),
                true,
                Some(&error),
            );
            std::process::exit(1)
        }
        result => result,
    }
}

fn run() -> Result<()> {
    let args: Vec<_> = env::args().collect();
    match Path::new(&args[0]).file_name().and_then(|s| s.to_str()) {
        Some("executor") => kaniko::run(&args[1..]),
        Some("docker") => dispatch(args),
        _ if args.get(1).is_some_and(|s| s == "kaniko") => kaniko::run(&args[2..]),
        _ => dispatch(args),
    }
}

fn dispatch(mut args: Vec<String>) -> Result<()> {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    if args.get(1).is_some_and(|s| s == "__pod_run") {
        return runtime::pod::supervise(&args[2..]);
    }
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
    if build {
        cli::set_raw_json(
            args.iter().any(|a| a == "--progress=rawjson")
                || args
                    .windows(2)
                    .any(|p| p[0] == "--progress" && p[1] == "rawjson"),
        );
    }
    runtime::validate_runtime()?;
    if build {
        runtime::select()?;
    }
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
        Err(e) if cli::raw_json() && e.use_stderr() => return Err(e.into()),
        Err(e) => e.exit(),
    };
    match cli.command {
        Action::Build(mut opts) => {
            cli::set_raw_json(opts.progress == "rawjson");
            let _elapsed = timing::start("build");
            opts.docker_source = docker_source;
            opts.proxies = docker::proxy_args(&opts.args());
            let platform = if opts.platform.is_empty() {
                env::var("DOCKER_DEFAULT_PLATFORM")
                    .ok()
                    .filter(|s| !s.is_empty())
            } else {
                Some(opts.platform.join(","))
            };
            let raw = &args[2..];
            let mut store = Store::open()?;
            if opts.single_snapshot || !opts.ignore_path.is_empty() {
                opts.ignore_path.sort();
                opts.ignore_path.dedup();
                store.snapshot_scope = Some(store::key((
                    "snapshot-v1",
                    opts.single_snapshot,
                    &opts.ignore_path,
                ))?);
                store.private_steps = !opts.ignore_path.is_empty();
            }
            let inputs = sources::Inputs::prepare(&store, &mut opts)?;
            let input = inputs.stdin();
            let text = fs::read_to_string(&inputs.file)
                .with_context(|| format!("reading {}", inputs.file.display()))?;
            let text = text.trim_start_matches('\u{feff}');
            let adapted = syntax::adapter(text)?;
            let mut normalized = syntax::normalize(adapted.unwrap_or_else(|| text.to_owned()))?;
            let (text, dockerfile) = match syntax::parse(&mut normalized) {
                Ok(f) => f,
                Err(_) if engine == "auto" => {
                    return compat::build(raw, "Dockerfile syntax", input);
                }
                Err(e) => return Err(e.into()),
            };
            if let Some(reason) = frontend::compatibility(&dockerfile, &opts) {
                return compat::build(raw, reason, input);
            }
            store.registry_push = !opts.docker_source
                && !cli::offline()
                && (opts.push || opts.exports()?.iter().any(|e| e.push));
            // A registry push can reference remote blobs, so every solve with
            // a push stays lazy. A RUN miss or a local export fetches the
            // layers it needs (see Store::materialize).
            store.lazy_push = store.registry_push;
            let ignore = context::Ignore::load(&opts.context, &inputs.file)?;
            let files = context::ContextFiles {
                root: &opts.context,
                source_catalog: inputs.metadata(&opts.context),
                ignore: &ignore,
                store: &store,
            };
            if checks::evaluate(&dockerfile, text, &opts, &files)? {
                return Ok(());
            }
            output::validate(&opts)?;
            ensure!(
                !opts.pull || !cli::offline(),
                "--pull conflicts with FLASHBAKE_OFFLINE=1"
            );
            let platforms = Platform::list(platform.as_deref())?;
            resources::Resources::parse(&opts, "sandbox", &[])?;
            mounts::Inputs::load(&opts, &[])?;
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            if runtime::use_pod() {
                runtime::pod::configure(&opts, &store, platforms.len())?;
            }
            let cache = cache::Plan::prepare(&store, &opts)?;
            let built = frontend::build(files, &opts, &dockerfile, &inputs, &platforms, text);
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            if runtime::use_pod() {
                mounts::linux::pod::flush_staged()?;
            }
            let mut images = match built {
                Err(ref e) if let Some(reason) = e.downcast_ref::<frontend::RequiresBuildkit>() => {
                    return compat::build(raw, reason.0, input);
                }
                result => result?,
            };
            let _export = timing::start("publish");
            cache.annotate(&store, &mut images)?;
            let images = images;
            if cache.has_exports() {
                // The cache and the image are independent publications. Push
                // them side by side; a shared registry session per repository
                // authenticates once and confirms each blob only once.
                std::thread::scope(|scope| {
                    let exported = std::thread::Builder::new()
                        .name("cache-export".into())
                        .spawn_scoped(scope, || cache.export(&store, &images, &opts))?;
                    let published = output::publish(&store, &images, &opts);
                    let exported = exported
                        .join()
                        .map_err(|_| anyhow::anyhow!("cache export failed"))?;
                    published.and(exported)
                })?;
            } else {
                output::publish(&store, &images, &opts)?;
            }
        }
        Action::Pull {
            image,
            platform,
            unpack,
            no_unpack,
        } => {
            let requested = (!platform.is_empty()).then(|| platform.join(","));
            let platforms = Platform::list(requested.as_deref())?;
            ensure!(
                !unpack || (cfg!(target_os = "linux") && platforms.iter().all(|p| p.os == "linux")),
                "pull --unpack requires Linux images on a Linux host"
            );
            let store = Store::open()?;
            ensure!(
                !unpack || !runtime::use_pod(),
                "pull --unpack requires the crun runtime"
            );
            let executor = runtime::Executor::default();
            for platform in platforms {
                let unpack = cfg!(target_os = "linux")
                    && platform.os == "linux"
                    && !no_unpack
                    && !runtime::use_pod();
                let base = registry::base(
                    &store,
                    &image,
                    &platform,
                    !cli::offline(),
                    cli::offline(),
                    false,
                    unpack.then_some(registry::Prefetch {
                        executor: &executor,
                        first: false,
                    }),
                )?;
                #[cfg(target_os = "linux")]
                if unpack {
                    executor.unpack(&store, &base).context(
                        "preparing the base filesystem (use pull --no-unpack for blobs only)",
                    )?;
                }
                cli::line(format_args!(
                    "{image} {platform} ({} layers)",
                    base.layers.len()
                ))?;
            }
        }
        Action::Load {
            input,
            tag,
            platform,
        } => {
            let store = Store::open()?;
            let platform = platform
                .as_deref()
                .map(str::parse::<Platform>)
                .transpose()?;
            let mut groups = match input {
                Some(path) if path != Path::new("-") => {
                    store.import(fs::File::open(path)?, platform.as_ref())?
                }
                _ => store.import(io::stdin().lock(), platform.as_ref())?,
            };
            if let Some(tag) = tag {
                let name = registry::tag(&tag)?;
                let bundle = archive::only(groups)?;
                groups = vec![bundle::Named {
                    names: vec![name],
                    bundle,
                }];
            }
            for group in groups {
                group.bundle.publish(&store, &group.names)?;
                cli::line(format_args!(
                    "{} {}",
                    group.bundle.id(),
                    group.names.join(", ")
                ))?;
            }
        }
        Action::Push {
            image,
            oci_mediatypes,
            push_by_digest,
        } => {
            ensure!(!cli::offline(), "cannot push in offline mode");
            let store = Store::open()?;
            let name = registry::tag(&image)?;
            let mut bundle = store.local(&name)?.context("unknown local image")?;
            if let Some(oci) = oci_mediatypes {
                bundle = encoding::media_types(&store, &bundle, oci)?;
            }
            registry::push(&store, &name, &bundle, push_by_digest)?;
        }
        Action::Inspect { image, platform } => {
            let store = Store::open()?;
            let name = registry::local_name(&image)?;
            let bundle = store.local(&name)?.context("unknown local image")?;
            let obj = if let Some(platform) = platform {
                bundle
                    .select(&store, &platform.parse()?)?
                    .context("platform not found")?
                    .image(&store)?
                    .config
            } else if bundle.indexes.is_empty() {
                bundle.manifests[0].image(&store)?.config
            } else {
                serde_json::from_slice(&store.read(&bundle.root)?)?
            };
            cli::line(format_args!("{}", serde_json::to_string_pretty(&obj)?))?;
        }
        Action::Prune { all, dry_run } => gc::prune(all, dry_run)?,
        Action::Save { images, output } => {
            let store = Store::open()?;
            let mut groups = vec![];
            for image in images {
                let name = registry::local_name(&image)?;
                let bundle = store
                    .local(&name)?
                    .with_context(|| format!("unknown local image {image}"))?;
                let names = if store::hex_digest(&name).is_ok() {
                    vec![]
                } else {
                    vec![name]
                };
                groups.push(bundle::Named { bundle, names });
            }
            output::Archive::new(&groups, true)?
                .save(&store, output.as_deref().unwrap_or(Path::new("-")))?;
        }
        #[cfg(target_os = "linux")]
        Action::Worker => runtime::remote::serve()?,
        #[cfg(target_os = "linux")]
        Action::Run {
            dir,
            raw_json,
            workers,
        } => {
            cli::set_raw_json(raw_json);
            runtime::worker(&dir, workers)?;
        }
    }
    Ok(())
}
