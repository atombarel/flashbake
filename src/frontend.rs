//! Dockerfile planning and native instruction evaluation.
use crate::{
    cli::{self, Build},
    context::{ContextFiles, Copy, Ignore, Item},
    mounts::{Kind, Mount},
    platform::Platform,
    registry::{self, Prefetch},
    rootfs::{Catalog, absolute, stage_files},
    runtime::{Executor, Run},
    store::{Image, Layer, key},
    vars::{Vars, expand, pairs, words},
};
use anyhow::{Context, Result, bail, ensure};
use parse_dockerfile::{
    Command, Dockerfile, Flag, HealthcheckArguments, Instruction as Op, JsonOrStringArray,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, OnceLock},
};

const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug)]
pub struct RequiresBuildkit(pub &'static str);

impl std::fmt::Display for RequiresBuildkit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for RequiresBuildkit {}

/// Decide before executing any RUN. Never retry a failed build in a second engine.
pub fn compatibility(file: &Dockerfile<'_>, opts: &Build) -> Option<&'static str> {
    if file
        .parser_directives
        .syntax
        .as_ref()
        .is_some_and(|s| !crate::syntax::builtin(s.value.value))
    {
        return Some("custom Dockerfile frontend");
    }
    for op in &file.instructions {
        match op {
            Op::Add(c)
                if c.options.iter().any(|o| {
                    !matches!(
                        o.name.value.as_ref(),
                        "link"
                            | "chown"
                            | "chmod"
                            | "exclude"
                            | "keep-git-dir"
                            | "checksum"
                            | "unpack"
                    )
                }) =>
            {
                return Some("extended ADD syntax");
            }
            Op::Run(r)
                if r.options.iter().any(|o| {
                    !matches!(
                        o.name.value.as_ref(),
                        "network" | "mount" | "security" | "device"
                    )
                }) =>
            {
                return Some("extended RUN option");
            }
            Op::Copy(c)
                if c.options.iter().any(|o| {
                    !matches!(
                        o.name.value.as_ref(),
                        "link" | "from" | "chown" | "chmod" | "parents" | "exclude"
                    )
                }) =>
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
        .attest
        .iter()
        .chain(&opts.sbom)
        .any(|s| s.split(',').any(|value| value.starts_with("generator=")))
    {
        return Some("custom SBOM generator");
    }
    if !matches!(
        opts.progress.as_str(),
        "plain" | "quiet" | "auto" | "tty" | "rawjson"
    ) {
        return Some("progress renderer");
    }
    if opts.exports().is_err() {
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

fn declare(
    text: &str,
    args: &mut Vars,
    supplied: &Vars,
    env: &Vars,
    globals: &Vars,
    escape: char,
) -> Result<Vec<String>> {
    let mut defined = Vec::new();
    for s in words(text, env, escape)? {
        let (k, default) = s
            .split_once('=')
            .map_or((s.as_str(), None), |(k, v)| (k, Some(v.to_owned())));
        ensure!(!k.is_empty(), "empty ARG name");
        let value = supplied
            .get(k)
            .cloned()
            .or(default)
            .or_else(|| globals.get(k).cloned());
        if value.is_some() {
            defined.push(k.to_owned());
        }
        if let Some(value) = value.or_else(|| args.get(k).cloned()) {
            args.insert(k.to_owned(), value);
        }
    }
    Ok(defined)
}

#[derive(Clone)]
struct Stage {
    image: Image,
    // Cloning a parent stage must not turn its build steps into base layers.
    base_layers: usize,
    // Only layers emitted by this frontend have unique, normalized tar paths.
    has_native_layer: bool,
    args: Vars,
    // Like BuildKit's AddEnv, an ARG with a value hides an earlier ENV of the
    // same name in RUN and in substitutions, without changing the config.
    arg_env: std::collections::BTreeSet<String>,
    cmd_set: bool,
    escape: char,
}

impl Stage {
    fn new(mut image: Image) -> Result<Self> {
        image.source_layers = image.layers.len();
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
            arg_env: Default::default(),
            cmd_set: false,
            escape: '\\',
        };
        if stage.image.config["os"] == "linux" && !stage.variables().contains_key("PATH") {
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
    fn absolute(&self, path: &str) -> Result<String> {
        if self.image.windows() {
            absolute(
                &crate::winlayers::path(self.cwd())?,
                &crate::winlayers::path(path)?,
            )
        } else {
            absolute(self.cwd(), path)
        }
    }
    fn user(&self) -> &str {
        self.config()["User"].as_str().unwrap_or("")
    }
    fn variables(&self) -> Vars {
        let mut env = self.args.clone();
        if let Some(list) = self.config()["Env"].as_array() {
            for field in list {
                if let Some((name, value)) = field.as_str().and_then(|s| s.split_once('='))
                    && !self.arg_env.contains(name)
                {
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
                    if self.image.config["os"] == "windows" {
                        vec!["cmd".into(), "/S".into(), "/C".into()]
                    } else {
                        vec!["/bin/sh".into(), "-c".into()]
                    }
                } else {
                    serde_json::from_value(self.config()["Shell"].clone())?
                };
                args.push(shell_command(shell.value, self.escape));
                args
            }
            _ => bail!("unsupported command form"),
        })
    }

    fn metadata(&mut self, op: &Op<'_>, env: &Vars) -> Result<&'static str> {
        let kind = match op {
            Op::Env(e) => {
                for (k, v) in pairs(&e.arguments.value, env, self.escape)? {
                    self.set_env(&k, &v)?;
                    self.arg_env.remove(&k);
                }
                "ENV"
            }
            Op::Label(l) => {
                for (k, v) in pairs(&l.arguments.value, env, self.escape)? {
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
                self.image.config["config"]["User"] =
                    json!(expand(&u.arguments.value, env, self.escape)?);
                "USER"
            }
            Op::Expose(e) => {
                for a in &e.arguments {
                    for port in expand(&a.value, env, self.escape)?.split_whitespace() {
                        let (range, proto) = port.split_once('/').unwrap_or((port, "tcp"));
                        let proto = proto.to_ascii_lowercase();
                        ensure!(
                            matches!(proto.as_str(), "tcp" | "udp" | "sctp"),
                            "invalid protocol {proto}"
                        );
                        // Like BuildKit, expose the container port of
                        // `[ip:]hostPort:containerPort`. The ExposeInvalidFormat
                        // check warns about the host part.
                        let range = match range.rsplit_once(':') {
                            Some((host, container)) => {
                                let host = host.rsplit_once(':').map_or(host, |(_, port)| port);
                                if !host.is_empty() {
                                    port_range(host)?;
                                }
                                container
                            }
                            None => range,
                        };
                        let (lo, hi) = port_range(range)?;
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
                    self.image.config["config"]["Volumes"][expand(&p.value, env, self.escape)?] =
                        json!({});
                }
                "VOLUME"
            }
            Op::Stopsignal(s) => {
                self.image.config["config"]["StopSignal"] =
                    json!(expand(&s.arguments.value, env, self.escape)?);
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
                        Command::Shell(cmd) => {
                            vec!["CMD-SHELL".into(), shell_command(cmd.value, self.escape)]
                        }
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

type Bases = Arc<Mutex<BTreeMap<(String, String), Arc<Mutex<Option<Image>>>>>>;

struct Builder<'a> {
    files: ContextFiles<'a>,
    executor: Executor,
    bases: Bases,
    jobs: usize,
    transient: bool,
    no_cache: bool,
    options: &'a Build,
    globals: Vars,
    supplied: Vars,
    gzip_level: Option<u8>,
    platform: &'a Platform,
    inputs: &'a crate::sources::Inputs,
    /// Bases that pod mode indexes while they download, in Dockerfile order.
    pod_bases: Vec<(String, String)>,
}

impl Builder<'_> {
    fn branch(&self) -> Self {
        Self {
            executor: Executor::for_build(self.jobs, self.transient),
            files: self.files,
            bases: self.bases.clone(),
            jobs: self.jobs,
            transient: self.transient,
            options: self.options,
            inputs: self.inputs,
            globals: self.globals.clone(),
            supplied: self.supplied.clone(),
            no_cache: self.no_cache,
            gzip_level: self.gzip_level,
            platform: self.platform,
            pod_bases: self.pod_bases.clone(),
        }
    }

    fn base(&self, name: &str, platform: &Platform, runs: bool) -> Result<Image> {
        // Pin mutable tags once per invocation, even with multiple stages
        // or repeated --pull. A Docker socket probe can also be expensive.
        let k = (name.to_owned(), platform.to_string());
        let slot = self.bases.lock().unwrap().entry(k).or_default().clone();
        let mut pinned = slot.lock().unwrap();
        if let Some(image) = pinned.as_ref() {
            return Ok(image.clone());
        }
        let image = if let Some(named) =
            self.inputs
                .named(self.files.store, name, platform, self.options)?
        {
            named
        } else {
            let store = self.files.store;
            registry::base(
                store,
                name,
                platform,
                self.options.pull,
                cli::offline(),
                self.options.docker_source,
                self.prefetch(name, runs, platform),
            )?
        };
        *pinned = Some(image.clone());
        Ok(image)
    }

    /// Stream base layers into worker snapshots while they download. That is
    /// only worth it when a RUN will execute: a lazy push keeps the base remote
    /// whenever a cache record could still satisfy every RUN.
    fn prefetch(&self, name: &str, runs: bool, platform: &Platform) -> Option<Prefetch<'_>> {
        let store = self.files.store;
        if crate::runtime::use_pod() {
            let platform = platform.to_string();
            return self
                .pod_bases
                .iter()
                .position(|(n, p)| n == name && *p == platform)
                .map(|i| Prefetch {
                    executor: &self.executor,
                    first: i == 0,
                });
        }
        (runs
            && crate::runtime::local_oci()
            && platform.os == "linux"
            && (!store.lazy_push || self.no_cache || !store.may_hit()))
        .then_some(Prefetch {
            executor: &self.executor,
            first: false,
        })
    }

    fn build_run(
        &self,
        stage: &Stage,
        r: &parse_dockerfile::RunInstruction<'_>,
        previous: &[OnceLock<Stage>],
        names: &[Option<String>],
        source_text: &str,
    ) -> Result<Run> {
        let env = stage.variables();
        let devices = r
            .options
            .iter()
            .filter(|o| o.name.value == "device")
            .map(|o| {
                o.value
                    .as_ref()
                    .map(|v| v.value.as_ref())
                    .context("missing device selector")
            })
            .collect::<Result<Vec<_>>>()?;
        let resources = crate::resources::Resources::parse(
            self.options,
            flag(&r.options, "security").unwrap_or("sandbox"),
            &devices,
        )?;
        let mut mounts = vec![];
        let mut ssh_index = 0;
        for o in r.options.iter().filter(|o| o.name.value == "mount") {
            let raw = &o
                .value
                .as_ref()
                .context("missing mount specification")?
                .value;
            let mut mount =
                Mount::parse(&expand(raw, &env, stage.escape)?, stage.cwd(), ssh_index)?;
            if mount.kind == Kind::Ssh {
                ssh_index += 1;
            }
            if let Some(from) = &mount.from {
                let (layers, diff_ids) = if let Some(i) = stage_id(names, from) {
                    let img = &previous
                        .get(i)
                        .and_then(OnceLock::get)
                        .context("invalid mount source stage")?
                        .image;
                    (img.layers.clone(), image_diff_ids(img)?)
                } else {
                    let img = self.base(from, self.platform, true)?;
                    let ids = image_diff_ids(&img)?;
                    (img.layers, ids)
                };
                mount.seed = Some(layers);
                mount.seed_diff_ids = Some(diff_ids);
            } else if mount.kind == Kind::Bind || mount.kind == Kind::Cache && mount.source != "/" {
                let source = if mount.source == "/" {
                    "."
                } else {
                    &mount.source
                };
                let spec = Copy {
                    sources: vec![source.into()],
                    dest: "/input".into(),
                    ..Default::default()
                };
                // Temporary bind input is not a Dockerfile output.
                // Even a max cache export must not publish that tree.
                let untracked = self.files.store.untracked();
                let files = ContextFiles {
                    store: &untracked,
                    ..self.files
                };
                let (layer, _) = files.copy(
                    &Image::empty(self.platform),
                    &mut Catalog::default(),
                    &spec,
                    self.no_cache,
                    None,
                )?;
                mount.seed = Some(vec![layer.blob]);
                mount.seed_diff_ids = Some(vec![layer.diff_id]);
                mount.source = "/input".into();
            }
            mounts.push(mount);
        }
        let (argv, script) = run_command(stage, r, source_text)?;
        let run = Run {
            resources,
            inputs: Default::default(),
            mounts,
            log_vertex: None,
            argv,
            script,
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
            env,
            proxy_env: Default::default(),
        };
        run.validate(&stage.image, self.options)?;
        Ok(run)
    }

    fn runs(
        &self,
        stage: &mut Stage,
        ops: &[Op<'_>],
        previous: &[OnceLock<Stage>],
        names: &[Option<String>],
        source_text: &str,
        retain: bool,
    ) -> Result<()> {
        let mut runs = Vec::with_capacity(ops.len());
        let mut cache_keys = Vec::with_capacity(ops.len());
        for op in ops {
            let Op::Run(r) = op else { unreachable!() };
            let mut run = self.build_run(stage, r, previous, names, source_text)?;
            let id = if ops.len() == 1 {
                Some(run.cache_key(&stage.image)?)
            } else {
                None
            };
            run.prepare(self.options)?;
            cache_keys.push(id);
            runs.push(run);
        }
        let store = self.files.store;
        let event = (self.options.progress == "rawjson").then(|| {
            debug_assert_eq!(runs.len(), 1);
            let id = cache_keys[0].as_ref().unwrap();
            let vertex = format!("sha256:{id}");
            runs[0].log_vertex = Some(vertex.clone());
            let name = format!("RUN {}", runs[0].argv.join(" "));
            let started = jiff::Timestamp::now().to_string();
            if !self.options.quiet {
                crate::cli::vertex(&vertex, &name, &started, false, None);
            }
            (vertex, name, started)
        });
        let cached = if self.no_cache || runs.len() > 1 {
            None
        } else {
            debug_assert_eq!(runs.len(), 1);
            store.cached_step(cache_keys[0].as_ref().unwrap())?
        };
        let completed = |image: &mut Image, run: &Run, layer: Layer, hit: bool| -> Result<()> {
            let history = format!("RUN {}", run.argv.join(" "));
            let history = history.trim_end();
            image.append(&layer);
            image.history(history, false)?;
            if self.options.progress != "rawjson" {
                self.options.log(format_args!(
                    "[flashbake] {} {history}",
                    if hit { "CACHED" } else { "BUILT" }
                ));
            }
            Ok(())
        };
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "aarch64", target_arch = "x86_64")
        ))]
        if crate::runtime::use_pod() && runs.len() > 1 {
            crate::runtime::pod::batch(
                store,
                &mut stage.image,
                &runs,
                self.no_cache,
                |image, run, layer, hit| {
                    if !hit {
                        store.remember(&run.cache_key(image)?, &layer)?;
                    }
                    completed(image, run, layer, hit)
                },
            )?;
            stage.has_native_layer = true;
            return Ok(());
        }
        let outcome = if let Some(hit) = cached {
            completed(&mut stage.image, &runs[0], hit, true).map(|()| true)
        } else {
            self.executor
                .launch(
                    store,
                    &mut stage.image,
                    &runs,
                    stage.base_layers,
                    retain,
                    |image, run, layer| {
                        let id = run.cache_key(image)?;
                        store.remember(&id, &layer)?;
                        completed(image, run, layer, false)
                    },
                )
                .map(|()| false)
        };
        if let Some((vertex, name, started)) = event
            && !self.options.quiet
        {
            let action = match &outcome {
                Ok(true) => "CACHED",
                Ok(false) => "BUILT",
                Err(_) => "ERROR",
            };
            let error = outcome.as_ref().err().map(|e| format!("{e:#}"));
            crate::cli::vertex(
                &vertex,
                &format!("[flashbake] {action} {name}"),
                &started,
                true,
                error.as_deref(),
            );
        }
        outcome?;
        stage.has_native_layer = true;
        Ok(())
    }
    fn instruction(
        &self,
        stage: &mut Stage,
        catalog: &mut Catalog,
        op: &Op<'_>,
        previous: &[OnceLock<Stage>],
        names: &[Option<String>],
        source_text: &str,
    ) -> Result<()> {
        let env = stage.variables();
        let mut result = None;
        let mut text = String::new();
        let kind = match op {
            Op::Arg(a) => {
                let defined = declare(
                    &a.arguments.value,
                    &mut stage.args,
                    &self.supplied,
                    &env,
                    &self.globals,
                    stage.escape,
                )?;
                stage.arg_env.extend(defined);
                "ARG"
            }
            Op::Onbuild(o) => {
                text = trigger(source_text, o, stage.escape)?;
                let list = &mut stage.image.config["config"]["OnBuild"];
                if list.is_null() {
                    *list = json!([]);
                }
                list.as_array_mut()
                    .context("invalid OnBuild")?
                    .push(json!(text));
                "ONBUILD"
            }
            Op::Workdir(w) => {
                let dir = stage.absolute(&expand(&w.arguments.value, &env, stage.escape)?)?;
                catalog.update(self.files.store, &stage.image)?;
                let dest = catalog.destination(&dir)?;
                if !catalog.is_dir(&dest) {
                    let user = if stage.image.windows() {
                        ""
                    } else {
                        stage.user()
                    };
                    let (u, mut g, _) = catalog.owner(user, false)?;
                    let mut missing = Vec::new();
                    let mut existing = None;
                    for p in dest.ancestors() {
                        if catalog.is_dir(p) {
                            existing = Some(p);
                            break;
                        }
                        ensure!(!catalog.exists(p), "WORKDIR over an existing file");
                        missing.push(p.to_owned());
                    }
                    let mut dirs = Vec::new();
                    let mut mode = 0o755;
                    for p in existing.into_iter().flat_map(std::path::Path::ancestors) {
                        if p.as_os_str().is_empty() {
                            break;
                        }
                        let parent_mode = catalog.mode_time(p).map(|(m, _)| m);
                        if Some(p) == existing && parent_mode.is_some_and(|m| m & 0o2000 != 0) {
                            // Like mkdir, new directories inherit the setgid
                            // bit of their parent. BuildKit chowns them only
                            // for a USER, so otherwise they keep its group.
                            mode = 0o2755;
                            if user.is_empty() {
                                g = catalog.ids(p).context("missing parent owner")?.1;
                            }
                        }
                        dirs.extend(crate::context::existing_parent(catalog, p)?);
                    }
                    dirs.reverse();
                    dirs.extend(
                        missing
                            .into_iter()
                            .rev()
                            .map(|p| Item::dir_with_mode(p, u, g, mode)),
                    );
                    result = Some(self.files.layer(
                        dirs,
                        self.gzip_level,
                        self.no_cache,
                        stage.image.windows(),
                    )?);
                }
                let dir = if stage.image.windows() {
                    crate::winlayers::working_dir(&dir)
                } else {
                    dir
                };
                stage.image.config["config"]["WorkingDir"] = json!(dir);
                text = dir;
                "WORKDIR"
            }
            Op::Copy(_) | Op::Add(_) => {
                let (is_add, src, dest, options) = match op {
                    Op::Copy(c) => (false, c.src.as_slice(), &c.dest.value, &c.options),
                    Op::Add(c) => (true, c.src.as_slice(), &c.dest.value, &c.options),
                    _ => unreachable!(),
                };
                let dest = expand(dest, &env, stage.escape)?;
                ensure!(!dest.is_empty(), "empty COPY destination");
                let dest = if stage.image.windows() {
                    crate::winlayers::path(&dest)?
                } else {
                    dest
                };
                let mut destpath = stage.absolute(&dest)?;
                if (dest.ends_with('/') || dest == "." || dest.ends_with("/."))
                    && !destpath.ends_with('/')
                {
                    destpath.push('/');
                }
                let mut spec = Copy {
                    dest: destpath,
                    ..Default::default()
                };
                let mut add = crate::add::Add {
                    remote: is_add,
                    ..Default::default()
                };
                spec.sources = add.sources(src, source_text, &env, stage.escape)?;
                for opt in options {
                    let value = opt
                        .value
                        .as_ref()
                        .map(|s| s.value.as_ref())
                        .unwrap_or("true");
                    match opt.name.value.as_ref() {
                        "keep-git-dir" if is_add => add.keep_git = value.parse()?,
                        "checksum" if is_add => {
                            add.checksum = Some(expand(value, &env, stage.escape)?)
                        }
                        "unpack" if is_add => add.unpack = Some(value.parse()?),
                        "parents" => spec.parents = value.parse()?,
                        "exclude" => spec.exclude.push(expand(value, &env, stage.escape)?),
                        "link" => spec.link = value.parse()?,
                        "from" => spec.from = Some(value.to_owned()),
                        "chown" => spec.owner = Some(expand(value, &env, stage.escape)?),
                        "chmod" => {
                            spec.mode = Some(crate::permissions::Mode::parse(&expand(
                                value,
                                &env,
                                stage.escape,
                            )?)?);
                        }
                        f => bail!("unsupported COPY option {f}"),
                    }
                }
                text = format!(
                    "{} {}",
                    spec.sources
                        .iter()
                        .map(|s| crate::sources::display_source(s))
                        .collect::<Vec<_>>()
                        .join(" "),
                    dest
                );
                result = Some(if let Some(source) = &spec.from {
                    ensure!(
                        add.inline.is_empty(),
                        "--from cannot be combined with inline sources"
                    );
                    let external;
                    let (source_image, has_native_layer) =
                        if let Some(index) = stage_id(names, source) {
                            let src = previous
                                .get(index)
                                .and_then(OnceLock::get)
                                .context("invalid source stage")?;
                            (&src.image, src.has_native_layer)
                        } else {
                            external = self.base(source, self.platform, true)?;
                            (&external, false)
                        };
                    if source_image.windows() {
                        for path in &mut spec.sources {
                            *path = crate::winlayers::path(path)?;
                        }
                    }
                    let store = self.files.store;
                    // Key by uncompressed diff_ids so recompressing an
                    // intermediate stage layer on remote cache export does not
                    // invalidate COPY --from on cache import.
                    let id = key((
                        "stage-copy-v8",
                        source_image.windows(),
                        stage.image.windows(),
                        &source_image.config["rootfs"]["diff_ids"],
                        &stage.image.config["rootfs"]["diff_ids"],
                        &spec,
                        self.gzip_level,
                    ))?;
                    if !self.no_cache
                        && let Some(layer) = store.cached_step(&id)?
                    {
                        (layer, true)
                    } else if has_native_layer
                        && !stage.image.windows()
                        && !source_image.windows()
                        && let Some(top) = source_image.layers.last()
                        && let Some(layer) =
                            spec.stream_file(store, top, &stage.image, catalog, self.gzip_level)?
                    {
                        store.remember(&id, &layer)?;
                        (layer, false)
                    } else {
                        let dir = stage_files(store, source_image, &spec.sources)?;
                        let source_catalog = Catalog::load(store, source_image)?;
                        let files = ContextFiles {
                            root: dir.path(),
                            source_catalog: Some(&source_catalog),
                            ignore: &Ignore::default(),
                            store,
                        };
                        let copied = files.copy(
                            &stage.image,
                            catalog,
                            &spec,
                            self.no_cache,
                            self.gzip_level,
                        )?;
                        store.remember(&id, &copied.0)?;
                        copied
                    }
                } else if is_add || !add.inline.is_empty() {
                    add.apply(
                        &self.files,
                        &stage.image,
                        catalog,
                        &spec,
                        self.no_cache,
                        self.gzip_level,
                    )?
                } else {
                    self.files
                        .copy(&stage.image, catalog, &spec, self.no_cache, self.gzip_level)?
                });
                if is_add { "ADD" } else { "COPY" }
            }
            Op::Run(_) => {
                self.runs(
                    stage,
                    std::slice::from_ref(op),
                    previous,
                    names,
                    source_text,
                    false,
                )?;
                return Ok(());
            }
            op => stage.metadata(op, &env)?,
        };
        let history = format!("{kind} {text}").trim_end().to_owned();
        if let Some((layer, hit)) = &result {
            stage.image.append(layer);
            stage.has_native_layer = true;
            if kind != "RUN" || self.options.progress != "rawjson" {
                self.options.log(format_args!(
                    "[flashbake] {} {history}",
                    if *hit { "CACHED" } else { "BUILT" }
                ));
            }
        } else {
            self.options.log(format_args!("[flashbake] {history}"));
        }
        stage.image.history(&history, result.is_none())
    }
}

// The parser keeps the original shell span, including Dockerfile comments.
// Join physical lines before handing the command to the shell. Heredoc bodies
// are supplied separately and must retain their comments and newlines.
fn shell_command(raw: &str, escape: char) -> String {
    let mut command = String::with_capacity(raw.len());
    for (i, line) in raw.split_inclusive('\n').enumerate() {
        if i > 0 && (line.trim().is_empty() || line.trim_start().starts_with('#')) {
            continue;
        }
        let part = line
            .strip_suffix('\n')
            .and_then(|s| s.trim_end_matches([' ', '\t', '\r']).strip_suffix(escape))
            .unwrap_or(line);
        command.push_str(part);
    }
    command
}

fn run_command(
    stage: &Stage,
    r: &parse_dockerfile::RunInstruction<'_>,
    source: &str,
) -> Result<(Vec<String>, Option<String>)> {
    let mut args = stage.command(&r.arguments)?;
    ensure!(
        args.first().is_some_and(|s| !s.is_empty()),
        "empty RUN command"
    );
    let Some(doc) = r.here_docs.first() else {
        return Ok((args, None));
    };
    ensure!(r.here_docs.len() == 1, "unsupported RUN heredoc count");
    let script = doc.value.replace("\r\n", "\n");
    let command = args.last_mut().context("missing RUN shell")?;
    if command.trim().is_empty() {
        if let Some(first) = script.strip_prefix("#!").and_then(|s| s.lines().next()) {
            // The Linux script loader passes the rest of the shebang as
            // one optional argument. Interpreters such as awk -f need a
            // file, and do not generally implement a shell-style -c.
            let (program, flags) = first
                .trim()
                .split_once(char::is_whitespace)
                .unwrap_or((first.trim(), ""));
            ensure!(
                program.starts_with('/'),
                "heredoc interpreter must be absolute"
            );
            let mut interpreter = vec![program.to_owned()];
            if !flags.trim().is_empty() {
                interpreter.push(flags.trim().to_owned());
            }
            interpreter.push(crate::runtime::SCRIPT.to_owned());
            return Ok((interpreter, Some(script)));
        }
        *command = script;
    } else {
        let marker = source[doc.span.end..]
            .lines()
            .next()
            .context("missing heredoc delimiter")?
            .trim_start_matches('\t');
        ensure!(
            marker
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c)),
            "invalid heredoc delimiter"
        );
        let delimiter = if doc.expand {
            marker.to_owned()
        } else {
            format!("'{marker}'")
        };
        *command = format!("{} <<{delimiter}\n{script}{marker}", command.trim());
    }
    Ok((args, None))
}

fn trigger(
    text: &str,
    onbuild: &parse_dockerfile::OnbuildInstruction<'_>,
    escape: char,
) -> Result<String> {
    let op = onbuild.instruction.as_ref();
    ensure!(
        !matches!(op, Op::From(_) | Op::Maintainer(_) | Op::Onbuild(_)),
        "invalid ONBUILD trigger"
    );
    let last_heredoc = match op {
        Op::Copy(c) => c.src.last().and_then(|s| match s {
            parse_dockerfile::Source::HereDoc(d) => Some(d.span.end),
            _ => None,
        }),
        Op::Add(c) => c.src.last().and_then(|s| match s {
            parse_dockerfile::Source::HereDoc(d) => Some(d.span.end),
            _ => None,
        }),
        Op::Run(r) => r.here_docs.last().map(|d| d.span.end),
        _ => None,
    };
    let start = onbuild.onbuild.span.end;
    let mut end = last_heredoc.unwrap_or(start);
    for line in text[end..].split_inclusive('\n') {
        end += line.len();
        if !line.trim_end().ends_with(escape) {
            break;
        }
    }
    let raw = text[start..end].trim();
    Ok(raw
        .replace(&format!("{escape}\r\n"), "")
        .replace(&format!("{escape}\n"), ""))
}

// Parse an inherited instruction in isolation. Never let a malformed config
// introduce an additional instruction or a new FROM into the child build.
fn parse_trigger(raw: &str) -> Result<Dockerfile<'_>> {
    let file = parse_dockerfile::parse(raw).map_err(|_| RequiresBuildkit("inherited ONBUILD"))?;
    ensure!(
        file.instructions.len() == 2
            && !matches!(
                &file.instructions[1],
                Op::From(_) | Op::Maintainer(_) | Op::Onbuild(_)
            ),
        "invalid inherited ONBUILD"
    );
    Ok(file)
}

fn image_diff_ids(image: &Image) -> Result<Vec<String>> {
    image.config["rootfs"]["diff_ids"]
        .as_array()
        .context("missing rootfs diff_ids")?
        .iter()
        .map(|v| Ok(v.as_str().context("invalid diff_id")?.to_owned()))
        .collect()
}

pub(crate) fn dependencies<'a>(op: &'a Op<'_>) -> Vec<&'a str> {
    match op {
        Op::Copy(c) => flag(&c.options, "from").into_iter().collect(),
        Op::Run(r) => r
            .options
            .iter()
            .filter(|f| f.name.value == "mount")
            .filter_map(|f| f.value.as_ref())
            .filter_map(|v| v.value.split(',').find_map(|s| s.strip_prefix("from=")))
            .collect(),
        _ => vec![],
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
    files: ContextFiles<'_>,
    opts: &Build,
    dockerfile: &Dockerfile<'_>,
    inputs: &crate::sources::Inputs,
    platforms: &[Platform],
    text: &str,
) -> Result<Vec<Image>> {
    // Finish engine selection for *every* platform before any RUN. A later
    // platform can need a different worker or supply an inherited trigger.
    let plans = platforms
        .iter()
        .map(|platform| plan(files, opts, dockerfile, inputs, platform, text))
        .collect::<Result<Vec<_>>>()?;
    if plans.len() <= 1 {
        return plans.into_iter().map(|solve| solve()).collect();
    }
    let mut jobs: Vec<_> = plans.into_iter().map(|solve| (Some(solve), None)).collect();
    let limit = crate::parallel::cores().min(4);
    crate::parallel::try_for_each(jobs.iter_mut(), limit, |(solve, out)| {
        *out = Some(solve.take().unwrap()()?);
        Ok(())
    })?;
    jobs.into_iter()
        .map(|(_, out)| out.context("missing platform build result"))
        .collect()
}

fn plan<'a, 'src: 'a>(
    files: ContextFiles<'a>,
    opts: &'a Build,
    dockerfile: &'a Dockerfile<'src>,
    inputs: &'a crate::sources::Inputs,
    platform: &'a Platform,
    text: &'a str,
) -> Result<impl FnOnce() -> Result<Image> + Send + 'a> {
    let store = files.store;
    let escape = dockerfile
        .parser_directives
        .escape
        .as_ref()
        .map_or('\\', |d| d.value.value);
    let supplied = opts.args();
    let jobs = std::env::var("FLASHBAKE_JOBS")
        .ok()
        .map(|n| n.parse::<usize>())
        .transpose()?
        .unwrap_or_else(|| crate::parallel::cores().min(4));
    ensure!(jobs > 0, "FLASHBAKE_JOBS must be positive");
    let transient =
        opts.docker_source || std::env::var("FLASHBAKE_SNAPSHOTTER").as_deref() == Ok("tmpfs");
    let mut executor = Executor::for_build(1, transient);
    let host = if dockerfile
        .instructions
        .iter()
        .any(|op| matches!(op, Op::Run(_)))
    {
        executor.platform()?
    } else {
        Platform::host()?
    };
    let mut globals = Platform::arguments(&host, platform);
    for a in dockerfile.global_args() {
        let prev = globals.clone();
        declare(
            &a.arguments.value,
            &mut globals,
            &supplied,
            &prev,
            &Vars::new(),
            escape,
        )?;
    }
    ensure!(
        platform.os != "windows" || (!opts.single_snapshot && opts.ignore_path.is_empty()),
        "native snapshot options require Linux images"
    );
    let export_level = opts.exports()?[0].gzip_level;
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
        .map(|s| expand(&s.from.image.value, &globals, escape))
        .collect::<Result<_>>()?;
    let mut used = BTreeSet::from([target]);
    let mut exported = vec![false; stages.len()];
    let mut runs = vec![false; stages.len()];
    let mut child_runs = vec![false; stages.len()];
    let mut deps = vec![BTreeSet::new(); stages.len()];
    // At most one base is prepared for the pod root. It ends with this solve,
    // or here if the plan is rejected.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    let preparation = {
        struct Preparation;
        impl Drop for Preparation {
            fn drop(&mut self) {
                crate::rootfs::pod::finish();
            }
        }
        Preparation
    };
    let mut initial = vec![None; stages.len()];
    let mut triggers = vec![Vec::<String>::new(); stages.len()];
    let mut uncached = vec![opts.no_cache; stages.len()];
    for filter in &opts.no_cache_filter {
        let id = stage_id(&names, filter)
            .filter(|i| *i < stages.len())
            .with_context(|| format!("unknown --no-cache-filter stage {filter}"))?;
        uncached[id] = true;
    }
    exported[target] = true;
    // Static pass first so we can size per-worker tmpfs budgets to actual DAG
    // width and pull distinct external bases in parallel when snapshots live
    // on shared disk. Any extra stage from an inherited ONBUILD is handled below.
    let mut static_used = BTreeSet::from([target]);
    let mut static_runs = vec![false; stages.len()];
    let mut static_deps = vec![BTreeSet::new(); stages.len()];
    for i in (0..=target).rev() {
        if !static_used.contains(&i) {
            continue;
        }
        static_runs[i] |= stages[i]
            .instructions
            .iter()
            .any(|op| matches!(op, Op::Run(_)));
        if let Some(j) = stage_id(&names[..i], &bases[i]) {
            ensure!(j < i, "circular FROM");
            static_runs[j] |= static_runs[i];
            static_deps[i].insert(j);
            static_used.insert(j);
        }
        for op in stages[i].instructions {
            for source in dependencies(op) {
                if let Some(j) = stage_id(&names, source) {
                    ensure!(
                        j < i,
                        "invalid or circular stage dependency --from={source}"
                    );
                    static_deps[i].insert(j);
                    static_used.insert(j);
                }
            }
        }
    }
    let mut depth = vec![0usize; stages.len()];
    let mut wave_width = vec![0usize; stages.len()];
    for &i in &static_used {
        depth[i] = static_deps[i]
            .iter()
            .map(|&j| depth[j] + 1)
            .max()
            .unwrap_or(0);
        wave_width[depth[i]] += 1;
    }
    let width = wave_width.into_iter().max().unwrap_or(1);
    let worker_count = if width > 1 { width.min(jobs) } else { 1 };
    executor.configure(worker_count, transient);
    // The first RUN stage normally takes the pod root first. Files prepared
    // for a later stage would not survive the commands of an earlier one.
    let mut pod_bases = Vec::new();
    if crate::runtime::use_pod() {
        for &i in &static_used {
            if static_runs[i]
                && stage_id(&names[..i], &bases[i]).is_none()
                && (uncached[i] || !store.may_hit())
            {
                let a = flag(&stages[i].from.options, "platform")
                    .map(|p| expand(p, &globals, escape)?.parse::<Platform>())
                    .transpose()?;
                let a = a.as_ref().unwrap_or(platform);
                pod_bases.push((bases[i].clone(), a.to_string()));
            }
        }
    }
    let b = Builder {
        executor,
        pod_bases,
        bases: Arc::default(),
        jobs: worker_count,
        transient,
        no_cache: opts.no_cache,
        files,
        options: opts,
        inputs,
        globals,
        supplied,
        gzip_level: export_level,
        platform,
    };
    if !transient && !opts.docker_source {
        let mut prefetch_keys = BTreeMap::<(String, String), (Platform, bool)>::new();
        for &i in &static_used {
            if stage_id(&names[..i], &bases[i]).is_some() {
                continue;
            }
            let from_platform = flag(&stages[i].from.options, "platform")
                .map(|p| expand(p, &b.globals, escape)?.parse::<Platform>())
                .transpose()?;
            let a = from_platform.unwrap_or_else(|| platform.clone());
            if static_runs[i] {
                require_worker(&a.os)?;
            }
            let wants = static_runs[i];
            let key = (bases[i].clone(), a.to_string());
            prefetch_keys
                .entry(key)
                .and_modify(|(_, p)| *p |= wants)
                .or_insert((a, wants));
        }
        if prefetch_keys.len() > 1 {
            let distinct: Vec<_> = prefetch_keys
                .into_iter()
                .map(|((name, _), (a, wants))| (b.branch(), name, a, wants))
                .collect();
            crate::parallel::try_for_each(
                distinct.into_iter(),
                jobs.min(4),
                |(worker, name, a, wants)| {
                    worker.base(&name, &a, wants)?;
                    Ok(())
                },
            )?;
        }
    }
    // All references point backwards. Discover inherited triggers and their
    // extra dependencies while walking reachable stages in reverse order.
    // Finish this pass before executing any RUN.
    for i in (0..=target).rev() {
        if !used.contains(&i) {
            continue;
        }
        let definition = &stages[i];
        let base = &bases[i];
        let parent = stage_id(&names[..i], base);
        runs[i] |= definition
            .instructions
            .iter()
            .any(|op| matches!(op, Op::Run(_)));
        if let Some(j) = parent {
            ensure!(j < i, "circular FROM");
            deps[i].insert(j);
            for op in stages[j].instructions {
                if let Op::Onbuild(o) = op {
                    triggers[i].push(format!("FROM scratch\n{}\n", trigger(text, o, escape)?));
                }
            }
        } else {
            let from_platform = flag(&definition.from.options, "platform")
                .map(|p| expand(p, &b.globals, escape)?.parse::<Platform>())
                .transpose()?;
            let a = from_platform.as_ref().unwrap_or(platform);
            if runs[i] {
                require_worker(&a.os)?;
            }
            #[cfg(target_os = "linux")]
            if runs[i] && uncached[i] {
                b.executor.prestart(store)?;
            }
            let mut stage = Stage::new(b.base(base, a, runs[i])?)?;
            store.steps.base(&stage.image.layers);
            let inherited = &stage.image.config["config"]["OnBuild"];
            if !inherited.is_null() {
                for raw in inherited.as_array().context("invalid base OnBuild")? {
                    triggers[i].push(format!(
                        "FROM scratch\n{}\n",
                        raw.as_str().context("invalid ONBUILD trigger")?
                    ));
                }
            }
            if opts.docker_source || transient {
                stage.base_layers = 0;
            }
            initial[i] = Some(stage);
        }
        let mut discover = |op: &Op<'_>| -> Result<()> {
            for source in dependencies(op) {
                if let Some(j) = stage_id(&names, source) {
                    ensure!(
                        j < i,
                        "invalid or circular stage dependency --from={source}"
                    );
                    deps[i].insert(j);
                }
            }
            Ok(())
        };
        for raw in &triggers[i] {
            let file = parse_trigger(raw)?;
            ensure!(
                compatibility(&file, opts).is_none(),
                RequiresBuildkit("inherited ONBUILD")
            );
            runs[i] |= matches!(&file.instructions[1], Op::Run(_));
            discover(&file.instructions[1])?;
        }
        for op in definition.instructions {
            discover(op)?;
        }
        if let Some(j) = parent {
            runs[j] |= runs[i];
            child_runs[j] |= runs[i];
            exported[j] |= exported[i];
        } else if runs[i] {
            let stage = initial[i].as_ref().context("missing base")?;
            require_worker(stage.image.config["os"].as_str().context("missing OS")?)?;
        }
        used.extend(&deps[i]);
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    let mut first = true;
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    for (i, stage) in initial.iter().enumerate() {
        // Otherwise the first RUN miss starts it.
        if let Some(stage) = stage
            && runs[i]
            && (uncached[i] || !store.may_hit())
        {
            crate::rootfs::pod::defer(store, &stage.image, first);
            first = false;
        }
    }
    let last_run: Vec<usize> = stages
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if child_runs[i] {
                usize::MAX
            } else {
                s.instructions
                    .iter()
                    .rposition(|op| matches!(op, Op::Run(_)))
                    .unwrap_or(0)
            }
        })
        .collect();
    Ok(move || {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        let _preparation = preparation;
        // Keep a stage on the pod root through its last RUN. Other workers
        // can still resolve inputs and perform COPY before and after that span.
        let pod_turn = std::sync::Mutex::new(());
        let solve = |b: &mut Builder<'_>, i: usize, results: &[OnceLock<Stage>]| -> Result<Stage> {
            b.gzip_level = if exported[i] { export_level } else { None };
            b.no_cache = uncached[i];
            let definition = &stages[i];
            let base = &bases[i];
            opts.log(format_args!("[flashbake] stage {i} FROM {base}"));
            let mut stage = if let Some(j) = stage_id(&names[..i], base) {
                results[j].get().cloned().context("missing parent stage")?
            } else {
                initial[i].clone().context("missing resolved base")?
            };
            stage.cmd_set = false;
            // A child stage keeps the parent ARG values, but BuildKit applies
            // the image Env again on top of them.
            stage.arg_env.clear();
            stage.escape = escape;
            stage.image.config["config"]
                .as_object_mut()
                .context("invalid image config")?
                .remove("OnBuild");
            #[cfg(target_os = "linux")]
            if runs[i] && uncached[i] {
                b.executor.prestart(store)?;
            }
            #[cfg(target_os = "linux")]
            if let Some(first_run) = definition
                .instructions
                .iter()
                .position(|op| matches!(op, Op::Run(_)))
                && definition.instructions[..first_run]
                    .iter()
                    .any(|op| match op {
                        Op::Workdir(_) | Op::Add(_) => true,
                        Op::Copy(c) => flag(&c.options, "link") != Some("true"),
                        _ => false,
                    })
            {
                b.executor.prepare(store, &stage.image, stage.base_layers)?;
            }
            let mut turn = None;
            let pod = crate::runtime::use_pod();
            let mut catalog = Catalog::default();
            for raw in &triggers[i] {
                let file = parse_trigger(raw)?;
                if pod && turn.is_none() && matches!(file.instructions[1], Op::Run(_)) {
                    turn = Some(
                        pod_turn
                            .lock()
                            .map_err(|_| anyhow::anyhow!("pod stage failed"))?,
                    );
                }
                b.instruction(
                    &mut stage,
                    &mut catalog,
                    &file.instructions[1],
                    &results[..i],
                    &names,
                    raw,
                )
                .with_context(|| format!("stage {i}, inherited ONBUILD"))?;
            }
            let ops = definition.instructions;
            let last_command = if pod {
                ops.iter().rposition(|op| matches!(op, Op::Run(_)))
            } else {
                None
            };
            if last_command.is_none() {
                turn.take();
            }
            let mut n = 0;
            while n < ops.len() {
                let start = n;
                n += 1;
                if matches!(ops[start], Op::Run(_)) {
                    if pod && turn.is_none() {
                        turn = Some(
                            pod_turn
                                .lock()
                                .map_err(|_| anyhow::anyhow!("pod stage failed"))?,
                        );
                    }
                    if (b.no_cache || pod)
                        && opts.progress != "rawjson"
                        && !crate::runtime::remote::enabled()
                    {
                        // Each command carries a copy of the environment. Bound
                        // the control message even for very long Dockerfiles.
                        while n - start < 16 && matches!(ops.get(n), Some(Op::Run(_))) {
                            n += 1;
                        }
                    }
                    b.runs(
                        &mut stage,
                        &ops[start..n],
                        &results[..i],
                        &names,
                        text,
                        n - 1 < last_run[i],
                    )
                } else {
                    b.instruction(
                        &mut stage,
                        &mut catalog,
                        &ops[start],
                        &results[..i],
                        &names,
                        text,
                    )
                }
                .with_context(|| format!("stage {i}, instruction {}", start + 1))?;
                if last_command == Some(n - 1) {
                    turn.take();
                }
            }
            Ok(stage)
        };
        // Ready stages share immutable results and pinned bases. Each concurrent
        // branch has a separate OCI worker and writable root filesystem.
        let pinned = b.bases.clone();
        let mut results = schedule(b, used, &deps, jobs, solve)?;
        let mut image = results[target]
            .take()
            .context("target was not built")?
            .image;
        if opts.single_snapshot || !opts.ignore_path.is_empty() {
            crate::rootfs::snapshots::project(
                store,
                &mut image,
                opts.single_snapshot,
                &opts.ignore_path,
                export_level,
            )?;
        }
        if crate::attest::Options::parse(opts)?.provenance.is_some() {
            image.evidence.recipe = crate::store::hash(text);
            image.evidence.build_platform = Some(host);
            for ((name, platform), slot) in pinned.lock().unwrap().iter() {
                if name == "scratch" {
                    continue;
                }
                let Some(source) = slot.lock().unwrap().clone() else {
                    continue;
                };
                let digest = if let Some(digest) = &source.evidence.source {
                    digest.clone()
                } else {
                    source.commit(store)?.manifest.digest
                };
                image.evidence.materials.insert(
                    format!("urn:flashbake:source:{name}?platform={platform}"),
                    digest,
                );
            }
        }
        for label in &opts.labels {
            let (k, v) = label.split_once('=').unwrap_or((label, ""));
            image.config["config"]["Labels"][k] = json!(v);
        }
        Ok(image)
    })
}

