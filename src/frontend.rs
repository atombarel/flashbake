//! Dockerfile planning and native instruction evaluation.
use crate::{
    cli::{self, Build},
    context::{ContextFiles, Copy, Ignore, Item},
    mounts::CacheMount,
    registry,
    rootfs::{Catalog, absolute, stage_files},
    runtime::{Executor, Run},
    store::{Image, Store, key},
    vars::{Vars, expand, pairs, words},
};
use anyhow::{Context, Result, bail, ensure};
use parse_dockerfile::{
    Command, Dockerfile, Flag, HealthcheckArguments, Instruction as Op, JsonOrStringArray, Source,
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug)]
pub struct InheritedOnBuild;

impl std::fmt::Display for InheritedOnBuild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("base uses ONBUILD")
    }
}

impl std::error::Error for InheritedOnBuild {}

/// Decide before executing any RUN. Never retry a failed build in a second engine.
pub fn compatibility(file: &Dockerfile<'_>, opts: &Build) -> Option<&'static str> {
    if opts.push && opts.load {
        return Some("simultaneous Docker and registry outputs");
    }
    if file.parser_directives.syntax.as_ref().is_some_and(|s| {
        !matches!(
            s.value.value,
            "docker/dockerfile:1" | "docker/dockerfile:1.0"
        ) && !s.value.value.starts_with("docker/dockerfile:1.")
    }) {
        return Some("custom Dockerfile frontend");
    }
    if file
        .parser_directives
        .escape
        .as_ref()
        .is_some_and(|s| s.value.value != '\\')
    {
        return Some("custom escape directive");
    }
    for op in &file.instructions {
        match op {
            Op::Add(_) => return Some("ADD"),
            Op::Onbuild(_) => return Some("ONBUILD"),
            Op::Run(r)
                if !r.here_docs.is_empty()
                    || r.options.iter().any(|o| match o.name.value.as_ref() {
                        "network" => false,
                        "mount" => o
                            .value
                            .as_ref()
                            .is_none_or(|v| CacheMount::parse(&v.value).is_err()),
                        _ => true,
                    }) =>
            {
                return Some("RUN mount, heredoc or extended option");
            }
            Op::Run(_) if !cfg!(target_os = "linux") => return Some("RUN outside Linux"),
            Op::Copy(c)
                if c.options.iter().any(|o| {
                    !matches!(o.name.value.as_ref(), "link" | "from" | "chown" | "chmod")
                        || (o.name.value == "chmod"
                            && o.value
                                .as_ref()
                                .is_some_and(|v| v.value.contains(['+', '-', '='])))
                }) || c.src.iter().any(|s| !matches!(s, Source::Path(_))) =>
            {
                return Some("extended COPY syntax");
            }
            Op::From(f) if f.options.iter().any(|o| o.name.value != "platform") => {
                return Some("extended FROM option");
            }
            _ => {}
        }
    }
    if opts
        .platform
        .as_deref()
        .is_some_and(|p| registry::arch(Some(p)).is_err())
    {
        return Some("platform list or emulation");
    }
    if opts.platform.is_some()
        && registry::arch(opts.platform.as_deref()).ok() != registry::arch(None).ok()
        && file.instructions.iter().any(|op| matches!(op, Op::Run(_)))
    {
        return Some("cross-platform execution");
    }
    if opts.provenance.as_ref().is_some_and(|v| v != "false") {
        return Some("attestations");
    }
    if !matches!(opts.progress.as_str(), "plain" | "quiet" | "auto") {
        return Some("progress renderer");
    }
    if opts.export().is_err() {
        return Some("extended output options");
    }
    None
}

fn flag<'a>(flags: &'a [Flag<'_>], name: &str) -> Option<&'a str> {
    flags
        .iter()
        .find(|f| f.name.value == name)
        .map(|f| f.value.as_ref().map(|s| s.value.as_ref()).unwrap_or("true"))
}

fn declare(text: &str, args: &mut Vars, supplied: &Vars, env: &Vars, globals: &Vars) -> Result<()> {
    for s in words(text, env)? {
        let (k, default) = s
            .split_once('=')
            .map_or((s.as_str(), None), |(k, v)| (k, Some(v.to_owned())));
        ensure!(!k.is_empty(), "empty ARG name");
        let value = supplied
            .get(k)
            .cloned()
            .or(default)
            .or_else(|| args.get(k).or_else(|| globals.get(k)).cloned());
        if let Some(value) = value {
            args.insert(k.to_owned(), value);
        }
    }
    Ok(())
}

#[derive(Clone)]
struct Stage {
    image: Image,
    // Cloning a parent stage must not turn its build steps into base layers.
    base_layers: usize,
    // Only layers emitted by this frontend have unique, normalized tar paths.
    has_native_layer: bool,
    args: Vars,
    cmd_set: bool,
}

impl Stage {
    fn new(mut image: Image) -> Result<Self> {
        ensure!(
            image.config["config"]["OnBuild"]
                .as_array()
                .is_none_or(Vec::is_empty),
            InheritedOnBuild
        );
        if image.config["config"].is_null() {
            image.config["config"] = json!({});
        }
        image
            .config
            .as_object_mut()
            .context("missing image config")?
            .remove("created");
        if image.config["config"]["Env"].is_null() {
            image.config["config"]["Env"] = json!([]);
        }
        let mut stage = Self {
            base_layers: image.layers.len(),
            has_native_layer: false,
            image,
            args: Vars::new(),
            cmd_set: false,
        };
        if !stage.variables().contains_key("PATH") {
            stage.set_env("PATH", PATH)?;
        }
        Ok(stage)
    }
    fn config(&self) -> &Value {
        &self.image.config["config"]
    }
    fn cwd(&self) -> &str {
        self.config()["WorkingDir"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("/")
    }
    fn user(&self) -> &str {
        self.config()["User"].as_str().unwrap_or("")
    }
    fn variables(&self) -> Vars {
        let mut env = self.args.clone();
        if let Some(list) = self.config()["Env"].as_array() {
            for field in list {
                if let Some((name, value)) = field.as_str().and_then(|s| s.split_once('=')) {
                    env.insert(name.into(), value.into());
                }
            }
        }
        env
    }
    fn set_env(&mut self, k: &str, v: &str) -> Result<()> {
        let arr = self.image.config["config"]["Env"]
            .as_array_mut()
            .context("base has invalid Env")?;
        let pair = json!(format!("{k}={v}"));
        if let Some(slot) = arr.iter_mut().find(|x| {
            x.as_str()
                .and_then(|v| v.split_once('='))
                .is_some_and(|(key, _)| key == k)
        }) {
            *slot = pair;
        } else {
            arr.push(pair);
        }
        Ok(())
    }
    fn command(&self, cmd: &Command<'_>) -> Result<Vec<String>> {
        Ok(match cmd {
            Command::Exec(exec) => exec.value.iter().map(|v| v.value.to_string()).collect(),
            Command::Shell(shell) => {
                let mut args = if self.config()["Shell"].is_null() {
                    vec!["/bin/sh".into(), "-c".into()]
                } else {
                    serde_json::from_value(self.config()["Shell"].clone())?
                };
                args.push(shell.value.replace("\\\r\n", "").replace("\\\n", ""));
                args
            }
            _ => bail!("unsupported command form"),
        })
    }

    fn metadata(&mut self, op: &Op<'_>, env: &Vars) -> Result<&'static str> {
        let kind = match op {
            Op::Env(e) => {
                for (k, v) in pairs(&e.arguments.value, env)? {
                    self.set_env(&k, &v)?;
                }
                "ENV"
            }
            Op::Label(l) => {
                for (k, v) in pairs(&l.arguments.value, env)? {
                    self.image.config["config"]["Labels"][k] = json!(v);
                }
                "LABEL"
            }
            Op::Cmd(c) => {
                self.image.config["config"]["Cmd"] = json!(self.command(&c.arguments)?);
                self.image.config["config"]["ArgsEscaped"] = json!(true);
                self.cmd_set = true;
                "CMD"
            }
            Op::Entrypoint(e) => {
                if !self.cmd_set {
                    // BuildKit clears Cmd with omitempty: the key disappears.
                    if let Some(config) = self.image.config["config"].as_object_mut() {
                        config.remove("Cmd");
                    }
                }
                self.image.config["config"]["Entrypoint"] = json!(self.command(&e.arguments)?);
                "ENTRYPOINT"
            }
            Op::Shell(s) => {
                self.image.config["config"]["Shell"] = json!(
                    s.arguments
                        .iter()
                        .map(|s| s.value.as_ref())
                        .collect::<Vec<_>>()
                );
                "SHELL"
            }
            Op::User(u) => {
                self.image.config["config"]["User"] = json!(expand(&u.arguments.value, env)?);
                "USER"
            }
            Op::Expose(e) => {
                for a in &e.arguments {
                    for port in expand(&a.value, env)?.split_whitespace() {
                        let (range, proto) = port.split_once('/').unwrap_or((port, "tcp"));
                        ensure!(
                            matches!(proto, "tcp" | "udp" | "sctp"),
                            "invalid protocol {proto}"
                        );
                        let (lo, hi) = range.split_once('-').unwrap_or((range, range));
                        let (lo, hi) = (lo.parse::<u16>()?, hi.parse::<u16>()?);
                        ensure!(lo <= hi, "invalid port range");
                        for n in lo..=hi {
                            self.image.config["config"]["ExposedPorts"][format!("{n}/{proto}")] =
                                json!({});
                        }
                    }
                }
                "EXPOSE"
            }
            Op::Volume(v) => {
                let paths: Vec<_> = match &v.arguments {
                    JsonOrStringArray::Json(j) => j.value.iter().collect(),
                    JsonOrStringArray::String(s) => s.iter().collect(),
                };
                for p in paths {
                    self.image.config["config"]["Volumes"][expand(&p.value, env)?] = json!({});
                }
                "VOLUME"
            }
            Op::Stopsignal(s) => {
                self.image.config["config"]["StopSignal"] = json!(expand(&s.arguments.value, env)?);
                "STOPSIGNAL"
            }
            Op::Maintainer(m) => {
                self.image.config["author"] = json!(m.name.value);
                "MAINTAINER"
            }
            Op::Healthcheck(h) => {
                let test = match &h.arguments {
                    HealthcheckArguments::None { .. } => vec!["NONE".into()],
                    HealthcheckArguments::Cmd { arguments, .. } => match arguments {
                        Command::Exec(_) => {
                            let mut cmd = self.command(arguments)?;
                            cmd.insert(0, "CMD".into());
                            cmd
                        }
                        Command::Shell(cmd) => vec!["CMD-SHELL".into(), cmd.value.to_owned()],
                        _ => bail!("unsupported healthcheck"),
                    },
                    _ => bail!("unsupported healthcheck form"),
                };
                let mut check = json!({"Test":test});
                for opt in &h.options {
                    let val = &opt
                        .value
                        .as_ref()
                        .context("HEALTHCHECK flag requires a value")?
                        .value;
                    let name = match opt.name.value.as_ref() {
                        "interval" => "Interval",
                        "timeout" => "Timeout",
                        "start-period" => "StartPeriod",
                        "start-interval" => "StartInterval",
                        "retries" => {
                            check["Retries"] = json!(val.parse::<u32>()?);
                            continue;
                        }
                        other => bail!("unknown HEALTHCHECK flag {other}"),
                    };
                    check[name] = json!(u64::try_from(humantime::parse_duration(val)?.as_nanos())?);
                }
                self.image.config["config"]["Healthcheck"] = check;
                "HEALTHCHECK"
            }
            _ => bail!("unsupported Dockerfile instruction"),
        };
        Ok(kind)
    }
}

struct Builder<'a> {
    files: ContextFiles<'a>,
    executor: Executor,
    bases: RefCell<BTreeMap<(String, String), Image>>,
    options: &'a Build,
    globals: Vars,
    supplied: Vars,
    gzip_level: Option<u8>,
    arch: &'static str,
}

impl Builder<'_> {
    fn base(&self, name: &str, arch: &str, needs_rootfs: bool) -> Result<Image> {
        // Pin mutable tags once per invocation, even with multiple stages
        // or repeated --pull. A Docker socket probe can also be expensive.
        let k = (name.to_owned(), arch.to_owned());
        if let Some(image) = self.bases.borrow().get(&k) {
            return Ok(image.clone());
        }
        let image = registry::base(
            self.files.store,
            name,
            arch,
            self.options.pull,
            cli::offline(),
            self.options.docker_source,
            needs_rootfs.then_some(&self.executor),
        )?;
        self.bases.borrow_mut().insert(k, image.clone());
        Ok(image)
    }
    fn instruction(
        &self,
        stage: &mut Stage,
        catalog: &mut Catalog,
        op: &Op<'_>,
        previous: &[Option<Stage>],
        names: &[Option<String>],
    ) -> Result<()> {
        let env = stage.variables();
        let mut result = None;
        let mut text = String::new();
        let kind = match op {
            Op::Arg(a) => {
                declare(
                    &a.arguments.value,
                    &mut stage.args,
                    &self.supplied,
                    &env,
                    &self.globals,
                )?;
                "ARG"
            }
            Op::Workdir(w) => {
                let dir = absolute(stage.cwd(), &expand(&w.arguments.value, &env)?)?;
                catalog.update(self.files.store, &stage.image)?;
                let dest = catalog.destination(&dir)?;
                if !catalog.is_dir(&dest) {
                    let (u, g, _) = catalog.owner(stage.user(), false)?;
                    let mut dirs = Vec::new();
                    for p in dest.ancestors() {
                        if catalog.is_dir(p) {
                            break;
                        }
                        ensure!(!catalog.exists(p), "WORKDIR over an existing file");
                        dirs.push(Item::dir(p.to_owned(), u, g));
                    }
                    dirs.reverse();
                    result = Some(self.files.layer(
                        dirs,
                        self.gzip_level,
                        self.options.no_cache,
                    )?);
                }
                stage.image.config["config"]["WorkingDir"] = json!(dir);
                text = dir;
                "WORKDIR"
            }
            Op::Copy(c) => {
                let dest = expand(&c.dest.value, &env)?;
                ensure!(!dest.is_empty(), "empty COPY destination");
                let mut destpath = absolute(stage.cwd(), &dest)?;
                if (dest.ends_with('/') || dest == "." || dest.ends_with("/."))
                    && !destpath.ends_with('/')
                {
                    destpath.push('/');
                }
                let mut spec = Copy {
                    dest: destpath,
                    ..Default::default()
                };
                for src in &c.src {
                    let Source::Path(p) = src else {
                        bail!("COPY heredoc requires BuildKit")
                    };
                    spec.sources.push(expand(&p.value, &env)?);
                }
                for opt in &c.options {
                    let value = opt
                        .value
                        .as_ref()
                        .map(|s| s.value.as_ref())
                        .unwrap_or("true");
                    match opt.name.value.as_ref() {
                        "link" => spec.link = value.parse()?,
                        "from" => spec.from = Some(value.to_owned()),
                        "chown" => spec.owner = Some(expand(value, &env)?),
                        "chmod" => {
                            let mode = u32::from_str_radix(&expand(value, &env)?, 8)?;
                            ensure!(mode <= 0o7777, "invalid mode");
                            spec.mode = Some(mode);
                        }
                        f => bail!("unsupported COPY option {f}"),
                    }
                }
                text = format!("{} {}", spec.sources.join(" "), dest);
                result = Some(if let Some(source) = &spec.from {
                    let external;
                    let (source_image, has_native_layer) =
                        if let Some(index) = stage_id(names, source) {
                            let src = previous
                                .get(index)
                                .and_then(Option::as_ref)
                                .context("invalid source stage")?;
                            (&src.image, src.has_native_layer)
                        } else {
                            external = self.base(source, self.arch, false)?;
                            (&external, false)
                        };
                    let store = self.files.store;
                    let id = key((
                        "stage-copy-v3",
                        &source_image.layers,
                        &stage.image.layers,
                        &spec,
                        self.gzip_level,
                    ))?;
                    if !self.options.no_cache
                        && let Some(layer) = store.cached_step(&id)?
                    {
                        (layer, true)
                    } else if has_native_layer
                        && let Some(top) = source_image.layers.last()
                        && let Some(layer) =
                            spec.stream_file(store, top, &stage.image, catalog, self.gzip_level)?
                    {
                        store.remember(&id, &layer)?;
                        (layer, false)
                    } else {
                        let dir = stage_files(store, source_image, &spec.sources)?;
                        let source_catalog = if spec.owner.is_none() {
                            Some(Catalog::load(store, source_image)?)
                        } else {
                            None
                        };
                        let files = ContextFiles {
                            root: dir.path(),
                            source_catalog: source_catalog.as_ref(),
                            ignore: &Ignore::default(),
                            store,
                        };
                        let copied = files.copy(
                            &stage.image,
                            catalog,
                            &spec,
                            self.options.no_cache,
                            self.gzip_level,
                        )?;
                        store.remember(&id, &copied.0)?;
                        copied
                    }
                } else {
                    self.files.copy(
                        &stage.image,
                        catalog,
                        &spec,
                        self.options.no_cache,
                        self.gzip_level,
                    )?
                });
                "COPY"
            }
            Op::Run(r) => {
                let run = Run {
                    argv: stage.command(&r.arguments)?,
                    cwd: stage.cwd().into(),
                    user: stage.user().into(),
                    network: if self.options.network == "none" {
                        "none".into()
                    } else {
                        flag(&r.options, "network")
                            .unwrap_or(&self.options.network)
                            .to_owned()
                    },
                    gzip_level: self.gzip_level,
                    mounts: r
                        .options
                        .iter()
                        .filter(|o| o.name.value == "mount")
                        .map(|o| {
                            let raw = &o
                                .value
                                .as_ref()
                                .context("missing mount specification")?
                                .value;
                            CacheMount::parse(&expand(raw, &env)?)
                        })
                        .collect::<Result<_>>()?,
                    env,
                };
                text = run.argv.join(" ");
                result = Some(run.execute(
                    &self.executor,
                    self.files.store,
                    &stage.image,
                    stage.base_layers,
                    self.options.no_cache,
                )?);
                "RUN"
            }
            op => stage.metadata(op, &env)?,
        };
        let history = format!("{kind} {text}").trim_end().to_owned();
        if let Some((layer, hit)) = &result {
            stage.image.append(layer);
            stage.has_native_layer = true;
            self.options.log(format_args!(
                "[flashbake] {} {history}",
                if *hit { "CACHED" } else { "BUILT" }
            ));
        } else {
            self.options.log(format_args!("[flashbake] {history}"));
        }
        stage.image.history(&history, result.is_none())
    }
}

fn stage_id(names: &[Option<String>], source: &str) -> Option<usize> {
    source.parse().ok().or_else(|| {
        names.iter().position(|name| {
            name.as_ref()
                .is_some_and(|s| s.eq_ignore_ascii_case(source))
        })
    })
}

pub fn build(
    store: &Store,
    opts: &Build,
    dockerfile: &Dockerfile<'_>,
    path: &Path,
) -> Result<Image> {
    let context = opts.context.canonicalize()?;
    ensure!(context.is_dir(), "expected a local build context");
    let ignore = Ignore::load(&context, path)?;
    let arch = registry::arch(opts.platform.as_deref())?;
    let supplied = opts.args();
    let mut globals = Vars::new();
    for (prefix, architecture) in [("BUILD", registry::arch(None)?), ("TARGET", arch)] {
        globals.insert(format!("{prefix}OS"), "linux".into());
        globals.insert(format!("{prefix}ARCH"), architecture.into());
        globals.insert(format!("{prefix}VARIANT"), String::new());
        globals.insert(format!("{prefix}PLATFORM"), format!("linux/{architecture}"));
    }
    for a in dockerfile.global_args() {
        let prev = globals.clone();
        declare(
            &a.arguments.value,
            &mut globals,
            &supplied,
            &prev,
            &Vars::new(),
        )?;
    }
    let export_level = opts.export()?.gzip_level;
    let mut b = Builder {
        executor: Executor::default(),
        bases: RefCell::default(),
        files: ContextFiles {
            root: &context,
            source_catalog: None,
            ignore: &ignore,
            store,
        },
        options: opts,
        globals,
        supplied,
        gzip_level: export_level,
        arch,
    };
    let stages: Vec<_> = dockerfile.stages().collect();
    ensure!(!stages.is_empty(), "Dockerfile requires a FROM instruction");
    let names: Vec<_> = stages
        .iter()
        .map(|s| s.from.as_.as_ref().map(|(_, n)| n.value.to_string()))
        .collect();
    let target = if let Some(t) = &opts.target {
        stage_id(&names, t).with_context(|| format!("unknown target {t}"))?
    } else {
        stages.len() - 1
    };
    ensure!(target < stages.len(), "target stage out of range");
    let bases: Vec<String> = stages
        .iter()
        .map(|s| expand(&s.from.image.value, &b.globals))
        .collect::<Result<_>>()?;
    let mut used = BTreeSet::from([target]);
    // Only FROM ancestry contributes layers to the exported image. Stages
    // reached solely via COPY can keep the fast, reusable cache encoding.
    let mut exported = vec![false; stages.len()];
    exported[target] = true;
    // A RUN in a child stage also needs the filesystem of its FROM ancestors.
    let mut runs = vec![false; stages.len()];
    for i in (0..=target).rev() {
        if !used.contains(&i) {
            continue;
        }
        runs[i] |= stages[i]
            .instructions
            .iter()
            .any(|op| matches!(op, Op::Run(_)));
        if let Some(j) = stage_id(&names[..i], &bases[i]) {
            ensure!(j < i, "circular FROM");
            runs[j] |= runs[i];
            exported[j] |= exported[i];
            used.insert(j);
        }
        for op in stages[i].instructions {
            if let Op::Copy(c) = op
                && let Some(src) = flag(&c.options, "from")
                && let Some(j) = stage_id(&names, src)
            {
                ensure!(j < i, "invalid or circular COPY --from={src}");
                used.insert(j);
            }
        }
    }
    // Resolve only the external bases of reachable stages before any RUN.
    // Inherited ONBUILD triggers can then select the upstream frontend
    // without accidentally running an earlier stage twice.
    let mut initial = vec![None; stages.len()];
    let transient = std::env::var("FLASHBAKE_SNAPSHOTTER").as_deref() == Ok("tmpfs");
    // If two stages share a base, resolve the one needing extraction first.
    // The second lookup will reuse the pinned image.
    let mut order: Vec<_> = used.iter().copied().collect();
    order.sort_by_key(|&i| !runs[i]);
    for i in order {
        let definition = &stages[i];
        let base = &bases[i];
        if stage_id(&names[..i], base).is_none() {
            let platform = flag(&definition.from.options, "platform")
                .map(|p| expand(p, &b.globals))
                .transpose()?;
            let a = if platform.is_some() {
                registry::arch(platform.as_deref())?
            } else {
                arch
            };
            let prefetch = runs[i] && (opts.docker_source || !transient);
            let mut stage = Stage::new(b.base(base, a, prefetch)?)?;
            // The Docker shim may already be streaming the base into tmpfs.
            if opts.docker_source || transient {
                stage.base_layers = 0;
            }
            initial[i] = Some(stage);
        }
    }
    let mut results = vec![None; stages.len()];
    for i in used {
        b.gzip_level = if exported[i] {
            export_level
        } else {
            export_level.map(|_| 1)
        };
        let definition = &stages[i];
        let base = &bases[i];
        opts.log(format_args!("[flashbake] stage {i} FROM {base}"));
        let mut stage: Stage = if let Some(j) = stage_id(&names[..i], base) {
            results[j].clone().context("missing parent stage")?
        } else {
            initial[i].take().context("missing resolved base")?
        };
        stage.cmd_set = false;
        // If a stage needs a filesystem and consults directory metadata
        // before its first RUN, generate both in one decompression pass.
        #[cfg(target_os = "linux")]
        if let Some(first_run) = definition
            .instructions
            .iter()
            .position(|op| matches!(op, Op::Run(_)))
            && definition.instructions[..first_run]
                .iter()
                .any(|op| match op {
                    Op::Workdir(_) => true,
                    Op::Copy(c) => flag(&c.options, "link") != Some("true"),
                    _ => false,
                })
        {
            b.executor.prepare(store, &stage.image, stage.base_layers)?;
        }
        let mut catalog = Catalog::default();
        for (n, op) in definition.instructions.iter().enumerate() {
            b.instruction(&mut stage, &mut catalog, op, &results[..i], &names)
                .with_context(|| format!("stage {i}, instruction {}", n + 1))?;
        }
        results[i] = Some(stage);
    }
    let mut image = results[target]
        .take()
        .context("target was not built")?
        .image;
    for label in &opts.labels {
        let (k, v) = label.split_once('=').unwrap_or((label, ""));
        image.config["config"]["Labels"][k] = json!(v);
    }
    Ok(image)
}
