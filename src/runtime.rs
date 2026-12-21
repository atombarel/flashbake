//! Native RUN selection and execution.
#[cfg(target_os = "linux")]
mod devices;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(crate) mod pod;
pub mod remote;
#[cfg(test)]
mod run_tests;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(crate) mod snapshot;
pub(crate) mod transfer;
use crate::store::{Image, Layer, Store, key};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SCRIPT: &str = "/dev/.flashbake-script";

pub fn use_pod() -> bool {
    std::env::var("FLASHBAKE_RUNTIME").as_deref() == Ok("pod") || selected() == Some("pod")
}

fn selected() -> Option<&'static str> {
    SELECTED.get().copied()
}
static SELECTED: std::sync::OnceLock<&str> = std::sync::OnceLock::new();

pub fn select() -> Result<()> {
    let requested = std::env::var("FLASHBAKE_RUNTIME").unwrap_or_else(|_| "auto".into());
    let name = if remote::enabled() {
        "remote"
    } else if requested == "crun" {
        "crun"
    } else {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            if requested == "auto"
                && std::process::Command::new("unshare")
                    .args(["--user", "--mount", "true"])
                    .output()
                    .is_ok_and(|o| o.status.success())
            {
                "crun"
            } else {
                match pod::guard() {
                    Ok(_) => "pod",
                    Err(e) if requested == "pod" => return Err(e),
                    Err(_) => "unavailable",
                }
            }
        }
        #[cfg(not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        {
            ensure!(requested != "pod", "pod requires Linux amd64 or arm64");
            if cfg!(target_os = "linux") {
                "crun"
            } else {
                "unavailable"
            }
        }
    };
    let _ = SELECTED.set(name);
    if name != "unavailable" {
        crate::cli::status(format_args!("[flashbake] runtime: {name}"));
    }
    Ok(())
}

pub fn require_runtime() -> Result<()> {
    ensure!(
        selected() != Some("unavailable"),
        "no eligible RUN runtime. Enable hostUsers: false with crun or run as root with the Flashbake CI image in a disposable pod"
    );
    Ok(())
}

pub fn local_oci() -> bool {
    !remote::enabled() && !use_pod() && selected() != Some("unavailable")
}

pub fn validate_runtime() -> Result<()> {
    if let Some(value) = std::env::var_os("FLASHBAKE_RUNTIME") {
        if value == "proot" {
            anyhow::bail!(
                "FLASHBAKE_RUNTIME=proot was removed. Use FLASHBAKE_RUNTIME=pod in a disposable CI pod."
            );
        }
        ensure!(
            value == "auto" || value == "pod" || value == "crun",
            "FLASHBAKE_RUNTIME must be auto, crun or pod"
        );
    }
    ensure!(
        !use_pod() || !remote::enabled(),
        "pod conflicts with FLASHBAKE_WORKER"
    );
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub struct Run {
    pub argv: Vec<String>,
    pub script: Option<String>,
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub proxy_env: BTreeMap<String, String>,
    pub cwd: String,
    pub user: String,
    pub network: String,
    pub gzip_level: Option<u8>,
    pub mounts: Vec<crate::mounts::Mount>,
    pub resources: crate::resources::Resources,
    pub inputs: crate::mounts::Inputs,
    pub log_vertex: Option<String>,
}

impl Run {
    pub fn validate(&self, image: &Image, _opts: &crate::cli::Build) -> Result<()> {
        ensure!(
            matches!(self.network.as_str(), "default" | "none" | "host"),
            "invalid network {}",
            self.network
        );
        ensure!(
            image.config["os"] == "linux",
            "RUN requires a Linux image and a Linux worker"
        );
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        if use_pod() {
            pod::validate(self, image, _opts)?;
        }
        Ok(())
    }

    pub fn cache_key(&self, image: &Image) -> Result<String> {
        let mounts: Vec<_> = self
            .mounts
            .iter()
            .map(crate::mounts::Mount::cache_key)
            .collect();
        key((
            if use_pod() { "run-pod-v1" } else { "run-v6" },
            &self.argv,
            &self.script,
            &self.env,
            &self.cwd,
            &self.user,
            &self.network,
            self.gzip_level,
            mounts,
            &self.resources,
            &image.config["rootfs"],
            crate::platform::Platform::from_config(&image.config, None)?,
        ))
    }

    pub fn prepare(&mut self, opts: &crate::cli::Build) -> Result<()> {
        self.inputs = crate::mounts::Inputs::load(opts, &self.mounts)?;
        // Proxy arguments become regular, cache-affecting ARGs only when
        // explicitly declared in the recipe. ENV always takes precedence.
        for (k, v) in opts.args() {
            if matches!(
                k.to_ascii_uppercase().as_str(),
                "HTTP_PROXY" | "HTTPS_PROXY" | "NO_PROXY" | "FTP_PROXY" | "ALL_PROXY"
            ) {
                self.proxy_env.entry(k).or_insert(v);
            }
        }
        Ok(())
    }
}

/// Every layer an execution reads: the root filesystem, then mount seeds.
pub(crate) fn inputs<'a>(
    image: &'a Image,
    runs: &'a [Run],
) -> impl Iterator<Item = &'a crate::store::Descriptor> {
    image.layers.iter().chain(
        runs.iter()
            .flat_map(|run| &run.mounts)
            .filter_map(|m| m.seed.as_ref())
            .flatten(),
    )
}

/// Fetch remote layers before a RUN miss. Workers read the store directly and
/// cannot resolve a lazily referenced registry layer themselves.
pub(crate) fn materialize(store: &Store, image: &Image, runs: &[Run]) -> Result<()> {
    store
        .materialize(inputs(image, runs))
        .context("fetching layers for RUN")
}

/// One private mount namespace per active stage worker, including parallel extraction.
#[derive(Default)]
pub struct Executor {
    remote: std::cell::RefCell<Option<remote::Connection>>,
    #[cfg(target_os = "linux")]
    worker: std::cell::RefCell<Option<Session>>,
    #[cfg(target_os = "linux")]
    workers: usize,
    #[cfg(target_os = "linux")]
    transient_bases: bool,
}

impl Executor {
    pub fn for_build(workers: usize, transient_bases: bool) -> Self {
        let mut executor = Self::default();
        executor.configure(workers, transient_bases);
        executor
    }

    pub fn configure(&mut self, workers: usize, transient_bases: bool) {
        #[cfg(not(target_os = "linux"))]
        let _ = (workers, transient_bases);
        #[cfg(target_os = "linux")]
        {
            self.workers = workers;
            self.transient_bases = transient_bases;
        }
    }

    /// spawn() returns while unshare is still establishing UID/GID mappings.
    /// Only start early when a command is known to need execution.
    #[cfg(target_os = "linux")]
    pub fn prestart(&self, store: &Store) -> Result<()> {
        if local_oci() {
            self.session(store)?;
        }
        Ok(())
    }