fn require_worker(os: &str) -> Result<()> {
    if cfg!(target_os = "linux") {
        crate::runtime::require_runtime()?;
    }
    ensure!(os == "linux", RequiresBuildkit("Windows RUN"));
    ensure!(
        cfg!(target_os = "linux") || crate::runtime::remote::enabled(),
        RequiresBuildkit("RUN outside Linux without FLASHBAKE_WORKER")
    );
    Ok(())
}

/// Release each successor as soon as its last dependency is published.
/// A worker may be reused across stages, but never by two stages at once.
fn schedule<'a>(
    builder: Builder<'a>,
    used: BTreeSet<usize>,
    deps: &[BTreeSet<usize>],
    jobs: usize,
    solve: impl Fn(&mut Builder<'a>, usize, &[OnceLock<Stage>]) -> Result<Stage> + Sync,
) -> Result<Vec<OnceLock<Stage>>> {
    use std::sync::mpsc;
    // Wake the scheduler even if a worker panics. The join then reports the
    // error instead of leaving other stages blocked on a missing dependency.
    struct Finished<'a>(usize, &'a mpsc::Sender<usize>);
    impl Drop for Finished<'_> {
        fn drop(&mut self) {
            let _ = self.1.send(self.0);
        }
    }

    let results = vec![OnceLock::new(); deps.len()];
    let mut successors = vec![Vec::new(); deps.len()];
    let mut waiting = deps.iter().map(BTreeSet::len).collect::<Vec<_>>();
    let mut ready = BTreeSet::new();
    for &i in &used {
        if waiting[i] == 0 {
            ready.insert(i);
        }
        for &parent in &deps[i] {
            successors[parent].push(i);
        }
    }
    let mut idle = vec![builder];
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| -> Result<()> {
        let mut running = BTreeMap::new();
        let (tx, solve, prior) = (&tx, &solve, &results[..]);
        for _ in 0..used.len() {
            let (i, stage) = if running.is_empty() && (ready.len() == 1 || jobs == 1) {
                // Keep linear Dockerfiles on the caller's thread.
                let i = ready.pop_first().context("circular stage dependency")?;
                (i, solve(idle.last_mut().unwrap(), i, prior)?)
            } else {
                while running.len() < jobs && !ready.is_empty() {
                    let i = ready.pop_first().unwrap();
                    if idle.len() == 1 && running.len() + 1 < jobs {
                        idle.push(idle[0].branch());
                    }
                    let mut worker = idle.pop().unwrap();
                    running.insert(
                        i,
                        scope.spawn(move || {
                            let _finished = Finished(i, tx);
                            let result = solve(&mut worker, i, prior);
                            (worker, result)
                        }),
                    );
                }
                ensure!(!running.is_empty(), "circular stage dependency");
                let i = rx.recv()?;
                let (worker, stage) = running
                    .remove(&i)
                    .unwrap()
                    .join()
                    .map_err(|_| anyhow::anyhow!("stage {i} worker exited"))?;
                idle.push(worker);
                (i, stage?)
            };
            ensure!(results[i].set(stage).is_ok(), "stage {i} already built");
            for &next in &successors[i] {
                waiting[next] -= 1;
                if waiting[next] == 0 {
                    ready.insert(next);
                }
            }
        }
        Ok(())
    })?;
    Ok(results)
}

/// Parse `port` or `low-high`. `u16::from_str` also accepts a leading `+`.
fn port_range(range: &str) -> Result<(u16, u16)> {
    let (lo, hi) = range.split_once('-').unwrap_or((range, range));
    ensure!(
        !lo.starts_with('+') && !hi.starts_with('+'),
        "invalid port {range}"
    );
    let (lo, hi) = (lo.parse::<u16>()?, hi.parse::<u16>()?);
    ensure!(lo <= hi, "invalid port range");
    Ok((lo, hi))
}

#[cfg(test)]
mod frontend_tests;
