//! Destructive, in-place execution for trusted jobs in disposable containers.
use super::{Run, linux, snapshot::Snapshot};
use crate::{
    cli::{self, Build},
    context::Item,
    platform::Platform,
    rootfs,
    store::{Image, Layer, Store},
};
use anyhow::{Context, Result, ensure};
use nix::{
    libc,
    sys::{
        signal::{Signal, kill},
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::{self, Pid},
};
use std::{
    fs,
    io::{self, BufWriter, Seek},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
    time::Duration,
};

#[cfg(test)]
mod guard_tests;
mod network;

static CONTEXT: OnceLock<PathBuf> = OnceLock::new();

fn check(authorized: bool, uid: u32, init: &str, mounts: &str) -> Result<Vec<PathBuf>> {
    ensure!(
        authorized,
        "pod mode requires /flashbake/.pod-root or explicit FLASHBAKE_RUNTIME=pod and FLASHBAKE_POD_EPHEMERAL=1"
    );
    ensure!(uid == 0, "pod mode requires root");
    ensure!(
        !matches!(init.trim(), "" | "systemd" | "init"),
        "refusing pod mode with host init"
    );
    let mut overlay = false;
    let mut paths = vec![PathBuf::from("flashbake")];
    for line in mounts.lines() {
        let (fields, fs) = line.split_once(" - ").context("invalid mountinfo")?;
        let mount = fields
            .split_ascii_whitespace()
            .nth(4)
            .context("missing mountpoint")?;
        if mount == "/" {
            ensure!(
                !overlay && fs.starts_with("overlay "),
                "pod requires a container overlay root"
            );
            overlay = true;
        } else {
            let path = mount
                .replace(r"\040", " ")
                .replace(r"\011", "\t")
                .replace(r"\012", "\n")
                .replace(r"\134", "\\");
            paths.push(Path::new(&path).strip_prefix("/")?.to_owned());
        }
    }
    ensure!(overlay, "missing overlay root");
    Ok(paths)
}

pub(super) fn guard() -> Result<Vec<PathBuf>> {
    let marker = fs::symlink_metadata("/flashbake/.pod-root").is_ok_and(|m| m.is_file())
        && !Path::new("/flashbake").is_symlink();
    let explicit = std::env::var("FLASHBAKE_RUNTIME").as_deref() == Ok("pod")
        && std::env::var("FLASHBAKE_POD_EPHEMERAL").as_deref() == Ok("1");
    check(
        marker || explicit,
        unistd::geteuid().as_raw(),
        &fs::read_to_string("/proc/1/comm")?,
        &fs::read_to_string("/proc/self/mountinfo")?,
    )
}

pub(crate) fn configure(opts: &Build, store: &Store, platforms: usize) -> Result<()> {
    ensure!(platforms == 1, "pod mode supports one platform");
    ensure!(
        opts.cache_to.is_empty()
            || std::env::var("FLASHBAKE_POD_CACHE_WRITE").as_deref() == Ok("1"),
        "pod cache export requires FLASHBAKE_POD_CACHE_WRITE=1 on a trusted branch"
    );
    let context = opts.context.canonicalize()?;
    ensure!(context != Path::new("/"), "pod build context cannot be /");
    CONTEXT
        .set(context)
        .map_err(|_| anyhow::anyhow!("pod already configured"))?;
    exclusions(store)?;
    cli::status(format_args!(
        "[flashbake] trusted jobs only: pod RUN replaces / and shares job privileges. Writes to mounts, context and /flashbake are excluded."
    ));
    Ok(())
}

fn exclusions(store: &Store) -> Result<Vec<PathBuf>> {
    let mut paths = guard()?;
    paths.push(
        CONTEXT
            .get()
            .context("missing pod context")?
            .strip_prefix("/")?
            .to_owned(),
    );
    let cache = store.root.canonicalize()?;
    ensure!(
        paths
            .iter()
            .any(|e| cache.starts_with(Path::new("/").join(e))),
        "set FLASHBAKE_CACHE to /flashbake/store or a mounted volume"
    );
    paths.sort();
    let mut minimal: Vec<PathBuf> = Vec::new();
    for p in paths {
        ensure!(!p.as_os_str().is_empty(), "invalid empty exclusion");
        if !minimal.iter().any(|e| p.starts_with(e)) {
            minimal.push(p)
        }
    }
    Ok(minimal)
}

pub(super) fn validate(run: &Run, image: &Image, opts: &Build) -> Result<()> {
    ensure!(
        run.script.is_none(),
        "pod mode does not support script heredocs"
    );
    let policy = &run.resources;
    ensure!(
        !policy.insecure && opts.security_opt.is_empty() && policy.devices.is_empty(),
        "pod mode does not support security overrides or --device"
    );
    ensure!(
        opts.add_host.is_empty()
            && opts.shm_size.is_none()
            && policy.limits.is_empty()
            && policy.cgroups.is_empty(),
        "pod mode does not support --add-host, --shm-size or per-RUN resource limits"
    );
    let target = Platform::from_config(&image.config, None)?;
    ensure!(
        Platform::host()?.matches(&target),
        "pod mode requires a native architecture, got {target}"
    );
    Ok(())
}

#[derive(Default)]
struct State {
    before: Option<Snapshot>,
    layers: Vec<crate::store::Descriptor>,
    lock: Option<fs::File>,
}

// All stage executors share the pod root and its current layer lineage.
static ROOT: std::sync::LazyLock<std::sync::Mutex<State>> =
    std::sync::LazyLock::new(Default::default);

// Freeze bytes before the following command can mutate them. Bound the queue
// to one layer and publish results in instruction order.
fn freeze(store: &Store, items: Vec<Item>) -> Result<(fs::File, rootfs::Changes, String)> {
    let _elapsed = crate::timing::start("freeze RUN tar");
    let mut buffer =
        BufWriter::with_capacity(256 * 1024, tempfile::tempfile_in(store.root.join("work"))?);
    let mut writer = crate::store::DigestWriter::new(&mut buffer as &mut dyn io::Write);
    let mut tar = tar::Builder::new(&mut writer as &mut dyn crate::store::LayerSink);
    let mut changes = rootfs::Changes::default();
    for item in items {
        item.append(&mut tar, &mut changes)?;
    }
    tar.into_inner()?;
    let digest = writer.digest();
    let mut file = buffer.into_inner()?;
    file.rewind()?;
    Ok((file, changes, digest))
}

pub(super) fn execute(
    store: &Store,
    image: &mut Image,
    runs: &[Run],
    mut completed: impl FnMut(&mut Image, &Run, Layer) -> Result<()>,
) -> Result<()> {
    batch(store, image, runs, true, |image, run, layer, _| {
        completed(image, run, layer)
    })
}

pub(crate) fn batch(
    store: &Store,
    image: &mut Image,
    runs: &[Run],
    no_cache: bool,
    mut completed: impl FnMut(&mut Image, &Run, Layer, bool) -> Result<()>,
) -> Result<()> {
    let mut state = ROOT
        .lock()
        .map_err(|_| anyhow::anyhow!("pod root poisoned"))?;
    std::thread::scope(|scope| {
        let mut pending: Option<std::thread::ScopedJoinHandle<'_, Result<Layer>>> = None;
        let mut pending_diff = None;
        for (i, run) in runs.iter().enumerate() {
            // RUN keys depend on diff IDs. The frozen tar supplies that ID
            // before the compressed blob is ready, so a hit never runs twice.
            let cached = if no_cache {
                None
            } else {
                let mut key_image = image.clone();
                if let Some(diff) = pending_diff.take() {
                    key_image.config["rootfs"]["diff_ids"]
                        .as_array_mut()
                        .context("missing diff IDs")?
                        .push(serde_json::Value::String(diff));
                }
                store.cached_step(&run.cache_key(&key_image)?)?
            };
            let items = if cached.is_none() {
                state.command(store, image, run)?
            } else {
                Vec::new()
            };
            if let Some(task) = pending.take() {
                let layer = task
                    .join()
                    .map_err(|_| anyhow::anyhow!("pod compressor panicked"))??;
                state.layers.push(layer.blob.clone());
                completed(image, &runs[i - 1], layer, false)?;
            }
            if let Some(layer) = cached {
                completed(image, run, layer, true)?;
                continue;
            }
            let payload = Item::payload(&items);
            if i + 1 < runs.len() && payload >= 256 * 1024 && run.gzip_level.is_some() {
                let (mut file, changes, digest) = freeze(store, items)?;
                pending_diff = Some(digest);
                pending = Some(scope.spawn(move || {
                    let _elapsed = crate::timing::start("background RUN compression");
                    let layer = store.encode_layer(run.gzip_level, payload, |sink| {
                        io::copy(&mut file, sink)?;
                        Ok(())
                    })?;
                    changes.publish(store, &layer.blob)?;
                    Ok(layer)
                }));
            } else {
                let layer = linux::commit(store, items, run)?;
                state.layers.push(layer.blob.clone());
                completed(image, run, layer, false)?;
            }
        }
        Ok(())
    })
}

// Gzip ISIZE is modulo 4 GiB. This is a capacity estimate, not a quota.
// `staged` bytes of these layers are already on the root filesystem.
fn check_space(store: &Store, layers: &[crate::store::Descriptor], staged: u64) -> Result<()> {
    use std::os::unix::fs::FileExt;
    let stat = nix::sys::statvfs::statvfs("/")?;
    let available = stat
        .blocks_available()
        .saturating_mul(stat.fragment_size())
        .saturating_add(staged);
    let mut estimate = 0u64;
    for layer in layers {
        let size = if layer.media_type.ends_with("gzip") && layer.size >= 4 {
            let mut size = [0; 4];
            fs::File::open(store.path(layer)?)?.read_exact_at(&mut size, layer.size - 4)?;
            u64::from(u32::from_le_bytes(size))
        } else {
            layer.size
        };
        estimate = estimate.saturating_add(size);
    }
    ensure!(
        estimate <= available,
        "insufficient pod storage: estimated {estimate} bytes, {available} available"
    );
    Ok(())
}

impl State {
    fn command(&mut self, store: &Store, image: &Image, run: &Run) -> Result<Vec<Item>> {
        // Only a miss reaches this point. Start the shared decode of large
        // layers now, then fetch whatever is still remote in parallel.
        if self.layers.is_empty() {
            rootfs::pod::defer(store, image, true);
        }
        rootfs::pod::wait(store, image);
        super::materialize(store, image, std::slice::from_ref(run))?;
        let root = Path::new("/");
        let excluded = exclusions(store)?;
        if self.lock.is_none() {
            let lock = fs::File::open(root)?;
            lock.try_lock().context("another pod build owns /")?;
            self.lock = Some(lock);
        }
        let layers = image.layers.clone();
        let common = self
            .layers
            .iter()
            .zip(&layers)
            .take_while(|(a, b)| a.digest == b.digest)
            .count();
        let before = if common == layers.len()
            && common == self.layers.len()
            && let Some(state) = self.before.take()
        {
            state
        } else {
            let delta = self.before.take().is_some()
                && common > 0
                && (common == self.layers.len()
                    || rootfs::rollback(store, image, common, &self.layers[common..], &excluded)?);
            let _timer = crate::timing::start(if delta {
                "pod delta and baseline"
            } else {
                "pod extract and baseline"
            });
            if !delta {
                rootfs::remove_filtered(root, Path::new(""), &excluded)?;
            }
            let start = if delta { common } else { 0 };
            let staged = if delta {
                rootfs::pod::unstage();
                0
            } else {
                rootfs::pod::defer(store, image, true);
                rootfs::pod::wait(store, image);
                rootfs::pod::reserve(image)
            };
            check_space(store, &layers[start..], staged)?;
            if !delta && let Some(state) = rootfs::pod::install(store, image, &excluded)? {
                state
            } else {
                rootfs::pod::unstage();
                for (i, layer) in layers.iter().enumerate().skip(start) {
                    rootfs::extract_pod(store, layer, &excluded, i == 0)
                        .with_context(|| format!("extracting {}", layer.digest))?;
                }
                Snapshot::baseline(root, &excluded)?
            }
        };
        // The command can reach /flashbake: a `find / -exec chmod` would change
        // files waiting there for another stage.
        rootfs::pod::unstage();
        // Splitting links before the RUN would also change what it sees
        // (link counts, `cp -a`, `tar`), so keep them and warn instead.
        let shared = before.hardlink_groups();
        let mut before = before;
        let (_, _, home, _) = linux::identity(root, &run.user)?;
        let cwd = rootfs::resolve(root, Path::new(&run.cwd))?;
        fs::create_dir_all(&cwd)?;
        // A separate supervisor owns only this RUN's children. It closes the
        // inherited log writers even when a daemon keeps stdout open.
        let mut cmd = Command::new("/proc/self/exe");
        cmd.env_clear()
            .envs(linux::environment(run, home))
            .args(["__pod_run", &run.user, &run.network])
            .arg(cwd)
            .args(&run.argv);
        let mut mounts = crate::mounts::linux::pod::Mounts::default();
        mounts.attach(store, run, &excluded, &mut cmd)?;
        let elapsed = crate::timing::start("pod command");
        let status = linux::logged(cmd, run, |mut c| Ok(c.spawn()?));
        drop(elapsed);
        for path in mounts.restore()? {
            before.restored(&path)?;
        }
        drop(mounts);
        let status = status?;
        ensure!(status.success(), "pod RUN exited with {status}");
        let scan = crate::timing::start("scan RUN changes");
        let (items, after) = before.pod_changes(root, &excluded)?;
        drop(scan);
        for group in shared {
            if let Some(item) = items.iter().find(|i| group.iter().any(|p| p == i.path())) {
                cli::status(format_args!(
                    "[flashbake] warning: /{} shares its inode with {} other paths, so pod mode changed all of them (BuildKit changes only the name written)",
                    item.path().display(),
                    group.len() - 1
                ));
            }
        }

        self.layers = layers;
        self.before = Some(after);
        Ok(items)
    }
}

pub(crate) fn supervise(args: &[String]) -> Result<()> {
    let [user, network, cwd, program, args @ ..] = args else {
        anyhow::bail!("missing pod command")
    };
    let (uid, gid, _, groups) = linux::identity(Path::new("/"), user)?;
    nix::sys::prctl::set_child_subreaper(true)?;
    let mut cmd = Command::new(program);
    cmd.args(args);
    let cwd = std::ffi::CString::new(cwd.as_bytes())?;
    if network == "none" {
        network::restrict()?;
    }
    // SAFETY: only credential and chdir syscalls run between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setgroups(groups.len(), groups.as_ptr()) != 0
                || libc::setgid(gid) != 0
                || libc::setuid(uid) != 0
                || libc::chdir(cwd.as_ptr()) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let status = cmd
        .status()
        .with_context(|| format!("starting {program}"))?;
    reap()?;
    ensure!(status.success(), "{program} exited with {status}");
    Ok(())
}

fn reap() -> Result<()> {
    // Kill only direct children. Their orphans are reparented to us on exit.
    for attempt in 0..200 {
        loop {
            match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
                Err(nix::errno::Errno::ECHILD) => return Ok(()),
                Ok(WaitStatus::StillAlive) => break,
                Ok(_) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let children =
            fs::read_to_string(format!("/proc/self/task/{}/children", std::process::id()))?;
        for child in children.split_whitespace() {
            let pid = Pid::from_raw(child.parse()?);
            if let Err(e) = kill(
                pid,
                if attempt < 5 {
                    Signal::SIGTERM
                } else {
                    Signal::SIGKILL
                },
            ) && e != nix::errno::Errno::ESRCH
            {
                return Err(e.into());
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    anyhow::bail!("failed to reap pod RUN descendants")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_host() {
        let overlay = "1 2 0:1 / / rw - overlay overlay rw";
        assert!(check(false, 0, "sh", overlay).is_err());
        assert!(check(true, 1000, "sh", overlay).is_err());
        for name in ["systemd", "init"] {
            assert!(check(true, 0, name, overlay).is_err());
        }
        assert!(check(true, 0, "sh", "1 2 0:1 / / rw - ext4 /dev/sda rw").is_err());
        assert!(
            check(
                true,
                0,
                "sh",
                &format!("{overlay}\n2 1 0:2 / /job\\040dir rw - tmpfs tmpfs rw")
            )
            .unwrap()
            .contains(&PathBuf::from("job dir"))
        );
    }
}