    // Consecutive --no-cache commands need no decision from the parent
    // between steps. Keep receiving results in Dockerfile order.
    pub fn launch(
        &self,
        store: &Store,
        image: &mut Image,
        runs: &[Run],
        base_layers: usize,
        retain: bool,
        mut completed: impl FnMut(&mut Image, &Run, Layer) -> Result<()>,
    ) -> Result<()> {
        materialize(store, image, runs)?;
        if remote::enabled() {
            for run in runs {
                let _elapsed = crate::timing::start("RUN miss");
                let layer = self
                    .remote_run(store, image, run, base_layers)
                    .context("executing RUN")?;
                completed(image, run, layer)?;
            }
            return Ok(());
        }
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        if use_pod() {
            return pod::execute(store, image, runs, completed);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (store, image, runs, base_layers, retain, &mut completed);
            anyhow::bail!("RUN requires Linux or a BuildKit endpoint (BUILDKIT_HOST)")
        }
        #[cfg(target_os = "linux")]
        {
            let mut session = self.session(store)?;
            session.send(&(&*image, runs, base_layers, retain))?;
            for (i, run) in runs.iter().enumerate() {
                let _elapsed = crate::timing::start("RUN miss");
                let layer = session
                    .reply()
                    .with_context(|| format!("executing RUN {} in sequence", i + 1))?;
                completed(image, run, layer)?;
            }
            Ok(())
        }
    }

    #[cfg(target_os = "linux")]
    pub fn prepare(&self, store: &Store, image: &Image, base_layers: usize) -> Result<()> {
        // A cached RUN never needs a remote layer. Leave an unindexed remote
        // layer to the catalog scan, and unpack it only on a RUN miss.
        if local_oci()
            && !image.layers.iter().any(|d| store.is_remote(d))
            && crate::rootfs::needs_index(store, image)?
        {
            self.prepare_all(store, image, base_layers)?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn unpack(&self, store: &Store, image: &Image) -> Result<()> {
        for d in &image.layers {
            let id = d.snapshot_id()?;
            if !store.root.join("snapshots").join(id).is_dir() {
                self.prepare_all(store, image, image.layers.len())?;
                break;
            }
        }
        if crate::rootfs::needs_index(store, image)? {
            crate::rootfs::Catalog::load(store, image)?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn prepare_all(&self, store: &Store, image: &Image, base_layers: usize) -> Result<()> {
        materialize(store, image, &[])?;
        let mut session = self.session(store)?;
        session.send(&(image, &[] as &[Run], base_layers, false))?;
        session.reply()
    }

    #[cfg(target_os = "linux")]
    fn session(&self, store: &Store) -> Result<std::cell::RefMut<'_, Session>> {
        let mut slot = self.worker.borrow_mut();
        if slot.is_none() {
            *slot = Some(start(store, self.workers.max(1))?);
        }
        Ok(std::cell::RefMut::map(slot, |s| s.as_mut().unwrap()))
    }
}

#[cfg(target_os = "linux")]
impl Session {
    fn input(&mut self) -> Result<&mut std::process::ChildStdin> {
        self.process.stdin.as_mut().context("missing worker stdin")
    }

    fn send(&mut self, value: &impl Serialize) -> Result<()> {
        use std::io::Write;
        let mut message = serde_json::to_vec(value)?;
        message.push(b'\n');
        self.input()?.write_all(&message)?;
        Ok(())
    }

    fn reply<T: serde::de::DeserializeOwned>(&mut self) -> Result<T> {
        use std::io::BufRead;
        let mut line = Vec::new();
        if self.output.read_until(b'\n', &mut line)? == 0 {
            anyhow::bail!("RUN worker exited with {}", self.process.wait()?);
        }
        Ok(serde_json::from_slice(&line)?)
    }
}

#[cfg(target_os = "linux")]
struct Session {
    process: std::process::Child,
    output: std::io::BufReader<std::process::ChildStdout>,
    temp: tempfile::TempDir,
}

#[cfg(target_os = "linux")]
impl Drop for Session {
    fn drop(&mut self) {
        drop(self.process.stdin.take());
        let _ = self.process.wait();
    }
}

#[cfg(target_os = "linux")]
fn start(store: &Store, workers: usize) -> Result<Session> {
    use std::{
        fs,
        process::{Command, Stdio},
    };
    let temp = tempfile::tempdir_in(store.root.join("work"))?;
    let mut command = Command::new("unshare");
    command.args(["--mount", "--propagation", "private"]);
    if !nix::unistd::geteuid().is_root() {
        command.arg("--map-root-user");
        let user = nix::unistd::User::from_uid(nix::unistd::geteuid())?
            .context("no passwd entry for current user")?;
        let mapping = |file: &str| {
            fs::read_to_string(file)
                .unwrap_or_default()
                .lines()
                .any(|s| {
                    s.split_once(':')
                        .is_some_and(|(u, _)| u == user.name || u == user.uid.to_string())
                })
        };
        if mapping("/etc/subuid") && mapping("/etc/subgid") {
            command.arg("--map-auto");
        }
    }
    let mut process = command
        .arg("--")
        .arg(std::env::current_exe()?)
        .arg("__run")
        .args(crate::cli::raw_json().then_some("--raw-json"))
        .arg(temp.path())
        .arg(workers.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("install util-linux with unshare and uidmap")?;
    let output = std::io::BufReader::new(process.stdout.take().context("missing worker stdout")?);
    Ok(Session {
        process,
        output,
        temp,
    })
}

#[cfg(target_os = "linux")]
mod memory;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::{
        context::Item,
        rootfs::{Changes, extract, resolve},
        store::Descriptor,
    };
    use anyhow::bail;
    use nix::mount::{MntFlags, MsFlags, mount, umount2};
    use serde_json::{Value, json};
    use std::{
        collections::HashSet,
        fs,
        os::unix::fs::{FileExt, FileTypeExt, MetadataExt, PermissionsExt},
        path::{Path, PathBuf},
        process::Command,
    };
    use walkdir::WalkDir;
    #[cfg(test)]
    mod worker_tests;

    const DEFAULT_HOSTS: &[u8] =
        b"127.0.0.1 localhost buildkitsandbox\n::1 localhost ip6-localhost ip6-loopback\n";

    fn fits(store: &Store, d: &Descriptor, memory: &Path) -> Result<bool> {
        let stat = nix::sys::statvfs::statvfs(memory)?;
        let available = stat.blocks_available() * stat.fragment_size();
        if stat.files_free() < 64 || d.size >= available {
            return Ok(false);
        }
        // Gzip's ISIZE is modulo 2^32 and covers only the last member.
        // It is a cheap hint. The hard quota and disk retry remain necessary.
        let estimated = if d.media_type.ends_with("gzip") && d.size >= 4 {
            let mut size = [0; 4];
            fs::File::open(store.path(d)?)?.read_exact_at(&mut size, d.size - 4)?;
            u32::from_le_bytes(size) as u64
        } else if d.media_type.ends_with("zstd") {
            d.size.saturating_mul(4)
        } else {
            d.size
        };
        Ok(estimated < available - available / 16)
    }

    fn transient_snapshot(
        store: &Store,
        d: &Descriptor,
        memory: &Path,
        transient: &Path,
    ) -> Result<()> {
        let tmp = tempfile::tempdir_in(memory)?;
        let _elapsed = crate::timing::start("snapshot in memory");
        extract(store, d, tmp.path(), crate::rootfs::Extraction::Overlay)?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755))?;
        fs::rename(tmp.path(), transient)?;
        Ok(())
    }

    struct Snapshots<'a> {
        base_layers: usize,
        ephemeral: Option<&'a Path>,
        retained: &'a Path,
    }

    impl Snapshots<'_> {
        // A private worker runs commands serially. Reuse its small bundle
        // even with a disk upper, and switch to disk before launch if the
        // preceding extraction used all the tmpfs space or inodes.
        fn bundle(&self) -> Result<&Path> {
            let dir = self
                .ephemeral
                .filter(|p| {
                    nix::sys::statvfs::statvfs(*p).is_ok_and(|s| {
                        s.files_free() >= 128
                            && s.blocks_available() * s.fragment_size() >= 4 * 1024 * 1024
                    })
                })
                .unwrap_or(self.retained);
            let runtime = dir.join("runtime");
            if !runtime.is_dir() {
                fs::write(dir.join("hosts"), DEFAULT_HOSTS)?;
                fs::write(dir.join("hostname"), b"buildkitsandbox\n")?;
                fs::write(dir.join("empty-resolv.conf"), [])?;
                fs::create_dir(runtime)?;
            }
            Ok(dir)
        }

        /// Resolve cached layers inline. Only missing digests enter the worker
        /// pool, and each slot keeps its original OverlayFS precedence.
        fn prepare(&self, store: &Store, image: &Image) -> Result<Vec<PathBuf>> {
            let mut seen = HashSet::new();
            let mut paths = Vec::with_capacity(image.layers.len());
            let mut missing = Vec::new();
            // Some kernels return ENOTEMPTY when removing an otherwise empty
            // directory containing only lower user.overlay.whiteout entries.
            // Apply small deletion-only base layers to a private merged prefix
            // once per worker. Never change a shared content-addressed snapshot.
            let mut merged = None;
            for (i, d) in image.layers.iter().enumerate().rev() {
                if i < self.base_layers && d.size <= 4096 && Changes::deletion_only(store, d)? {
                    let target = self
                        .retained
                        .join(format!("merged-{}", key(&image.layers[..=i])?));
                    if !target.is_dir() {
                        let mut prefix = image.clone();
                        prefix.layers.truncate(i + 1);
                        let tmp = crate::rootfs::flattened_in(
                            store,
                            &prefix,
                            self.retained,
                            crate::rootfs::Extraction::Seed,
                        )?;
                        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755))?;
                        fs::rename(tmp.path(), &target)?;
                    }
                    merged = Some(target);
                    break;
                }
                let id = d.snapshot_id()?;
                if !seen.insert(id.clone()) {
                    continue;
                }
                let memory = self.ephemeral.filter(|_| i >= self.base_layers);
                let disk = store.root.join("snapshots").join(&id);
                let existing = if disk.is_dir() {
                    Some(disk)
                } else {
                    memory.and_then(|m| {
                        [m.join(&id), self.retained.join(&id)]
                            .into_iter()
                            .find(|p| p.is_dir())
                    })
                };
                if let Some(path) = existing {
                    paths.push(path);
                } else {
                    missing.push((paths.len(), d, memory, PathBuf::new()));
                    paths.push(PathBuf::new());
                }
            }
            if !missing.is_empty() {
                // Start larger layers first to reduce the tail of a cached pull.
                missing.sort_by_key(|(_, d, ..)| std::cmp::Reverse(d.size));
                crate::parallel::try_for_each(
                    missing.iter_mut(),
                    crate::parallel::cores(),
                    |(_, d, memory, path)| {
                        *path = snapshot(store, d, *memory)?;
                        Ok(())
                    },
                )?;
                for (i, _, _, path) in missing {
                    paths[i] = path;
                }
            }
            paths.extend(merged);
            Ok(paths)
        }
    }

    pub(super) fn snapshot(
        store: &Store,
        d: &Descriptor,
        memory: Option<&Path>,
    ) -> Result<PathBuf> {
        let id = &d.snapshot_id()?;
        let target = store.root.join("snapshots").join(id);
        if !target.is_dir() {
            if let Some(memory) = memory {
                let transient = memory.join(id);
                if transient.is_dir() {
                    return Ok(transient);
                }
                if fits(store, d, memory)? {
                    match transient_snapshot(store, d, memory, &transient) {
                        Ok(()) => return Ok(transient),
                        Err(e)
                            if e.chain().any(|cause| {
                                cause
                                    .downcast_ref::<std::io::Error>()
                                    .and_then(|e| e.raw_os_error())
                                    == Some(nix::libc::ENOSPC)
                            }) => {} // Too many files or a larger expansion than estimated.
                        Err(e) => {
                            return Err(e)
                                .with_context(|| format!("unpacking {} in tmpfs", d.digest));
                        }
                    }
                }
            }
            let tmp = tempfile::tempdir_in(store.root.join("work"))?;
            let _elapsed = crate::timing::start("snapshot on disk");
            extract(store, d, tmp.path(), crate::rootfs::Extraction::Overlay).with_context(
                || format!("unpacking {} (check subordinate UID/GID ranges)", d.digest),
            )?;
            fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755))?;
            if let Err(e) = fs::rename(tmp.path(), &target)
                && !target.is_dir()
            {
                return Err(e.into());
            }
        }
        Ok(target)
    }

    struct Mounted(PathBuf);
    impl Drop for Mounted {
        fn drop(&mut self) {
            let _ = umount2(&self.0, MntFlags::MNT_DETACH);
        }
    }

    fn overlay(dir: &Path, lower: &[PathBuf], nosuid: bool) -> Result<Mounted> {
        let root = dir.join("rootfs");
        for name in ["rootfs", "upper", "overlay-work"] {
            fs::create_dir(dir.join(name))?;
        }
        // The mount(2) options buffer is limited to one page. Give long
        // lowerdir lists short, private aliases in this worker's bundle.
        let short = lower.iter().map(|p| p.as_os_str().len() + 1).sum::<usize>() > 3500
            || dir.to_string_lossy().contains([',', ':', '\\']);
        let mut names = Vec::with_capacity(lower.len());
        if lower.is_empty() {
            fs::create_dir(dir.join("empty"))?;
            names.push("empty".to_owned());
        }
        for (i, path) in lower.iter().enumerate() {
            if short {
                let alias = format!("l{i}");
                std::os::unix::fs::symlink(path, dir.join(&alias))?;
                names.push(alias);
            } else {
                names.push(path.to_str().context("non UTF-8 cache path")?.to_owned());
            }
        }
        let opts = format!(
            "lowerdir={},upperdir=upper,workdir=overlay-work,userxattr",
            names.join(":")
        );
        ensure!(opts.len() < 4096, "too many distinct layers for OverlayFS");
        let previous = std::env::current_dir()?;
        std::env::set_current_dir(dir)?;
        let mount_overlay = |options: &str| {
            mount(
                Some("overlay"),
                &root,
                Some("overlay"),
                MsFlags::MS_NODEV
                    | if nosuid {
                        MsFlags::MS_NOSUID
                    } else {
                        MsFlags::empty()
                    },
                Some(options),
            )
        };
        // The upper is private to this worker and never reused after a crash.
        let result = if std::env::var("FLASHBAKE_SYNC_OVERLAY").as_deref() == Ok("1") {
            mount_overlay(&opts)
        } else {
            mount_overlay(&format!("{opts},volatile")).or_else(|_| mount_overlay(&opts))
        };
        std::env::set_current_dir(previous)?;
        result.context(
            "mounting rootless OverlayFS (kernel and filesystem must support user namespaces)",
        )?;
        Ok(Mounted(root))
    }

    // Only directories visible in the merged parent can contribute a child.
    // Once a subtree is new there are no lower probes at any deeper level.
    fn lower_dirs(parents: &[PathBuf], name: &std::ffi::OsStr) -> Vec<PathBuf> {
        let mut result = Vec::new();
        for parent in parents {
            let path = parent.join(name);
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => {
                    let opaque = xattr::get(&path, "user.overlay.opaque");
                    result.push(path);
                    if !matches!(
                        opaque.as_ref().map(|value| value.as_deref()),
                        Ok(None | Some(b"x"))
                    ) {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                // Files, symlinks, whiteouts and inaccessible entries mask older layers.
                _ => break,
            }
        }
        result
    }

    /// OverlayFS copies a file up when it is opened for writing, even if
    /// nothing changes (`useradd` and /etc/.pwd.lock). BuildKit's differ omits
    /// such files, so a drop-in replacement must too.
    ///
    /// A copy-up with other names (`ln /lower/file /new`) is omitted too: the
    /// layer then stores the new name as a copy, as BuildKit's differ does.
    fn unchanged_copy_up(parents: &[PathBuf], src: &Path, meta: &fs::Metadata) -> bool {
        for parent in parents {
            let lower = parent.join(src.file_name().unwrap());
            let old = match fs::symlink_metadata(&lower) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return false,
            };
            let identity = |m: &fs::Metadata| {
                (
                    m.len(),
                    m.mode(),
                    m.uid(),
                    m.gid(),
                    m.mtime(),
                    m.mtime_nsec(),
                )
            };
            return old.is_file()
                && identity(&old) == identity(meta)
                && (old.len() > 0
                    || matches!(xattr::get(&lower, "user.overlay.whiteout"), Ok(None)))
                && matches!(
                    (
                        crate::metadata::attributes(&lower),
                        crate::metadata::attributes(src),
                    ),
                    (Ok(a), Ok(b)) if a == b
                )
                && (old.len() == 0 || same_contents(&lower, src).unwrap_or(false));
        }
        false
    }

    fn same_contents(a: &Path, b: &Path) -> std::io::Result<bool> {
        use std::io::Read;
        let (mut a, mut b) = (fs::File::open(a)?, fs::File::open(b)?);
        let (mut x, mut y) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
        loop {
            let n = a.read(&mut x)?;
            if n == 0 {
                return Ok(b.read(&mut y[..1])? == 0);
            }
            b.read_exact(&mut y[..n])?;
            if x[..n] != y[..n] {
                return Ok(false);
            }
        }
    }

    fn account(root: &Path, p: &str, name: &str) -> Result<Option<Vec<String>>> {
        let path = resolve(root, Path::new(p))?;
        if !path.is_file() {
            return Ok(None);
        }
        ensure!(
            path.metadata()?.len() < 16 * 1024 * 1024,
            "oversized account file"
        );
        Ok(fs::read_to_string(path)?
            .lines()
            .map(|line| line.split(':').map(str::to_owned).collect::<Vec<_>>())
            .find(|f| f.len() >= 3 && (f[0] == name || f[2] == name)))
    }

    /// Resolve USER like BuildKit (moby/sys/user): an empty user is uid 0
    /// looked up in the image, and the supplementary groups always hold the
    /// primary group, plus the memberships in /etc/group when USER names no
    /// group.
    pub(super) fn identity(root: &Path, user: &str) -> Result<(u32, u32, String, Vec<u32>)> {
        let user = if user.is_empty() { "0" } else { user };
        let (u, g) = user
            .split_once(':')
            .map_or((user, None), |(a, b)| (a, Some(b)));
        let record = account(root, "etc/passwd", u)?.unwrap_or_default();
        let uid = match u.parse::<u32>() {
            Ok(n) => n,
            Err(_) => record
                .get(2)
                .with_context(|| format!("unknown user {u}"))?
                .parse()?,
        };
        let gid = match g {
            None | Some("") => record.get(3).and_then(|s| s.parse().ok()).unwrap_or(0),
            Some(s) => match s.parse::<u32>() {
                Ok(n) => n,
                Err(_) => account(root, "etc/group", s)?
                    .with_context(|| format!("unknown group {s}"))?[2]
                    .parse()?,
            },
        };
        let mut additional = vec![gid];
        if g.is_none_or(str::is_empty)
            && let Some(name) = record.first()
        {
            let path = resolve(root, Path::new("etc/group"))?;
            if path.is_file() {
                ensure!(
                    path.metadata()?.len() < 16 * 1024 * 1024,
                    "oversized group file"
                );
                for line in fs::read_to_string(path)?.lines() {
                    let fields = line.split(':').collect::<Vec<_>>();
                    if fields.len() >= 4
                        && fields[3].split(',').any(|member| member == name)
                        && let Ok(id) = fields[2].parse::<u32>()
                        && !additional.contains(&id)
                    {
                        additional.push(id);
                    }
                }
            }
        }
        Ok((
            uid,
            gid,
            record
                .get(5)
                .cloned()
                .unwrap_or_else(|| if uid == 0 { "/root".into() } else { "/".into() }),
            additional,
        ))
    }

    pub(super) fn environment(run: &Run, home: String) -> BTreeMap<String, String> {
        let mut env = run.env.clone();
        for (k, v) in &run.proxy_env {
            env.entry(k.clone()).or_insert_with(|| v.clone());
        }
        env.entry("HOME".into()).or_insert(home);
        env.entry("PATH".into())
            .or_insert("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
        env
    }

    fn spec(root: &Path, bundle: &Path, private: &Path, run: &Run) -> Result<Value> {
        let (uid, gid, home, additional) = identity(root, &run.user)?;
        let policy = &run.resources;
        let env = environment(run, home);
        let env = env
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>();
        let mut namespaces = vec![
            json!({"type":"pid"}),
            json!({"type":"mount"}),
            json!({"type":"ipc"}),
            json!({"type":"uts"}),
        ];
        if run.network == "none" {
            namespaces.push(json!({"type":"network"}));
        }
        // A worker can itself be in a container with a restricted capability
        // set. crun cannot give a child a capability the worker does not have.
        use rustix::thread::{CapabilitySet as Cap, capabilities};
        // BuildKit's default set. MKNOD and NET_RAW only reach the user
        // namespace and the network namespace of the command.
        let mut allowed = Cap::CHOWN
            | Cap::MKNOD
            | Cap::NET_RAW
            | Cap::DAC_OVERRIDE
            | Cap::FOWNER
            | Cap::FSETID
            | Cap::KILL
            | Cap::SETGID
            | Cap::SETUID
            | Cap::SETPCAP
            | Cap::NET_BIND_SERVICE
            | Cap::SYS_CHROOT
            | Cap::SETFCAP
            | Cap::AUDIT_WRITE;
        if policy.insecure {
            allowed |= Cap::SYS_ADMIN
                | Cap::NET_ADMIN
                | Cap::SYS_PTRACE
                | Cap::SYS_RESOURCE
                | Cap::DAC_READ_SEARCH;
        }
        let bounding = (allowed & capabilities(None)?.effective)
            .iter_names()
            .map(|(name, _)| format!("CAP_{name}"))
            .collect::<Vec<_>>();
        let caps = if uid == 0 { &bounding[..] } else { &[][..] };
        let mut mounts = vec![
            json!({"destination":"/proc","type":"proc","source":"proc","options":["nosuid","noexec","nodev"]}),
            json!({"destination":"/dev","type":"tmpfs","source":"tmpfs","options":["nosuid","mode=755","size=65536k"]}),
            json!({"destination":"/dev/pts","type":"devpts","source":"devpts","options":["nosuid","noexec","newinstance","ptmxmode=0666","mode=0620"]}),
            json!({"destination":"/dev/shm","type":"tmpfs","source":"shm","options":["nosuid","nodev","noexec","mode=1777",format!("size={}",policy.shm)]}),
        ];
        // Descendant mounts can be locked in a rootless user namespace.
        // Expose only read-only hardware information there, without bringing
        // in a writable cgroup hierarchy by recursively binding /sys.
        let uid_map = fs::read_to_string("/proc/self/uid_map")?;
        if uid_map.split_whitespace().nth(1) == Some("0") {
            mounts.push(json!({"destination":"/sys","type":"bind","source":"/sys","options":["bind","ro","nodev","nosuid","noexec"]}));
        } else {
            let sys = bundle.join("sys");
            if !sys.is_dir() {
                fs::create_dir(&sys)?;
                for sub in ["devices", "class", "bus", "block", "module"] {
                    let path = format!("/sys/{sub}");
                    if Path::new(&path).is_dir() {
                        fs::create_dir(sys.join(sub))?;
                    }
                }
            }
            mounts.push(json!({"destination":"/sys","type":"bind","source":&sys,"options":["bind","ro","nodev","nosuid","noexec"]}));
            for sub in ["devices", "class", "bus", "block", "module"] {
                let path = format!("/sys/{sub}");
                if Path::new(&path).is_dir() {
                    mounts.push(json!({"destination":path,"type":"bind","source":path,"options":["bind","ro","nodev","nosuid","noexec"]}));
                }
            }
        }
        let hosts_bytes = policy.hosts_file()?;
        let hosts_path = if hosts_bytes == DEFAULT_HOSTS {
            bundle.join("hosts")
        } else {
            let path = private.join("hosts");
            fs::write(&path, hosts_bytes)?;
            path
        };
        let resolv_path = if run.network == "none" {
            bundle.join("empty-resolv.conf")
        } else {
            let path = private.join("resolv.conf");
            fs::write(&path, fs::read("/etc/resolv.conf")?)?;
            path
        };
        for (name, path) in [
            ("hosts", hosts_path),
            ("hostname", bundle.join("hostname")),
            ("resolv.conf", resolv_path),
        ] {
            mounts.push(json!({"destination":format!("/etc/{name}"),"type":"bind","source":path,"options":["bind","ro","nodev","nosuid","noexec"]}));
        }
        if let Some(script) = &run.script {
            let path = private.join("script");
            fs::write(&path, script)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o444))?;
            mounts.push(json!({"destination":SCRIPT,"type":"bind","source":path,
                "options":["bind","ro","nodev","nosuid","noexec"]}));
        }
        let mut config = json!({
            "ociVersion":"1.0.2","hostname":"buildkitsandbox",
            "root":{"path":root,"readonly":false},
            "process":{"terminal":false,"args":run.argv,"env":env,"cwd":run.cwd,
                "user":{"uid":uid,"gid":gid,"additionalGids":additional},"noNewPrivileges":policy.no_new_privileges,
                "rlimits":policy.limits,
                "capabilities":{"bounding":bounding,"effective":caps,"permitted":caps}},
            "mounts":mounts,
            "linux":{"namespaces":namespaces,
                "maskedPaths":["/proc/acpi","/proc/asound","/proc/kcore","/proc/keys","/proc/latency_stats","/proc/timer_list","/proc/timer_stats","/proc/sched_debug","/proc/scsi","/sys/firmware"],
                "readonlyPaths":["/proc/bus","/proc/fs","/proc/irq","/proc/sys","/proc/sysrq-trigger"]}
        });
        if let Some(profile) = &policy.seccomp {
            config["linux"]["seccomp"] = profile.clone();
        }
        if !policy.cgroups.is_empty() {
            config["linux"]["resources"] = json!(policy.cgroups);
            let parent = std::env::var("FLASHBAKE_CGROUP_PARENT").unwrap_or_default();
            let parent = crate::rootfs::clean(Path::new(&parent))?;
            config["linux"]["cgroupsPath"] =
                json!(parent.join(format!("flashbake-{}", std::process::id())));
        }
        super::devices::inject(&mut config, &policy.devices)?;
        Ok(config)
    }

    pub(super) fn is_excluded(excluded: &[PathBuf], rel: &Path) -> bool {
        excluded.iter().any(|target| rel.starts_with(target))
            || rel.starts_with("sys")
            || rel.starts_with("dev")
            || rel.starts_with("proc")
            || matches!(
                rel.to_str(),
                Some("etc/resolv.conf" | "etc/hosts" | "etc/hostname")
            )
    }

    // A native tar normalizes mtime to zero (tar-rs restores it as one). Only
    // reuse an upper when the next RUN would see the same extracted tree.
    fn normalize(path: &Path, meta: &fs::Metadata, opaque: bool) -> Result<()> {
        ensure!(
            meta.is_dir()
                || (meta.nlink() == 1 && (meta.is_file() || meta.file_type().is_symlink())),
            "non-reusable upper entry"
        );
        for name in xattr::list(path)? {
            if opaque && name == "user.overlay.opaque" {
                continue;
            }
            ensure!(
                name.as_encoded_bytes().starts_with(b"user.overlay."),
                "extended attributes"
            );
            xattr::remove(path, name)?;
        }
        if !meta.is_dir() {
            crate::rootfs::restore_time(path, 0)?;
        }
        Ok(())
    }

    fn diff(
        upper: &Path,
        lowers: &[PathBuf],
        excluded: &[PathBuf],
        reuse: bool,
    ) -> Result<(Vec<Item>, bool)> {
        let mut reusable = reuse;
        let mut directories = Vec::new();
        let mut omitted = Vec::new();
        let mut whiteouts = Vec::new();
        let mut stack = vec![lowers.to_vec()];
        let mut items = Vec::new();
        let mut links = crate::context::Hardlinks::new();
        let entries = WalkDir::new(upper)
            .min_depth(1)
            .sort_by_file_name()
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                let skip = is_excluded(excluded, e.path().strip_prefix(upper).unwrap());
                if skip && reuse {
                    omitted.push(e.path().to_owned());
                }
                !skip
            });
        for entry in entries {
            let entry = entry?;
            let src = entry.path();
            let rel = src.strip_prefix(upper)?;
            stack.truncate(entry.depth());
            let parents = stack.last().unwrap();
            let meta = fs::symlink_metadata(src)?;
            if meta.is_dir() && excluded.iter().any(|target| target.starts_with(rel)) {
                let next_parents = lower_dirs(parents, entry.file_name());
                if next_parents.is_empty() {
                    // crun creates missing ancestors for mount points. Descend
                    // so genuine writes next to a mount are still included.
                    reusable = false;
                    stack.push(Vec::new());
                    continue;
                }
            }
            if meta.file_type().is_char_device() && meta.rdev() == 0 {
                let mut name = std::ffi::OsString::from(".wh.");
                name.push(entry.file_name());
                items.push(Item::whiteout(rel.with_file_name(name)));
                if reusable {
                    whiteouts.push(src.to_owned());
                }
                continue;
            }
            ensure!(
                !entry.file_name().as_encoded_bytes().starts_with(b".wh."),
                "reserved OCI whiteout name"
            );
            if meta.file_type().is_socket()
                || (meta.is_file() && unchanged_copy_up(parents, src, &meta))
            {
                reusable = reusable && fs::remove_file(src).is_ok();
                continue;
            }
            let mut item = Item::with_metadata(src, rel.to_owned(), None, None, &meta)?;
            item.deduplicate(&mut links);
            items.push(item);
            let opaque =
                meta.is_dir() && xattr::get(src, "user.overlay.opaque")?.as_deref() == Some(b"y");
            reusable = reusable && normalize(src, &meta, opaque).is_ok();
            if meta.is_dir() {
                if reusable {
                    directories.push(src.to_owned());
                }
                if opaque {
                    items.push(Item::whiteout(rel.join(".wh..wh..opq")));
                    stack.push(Vec::new());
                } else {
                    stack.push(lower_dirs(parents, entry.file_name()));
                }
            }
        }
        if reusable {
            let retain = || -> Result<()> {
                normalize(upper, &fs::symlink_metadata(upper)?, false)?;
                std::os::unix::fs::chown(upper, Some(0), Some(0))?;
                fs::set_permissions(upper, fs::Permissions::from_mode(0o755))?;
                for path in omitted {
                    crate::rootfs::remove(&path)?;
                }
                for path in whiteouts {
                    fs::remove_file(&path)?;
                    crate::rootfs::whiteout(&path)?;
                }
                for dir in directories {
                    crate::rootfs::restore_time(&dir, 0)?;
                }
                Ok(())
            };
            // Failure only loses an optimization. The tar is authoritative.
            reusable = retain().is_ok();
        }
        Ok((items, reusable))
    }

    pub(super) fn commit(store: &Store, items: Vec<Item>, run: &Run) -> Result<Layer> {
        let _elapsed = crate::timing::start("commit RUN layer");
        let mut changes = Changes::default();
        let layer = store.make_layer(run.gzip_level, Item::payload(&items), |tar| {
            for item in items {
                item.append(tar, &mut changes)?;
            }
            Ok(())
        })?;
        changes.publish(store, &layer.blob)?;
        Ok(layer)
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Request {
        Transfers {
            transfers: usize,
            docker: bool,
            transient: bool,
        },
        Execute(Box<(Image, Vec<Run>, usize, bool)>),
    }

    pub(super) fn receive_layer(
        store: &Store,
        d: &Descriptor,
        memory: Option<&Path>,
        input: &mut impl std::io::Read,
        out: &mut impl std::io::Write,
    ) -> Result<()> {
        let id = &d.snapshot_id()?;
        // The ISIZE trailer is still in transit. Estimate conservatively.
        let target = memory.filter(|root| {
            !root.join(id).exists()
                && !store.root.join("snapshots").join(id).exists()
                && nix::sys::statvfs::statvfs(*root).is_ok_and(|s| {
                    s.files_free() >= 64
                        && d.size.saturating_mul(4) < s.blocks_available() * s.fragment_size()
                })
        });
        let Some((root, temp)) =
            target.and_then(|p| tempfile::tempdir_in(p).ok().map(|tmp| (p, tmp)))
        else {
            writeln!(out, "false")?;
            out.flush()?;
            return Ok(());
        };
        writeln!(out, "true")?;
        out.flush()?;
        let _elapsed = crate::timing::start("snapshot during Docker transfer");
        // Speculation is optional. On an unsupported format or ENOSPC the
        // normal path can still prepare the verified blob if it is needed.
        if crate::rootfs::stream_layer(store, d, temp.path(), input).is_ok() {
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))?;
            let target = root.join(id);
            if let Err(e) = fs::rename(temp.path(), &target)
                && !target.is_dir()
            {
                return Err(e.into());
            }
        }
        writeln!(out, "null")?;
        out.flush()?;
        Ok(())
    }

    pub fn worker(dir: &Path, workers: usize) -> Result<()> {
        ensure!(
            nix::unistd::geteuid().is_root(),
            "RUN worker requires a user namespace"
        );
        let store = Store::open()?;
        ensure!(
            dir.parent() == Some(&store.root.join("work")) && dir.canonicalize()? == dir,
            "invalid worker directory"
        );
        // Keep intermediate layers in a bounded private tmpfs when possible.
        let ephemeral = dir.join("memory");
        fs::create_dir(&ephemeral)?;
        let budget = super::memory::budget_mib()? / workers.max(1) as u64;
        if std::env::var("FLASHBAKE_TIMINGS").as_deref() == Ok("1") {
            crate::cli::status(format_args!(
                "[flashbake] snapshot tmpfs limit {budget} MiB"
            ));
        }
        let options = format!("mode=0700,size={budget}m,nr_inodes={}", budget * 256);
        let memory = if budget > 0
            && mount(
                Some("tmpfs"),
                &ephemeral,
                Some("tmpfs"),
                MsFlags::MS_NODEV | MsFlags::MS_NOSUID,
                Some(options.as_str()),
            )
            .is_ok()
        {
            Some(Mounted(ephemeral))
        } else {
            None
        };
        let retained = tempfile::tempdir_in(dir)?;
        use std::io::{BufRead, Write};
        let mut out = std::io::stdout().lock();
        let mut input = std::io::stdin().lock();
        let mut line = Vec::new();
        loop {
            line.clear();
            if input.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            let ephemeral = memory.as_ref().map(|m| m.0.as_path());
            let (mut image, runs, base_layers, retain) = match serde_json::from_slice(&line)? {
                Request::Execute(step) => *step,
                Request::Transfers {
                    transfers,
                    docker,
                    transient,
                } => {
                    super::transfer::receive(
                        &store,
                        dir,
                        transfers,
                        docker,
                        ephemeral.filter(|_| transient),
                        &mut out,
                    )?;
                    continue;
                }
            };
            let snapshots = Snapshots {
                base_layers,
                ephemeral,
                retained: retained.path(),
            };
            if runs.is_empty() {
                snapshots.prepare(&store, &image)?;
                writeln!(out, "null")?;
                out.flush()?;
            } else {
                steps(&store, &mut image, &runs, &snapshots, retain, &mut out)?;
            }
        }
        if std::env::var("FLASHBAKE_TIMINGS").as_deref() == Ok("1")
            && let Some(tmpfs) = &memory
            && let Ok(s) = nix::sys::statvfs::statvfs(&tmpfs.0)
        {
            let bytes = (s.blocks() - s.blocks_free()) * s.fragment_size();
            crate::cli::status(format_args!(
                "[flashbake] snapshot tmpfs used {bytes} bytes"
            ));
        }
        Ok(())
    }

    /// Registered binfmt_misc handlers work without changing the container.
    /// On hosts without a handler, bind an explicitly selected static QEMU
    /// binary into the private /dev tmpfs. Never register host-wide handlers.
    fn emulator(config: &mut Value, image: &Image, root: &Path) -> Result<()> {
        let host = crate::platform::Platform::host()?;
        let platform = crate::platform::Platform::from_config(&image.config, None)?;
        if platform.arch == host.arch {
            return Ok(());
        }
        let arch = match platform.arch.as_str() {
            "amd64" => "x86_64",
            "386" => "i386",
            "arm64" => "aarch64",
            "loong64" => "loongarch64",
            other => other,
        };
        let var = format!("FLASHBAKE_QEMU_{}", platform.arch.to_ascii_uppercase());
        let binary = if let Some(path) = std::env::var_os(&var) {
            PathBuf::from(path)
                .canonicalize()
                .with_context(|| format!("invalid {var}"))?
        } else {
            let handler = format!("/proc/sys/fs/binfmt_misc/qemu-{arch}");
            if fs::read_to_string(handler).is_ok_and(|s| s.starts_with("enabled")) {
                return Ok(());
            }
            let Some(path) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join(format!("qemu-{arch}-static")))
                .find(|path| path.is_absolute() && path.is_file())
            else {
                // There may be another transparent handler, for example
                // Rosetta, or a compat ABI provided by the kernel.
                return Ok(());
            };
            path.canonicalize()?
        };
        let target = "/dev/.flashbake-qemu";
        config["mounts"]
            .as_array_mut()
            .context("missing mounts")?
            .push(json!({
                "source":binary,"destination":target,"type":"bind",
                "options":["bind","ro","nodev","nosuid","exec"]
            }));
        // With an explicit emulator the runtime only resolves the QEMU
        // executable. Look up a bare guest command inside the image.
        let command = config["process"]["args"][0]
            .as_str()
            .context("missing command")?
            .to_owned();
        let mut program = command.clone();
        if !command.contains('/') {
            let path = config["process"]["env"]
                .as_array()
                .context("missing environment")?
                .iter()
                .find_map(|s| s.as_str()?.strip_prefix("PATH="))
                .unwrap_or("");
            let cwd = config["process"]["cwd"].as_str().context("missing cwd")?;
            for dir in path.split(':') {
                let guest = crate::rootfs::absolute(cwd, dir)?;
                let guest = Path::new(&guest).join(&command);
                let resolved = resolve(root, &guest)?;
                if resolved
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
                {
                    program = guest.to_string_lossy().into_owned();
                    break;
                }
            }
        }
        let args = config["process"]["args"]
            .as_array_mut()
            .context("missing command")?;
        args.splice(
            ..1,
            [json!(target), json!("-0"), json!(command), json!(program)],
        );
        Ok(())
    }

    fn json_logs(mut input: impl std::io::Read, vertex: &str, stream: u8) -> std::io::Result<()> {
        use base64::Engine;
        // An entire base64 log event fits within Linux PIPE_BUF.
        let mut buf = [0; 2048];
        loop {
            let count = input.read(&mut buf)?;
            if count == 0 {
                return Ok(());
            }
            let data = base64::engine::general_purpose::STANDARD.encode(&buf[..count]);
            crate::cli::json_event(json!({"logs":[{"vertex":vertex,"stream":stream,
                "data":data,"timestamp":jiff::Timestamp::now().to_string()}]}))?;
        }
    }

    // Keep RUN logs out of stdout (which may be carrying a binary layer or
    // image ID). Never give crun a caller's redirected file it could chown.
    pub(super) fn logged(
        mut cmd: Command,
        run: &Run,
        spawn: impl FnOnce(Command) -> Result<std::process::Child>,
    ) -> Result<std::process::ExitStatus> {
        let (mut logs, output) = std::io::pipe()?;
        let (errors, stderr) = if let Some(vertex) = run.log_vertex.as_deref() {
            let (errors, writer) = std::io::pipe()?;
            (Some((errors, vertex)), writer)
        } else {
            (None, output.try_clone()?)
        };
        cmd.stdin(std::process::Stdio::null())
            .stdout(output)
            .stderr(stderr);
        let mut process = spawn(cmd)?;
        let copy = if let Some((errors, vertex)) = errors {
            std::thread::scope(|scope| {
                let err = scope.spawn(move || json_logs(errors, vertex, 2));
                let out = json_logs(logs, vertex, 1);
                out.and(err.join().expect("stderr forwarder panicked"))
            })
        } else {
            let result = std::io::copy(&mut logs, &mut std::io::stderr().lock()).map(|_| ());
            drop(logs);
            result
        };
        let status = process.wait()?;
        copy.context("forwarding RUN logs")?;
        Ok(status)
    }

    fn steps(
        store: &Store,
        image: &mut Image,
        runs: &[Run],
        snapshots: &Snapshots<'_>,
        retain_last: bool,
        out: &mut impl std::io::Write,
    ) -> Result<()> {
        let mut started = None;
        for (i, run) in runs.iter().enumerate() {
            let next = runs.get(i + 1);
            let mut lowers = snapshots.prepare(store, image)?;
            let (scratch, destination, excluded) = match started.take() {
                Some(result) => result?,
                None => command(store, image, &lowers, run, snapshots)?,
            };
            let upper = scratch.path().join("upper");
            let retain = snapshots.ephemeral.is_some() && (next.is_some() || retain_last);
            let scan = crate::timing::start("scan RUN changes");
            let (items, reusable) = diff(&upper, &lowers, &excluded, retain)?;
            drop(scan);
            // The unmounted, normalized upper is immutable. No speculative
            // network or cache-mount effects if the earlier commit fails.
            let layer = if reusable
                && let Some(next) = next
                && next.network == "none"
                && next.mounts.is_empty()
                && next.log_vertex.is_none()
                && next.script.is_none()
                && (items.len() >= 512 || Item::payload(&items) >= 2 * 1024 * 1024)
            {
                std::thread::scope(|scope| -> Result<_> {
                    let _elapsed = crate::timing::start("overlap RUN commit");
                    let job = std::thread::Builder::new()
                        .spawn_scoped(scope, || commit(store, items, run))?;
                    lowers.insert(0, upper.clone());
                    started = Some(command(store, image, &lowers, next, snapshots));
                    job.join()
                        .map_err(|_| anyhow::anyhow!("RUN commit thread failed"))?
                })?
            } else {
                commit(store, items, run)?
            };
            if reusable {
                let path = destination.join(layer.blob.snapshot_id()?);
                if !path.exists()
                    && fs::rename(&upper, path).is_ok()
                    && std::env::var("FLASHBAKE_TIMINGS").as_deref() == Ok("1")
                {
                    crate::cli::status(format_args!("[flashbake] retained RUN snapshot"));
                }
            }
            scratch.close()?;
            image.append(&layer);
            writeln!(out, "{}", serde_json::to_string(&layer)?)?;
            out.flush()?;
        }
        Ok(())
    }

    fn command<'a>(
        store: &Store,
        image: &Image,
        lowers: &[PathBuf],
        run: &Run,
        snapshots: &Snapshots<'a>,
    ) -> Result<(tempfile::TempDir, &'a Path, Vec<PathBuf>)> {
        let prepare = crate::timing::start("prepare rootfs");
        let mount_in = |parent: &Path| -> Result<_> {
            let scratch = tempfile::tempdir_in(parent)?;
            let root = overlay(scratch.path(), lowers, run.resources.no_new_privileges)?;
            Ok((scratch, root))
        };
        // Choose storage before the command starts. Never replay a RUN on
        // ENOSPC: it may already have modified external state or cache mounts.
        let memory = snapshots.ephemeral.filter(|p| {
            std::env::var("FLASHBAKE_RUN_TMPFS").as_deref() == Ok("1")
                && nix::sys::statvfs::statvfs(*p).is_ok_and(|s| {
                    s.files_free() >= 1024
                        && s.blocks_available() * s.fragment_size() >= 32 * 1024 * 1024
                })
        });
        let (scratch, root, destination) = if let Some(memory) = memory
            && let Ok((scratch, root)) = mount_in(memory)
        {
            if std::env::var("FLASHBAKE_TIMINGS").as_deref() == Ok("1") {
                crate::cli::status(format_args!("[flashbake] RUN upper in tmpfs"));
            }
            (scratch, root, memory)
        } else {
            match mount_in(snapshots.retained) {
                Ok((scratch, root)) => (scratch, root, snapshots.retained),
                // A container's own overlay can serve as lowerdir but Linux may
                // reject it as upperdir. Reuse the worker's bounded tmpfs for the
                // writable tree in that case, before starting any command.
                Err(e)
                    if matches!(
                        e.downcast_ref::<nix::errno::Errno>(),
                        Some(nix::errno::Errno::EINVAL | nix::errno::Errno::EOPNOTSUPP)
                    ) && snapshots.ephemeral.is_some() =>
                {
                    let _fallback = crate::timing::start("retry OverlayFS with tmpfs upperdir");
                    let mem = snapshots.ephemeral.unwrap();
                    let (scratch, root) = mount_in(mem).context(e)?;
                    (scratch, root, mem)
                }
                Err(e) => return Err(e),
            }
        };
        let bundle = snapshots.bundle()?;
        let private = scratch.path().join("private");
        fs::create_dir(&private)?;
        // Keep secrets, SSH forwarding sockets and the OCI environment off
        // disk, even if a worker is killed before its scratch directory closes.
        let sensitive = run.mounts.iter().any(|m| {
            matches!(
                m.kind,
                crate::mounts::Kind::Secret | crate::mounts::Kind::Ssh
            )
        }) || !run.proxy_env.is_empty()
            || run
                .env
                .keys()
                .any(|k| k.to_ascii_uppercase().ends_with("_PROXY"));
        let private_mount = if sensitive {
            mount(
                Some("tmpfs"),
                &private,
                Some("tmpfs"),
                MsFlags::MS_NODEV | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
                Some("mode=0700"),
            )?;
            Some(Mounted(private.clone()))
        } else {
            None
        };
        let mut config = spec(&root.0, bundle, &private, run)?;
        let attached = crate::mounts::attach(
            store,
            &root.0,
            &private,
            &run.mounts,
            &run.inputs,
            &mut config,
        )?;
        let excluded = attached.excluded.clone();
        emulator(&mut config, image, &root.0)?;
        let config_path = private.join("config.json");
        fs::write(&config_path, serde_json::to_vec(&config)?)?;
        drop(prepare);
        let command = crate::timing::start("crun");
        let mut cmd = Command::new("crun");
        cmd.arg("--root")
            .arg(bundle.join("runtime"))
            .arg(if run.resources.cgroups.is_empty() {
                "--cgroup-manager=disabled"
            } else {
                "--cgroup-manager=cgroupfs"
            })
            .args(["run", "--config"])
            .arg(&config_path)
            .arg("--bundle")
            .arg(bundle)
            .arg("step")
            .current_dir(bundle);
        let status = logged(cmd, run, |mut cmd| {
            cmd.spawn().context("install crun to execute RUN")
        })?;
        drop(command);
        let detach = crate::timing::start("unmount rootfs");
        drop(attached);
        drop(private_mount);
        drop(root);
        drop(detach);
        if !status.success() {
            bail!("container command exited with {status}")
        }
        Ok((scratch, destination, excluded))
    }
}
#[cfg(target_os = "linux")]
pub use linux::worker;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{LAYER, fixture::Registry};
    use std::time::Duration;

    fn run(seed: Vec<crate::store::Descriptor>) -> Run {
        let mut mount =
            crate::mounts::Mount::parse("type=bind,from=deps,target=/deps", "/", 0).unwrap();
        mount.seed = Some(seed);
        Run {
            argv: vec!["true".into()],
            script: None,
            env: Default::default(),
            proxy_env: Default::default(),
            cwd: "/".into(),
            user: "root".into(),
            network: "default".into(),
            gzip_level: None,
            mounts: vec![mount],
            resources: crate::resources::Resources {
                hosts: String::new(),
                shm: 0,
                limits: vec![],
                cgroups: Default::default(),
                no_new_privileges: false,
                insecure: false,
                seccomp: None,
                devices: vec![],
            },
            inputs: Default::default(),
            log_vertex: None,
        }
    }

    #[test]
    fn a_run_miss_fetches_root_and_mount_seed_layers_in_parallel() {
        let registry = Registry::start(Duration::from_millis(300));
        let temp = tempfile::tempdir().unwrap();
        let store = Store::locked_in(temp.path(), false).unwrap();
        let reference = registry.reference();
        let layers: Vec<_> = (0..3u8).map(|i| registry.blob(LAYER, &[i; 512])).collect();
        let seed = registry.blob(LAYER, &[9; 512]);
        let unrelated = registry.blob(LAYER, &[8; 512]);
        for d in layers.iter().chain([&seed, &unrelated]) {
            store.remote(d, &reference);
        }
        let mut image = Image::empty(&"linux/amd64".parse().unwrap());
        for d in &layers {
            image.append(&Layer {
                blob: d.clone(),
                diff_id: d.digest.clone(),
            });
        }
        let runs = [run(vec![seed.clone(), layers[0].clone()])];
        assert_eq!(inputs(&image, &runs).count(), 5);
        let started = std::time::Instant::now();
        materialize(&store, &image, &runs).unwrap();
        assert!(started.elapsed() < Duration::from_millis(1000));
        for d in layers.iter().chain([&seed]) {
            assert_eq!(registry.downloads_of(d), 1);
            assert!(store.has(d).unwrap());
        }
        assert_eq!(registry.downloads_of(&unrelated), 0);
        assert!(
            registry
                .counters
                .peak
                .load(std::sync::atomic::Ordering::SeqCst)
                >= 2
        );
    }
}
