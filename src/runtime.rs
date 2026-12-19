//! Execute cache misses in a private Linux mount namespace. The builder never
//! evaluates a Dockerfile command with a host shell.
#[cfg(target_os = "linux")]
mod devices;
pub mod remote;
use crate::store::{Image, Layer, Store, key};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SCRIPT: &str = "/dev/.flashbake-script";

#[derive(Serialize, Deserialize)]
pub struct Run {
    pub argv: Vec<String>,
    pub script: Option<String>,
    pub env: BTreeMap<String, String>,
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
    pub fn execute(
        mut self,
        executor: &Executor,
        store: &Store,
        image: &Image,
        base_layers: usize,
        no_cache: bool,
        opts: &crate::cli::Build,
    ) -> Result<(Layer, bool)> {
        ensure!(
            matches!(self.network.as_str(), "default" | "none" | "host"),
            "invalid network {}",
            self.network
        );
        ensure!(
            image.config["os"] == "linux",
            "RUN requires a Linux image and a Linux worker"
        );
        let id = key((
            "run-v6",
            &self.argv,
            &self.script,
            &self.env,
            &self.cwd,
            &self.user,
            &self.network,
            self.gzip_level,
            &self.mounts,
            &self.resources,
            &image.config["rootfs"],
            crate::platform::Platform::from_config(&image.config, None)?,
        ))?;
        self.inputs = crate::mounts::Inputs::load(opts, &self.mounts)?;
        // Proxy arguments become regular, cache-affecting ARGs only when
        // explicitly declared in the recipe. ENV always takes precedence.
        for (k, v) in opts.args() {
            if matches!(
                k.to_ascii_uppercase().as_str(),
                "HTTP_PROXY" | "HTTPS_PROXY" | "NO_PROXY" | "FTP_PROXY" | "ALL_PROXY"
            ) {
                self.env.entry(k).or_insert(v);
            }
        }
        let event = (opts.progress == "rawjson").then(|| {
            let vertex = format!("sha256:{id}");
            self.log_vertex = Some(vertex.clone());
            let name = format!("RUN {}", self.argv.join(" "));
            let started = jiff::Timestamp::now().to_string();
            if !opts.quiet {
                crate::cli::vertex(&vertex, &name, &started, false, None);
            }
            (vertex, name, started)
        });
        let result = (|| -> Result<_> {
            if !no_cache && let Some(layer) = store.cached_step(&id)? {
                return Ok((layer, true));
            }
            let _elapsed = crate::timing::start("RUN miss");
            let layer = if remote::enabled() {
                executor.remote_run(store, image, &self, base_layers)
            } else {
                executor.launch(store, image, &self, base_layers)
            }
            .context("executing RUN")?;
            store.remember(&id, &layer)?;
            Ok((layer, false))
        })();
        if let Some((vertex, name, started)) = event
            && !opts.quiet
        {
            let action = match &result {
                Ok((_, true)) => "CACHED",
                Ok(_) => "BUILT",
                Err(_) => "ERROR",
            };
            let error = result.as_ref().err().map(|e| format!("{e:#}"));
            crate::cli::vertex(
                &vertex,
                &format!("[flashbake] {action} {name}"),
                &started,
                true,
                error.as_deref(),
            );
        }
        result
    }
}

/// A lazy private worker reused across build steps. During base extraction
/// a second worker may prepare independent persistent layers in parallel.
#[derive(Default)]
pub struct Executor {
    remote: std::cell::RefCell<Option<remote::Connection>>,
    #[cfg(target_os = "linux")]
    worker: std::cell::RefCell<Option<Session>>,
}

impl Executor {
    #[cfg(not(target_os = "linux"))]
    fn launch(&self, _: &Store, _: &Image, _: &Run, _: usize) -> Result<Layer> {
        anyhow::bail!("RUN requires Linux or a BuildKit endpoint (BUILDKIT_HOST)")
    }

    #[cfg(target_os = "linux")]
    fn launch(&self, store: &Store, image: &Image, run: &Run, base_layers: usize) -> Result<Layer> {
        self.request(store, image, Some(run), base_layers)?
            .context("missing RUN layer")
    }

    #[cfg(target_os = "linux")]
    pub fn prepare(&self, store: &Store, image: &Image, base_layers: usize) -> Result<()> {
        if !remote::enabled() && crate::rootfs::needs_index(store, image)? {
            self.request(store, image, None, base_layers)?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn unpack(&self, store: &Store, image: &Image) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        self.unpack_layers(
            store,
            image
                .layers
                .iter()
                .filter(|layer| seen.insert((&layer.digest, layer.estargz())))
                .map(Ok),
        )?;
        if crate::rootfs::needs_index(store, image)? {
            crate::rootfs::Catalog::load(store, image)?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn unpack_layers<'a>(
        &self,
        store: &Store,
        layers: impl Iterator<Item = Result<&'a crate::store::Descriptor>> + Send,
    ) -> Result<()> {
        // Only descriptors cross the queue. Each worker reads the published
        // blob in its own user namespace and atomically installs its snapshot.
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        };
        let mut missing = layers.filter_map(|result| {
            result
                .and_then(|layer| {
                    let id = layer.snapshot_id()?;
                    Ok((!store.root.join("snapshots").join(id).is_dir()).then_some(layer))
                })
                .transpose()
        });
        let Some(first) = missing.next().transpose()? else {
            return Ok(());
        };
        let pending = Mutex::new(missing.fuse());
        let stopped = AtomicBool::new(false);
        let next = || pending.lock().unwrap().next().transpose();
        let consume = |executor: &Executor, mut layer| -> Result<()> {
            while let Some(d) = layer {
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                executor
                    .unpack_layer(store, d)
                    .inspect_err(|_| stopped.store(true, Ordering::Relaxed))?;
                layer = next()?;
            }
            Ok(())
        };
        std::thread::scope(|scope| {
            let helper = scope.spawn(|| consume(&Executor::default(), next()?));
            let result = consume(self, Some(first));
            let other = helper
                .join()
                .map_err(|_| anyhow::anyhow!("layer extraction failed"))?;
            result.and(other)
        })
    }

    #[cfg(target_os = "linux")]
    fn unpack_layer(&self, store: &Store, d: &crate::store::Descriptor) -> Result<()> {
        let mut session = self.session(store)?;
        session.send(&serde_json::json!({"unpack": d}))?;
        session
            .reply::<()>()
            .with_context(|| format!("extracting {}", d.digest))
    }

    #[cfg(target_os = "linux")]
    fn request(
        &self,
        store: &Store,
        image: &Image,
        run: Option<&Run>,
        base_layers: usize,
    ) -> Result<Option<Layer>> {
        let mut session = self.session(store)?;
        session.send(&(image, run, base_layers))?;
        session.reply()
    }

    #[cfg(target_os = "linux")]
    fn session(&self, store: &Store) -> Result<std::cell::RefMut<'_, Session>> {
        let mut slot = self.worker.borrow_mut();
        if slot.is_none() {
            *slot = Some(start(store)?);
        }
        Ok(std::cell::RefMut::map(slot, |s| s.as_mut().unwrap()))
    }

    /// Docker's archive can list blobs before their manifest. Only speculate on
    /// large gzip streams in stages with RUN, never on a metadata-only build.
    #[cfg(target_os = "linux")]
    pub fn stream_blob(
        &self,
        store: &Store,
        d: &crate::store::Descriptor,
        src: &mut dyn std::io::Read,
        dest: &mut crate::store::BlobWriter,
    ) -> Result<()> {
        use std::io::{Read, Write};
        if d.size < 1024 * 1024 {
            std::io::copy(src, dest)?;
            return Ok(());
        }
        let mut magic = [0; 2];
        src.read_exact(&mut magic)?;
        let mut reader = magic.as_slice().chain(src);
        if magic != [0x1f, 0x8b] {
            std::io::copy(&mut reader, dest)?;
            return Ok(());
        }
        let mut session = self.session(store)?;
        session.send(d)?;
        if !session.reply::<bool>()? {
            std::io::copy(&mut reader, dest)?;
            return Ok(());
        }
        let pipe = session.input()?;
        // A larger pipe absorbs short bursts of filesystem work in the
        // extractor. The kernel's default still works on restricted systems.
        let _ = nix::fcntl::fcntl(&*pipe, nix::fcntl::F_SETPIPE_SZ(1024 * 1024));
        std::thread::scope(|scope| -> Result<()> {
            // Docker exports in bursts. Keep the socket draining while the
            // extractor creates directories and files. Up to 8 MiB in flight.
            let (send, receive) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);
            let writer = scope.spawn(|| -> std::io::Result<()> {
                for block in receive {
                    pipe.write_all(&block)?;
                }
                Ok(())
            });
            let mut left = d.size;
            while left > 0 {
                let mut buf = vec![0; left.min(128 * 1024) as usize];
                reader.read_exact(&mut buf)?;
                dest.write_all(&buf)?;
                left -= buf.len() as u64;
                send.send(buf)
                    .map_err(|_| anyhow::anyhow!("Docker stream worker stopped"))?;
            }
            drop(send);
            writer
                .join()
                .map_err(|_| anyhow::anyhow!("Docker stream writer failed"))??;
            Ok(())
        })?;
        let valid = dest.digest() == d.digest;
        pipe.write_all(&[u8::from(valid)])?;
        ensure!(valid, "corrupt Docker layer {}", d.digest);
        session.reply()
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
    _temp: tempfile::TempDir,
}

#[cfg(target_os = "linux")]
impl Drop for Session {
    fn drop(&mut self) {
        drop(self.process.stdin.take());
        let _ = self.process.wait();
    }
}

#[cfg(target_os = "linux")]
fn start(store: &Store) -> Result<Session> {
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
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("install util-linux with unshare and uidmap")?;
    let output = std::io::BufReader::new(process.stdout.take().context("missing worker stdout")?);
    Ok(Session {
        process,
        output,
        _temp: temp,
    })
}

#[cfg(target_os = "linux")]
mod memory;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::{
        context::Item,
        rootfs::{extract, resolve},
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
    }

    impl Snapshots<'_> {
        fn get(&self, store: &Store, index: usize, d: &Descriptor) -> Result<PathBuf> {
            let memory = self.ephemeral.filter(|_| index >= self.base_layers);
            snapshot(store, d, memory)
        }
    }

    fn snapshot(store: &Store, d: &Descriptor, memory: Option<&Path>) -> Result<PathBuf> {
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

    /// The merged root and its read-only layers, topmost first.
    struct Mounted(PathBuf, Vec<PathBuf>);
    impl Drop for Mounted {
        fn drop(&mut self) {
            let _ = umount2(&self.0, MntFlags::MNT_DETACH);
        }
    }

    fn overlay(
        store: &Store,
        image: &Image,
        dir: &Path,
        snapshots: &Snapshots<'_>,
        nosuid: bool,
    ) -> Result<Mounted> {
        let root = dir.join("rootfs");
        for name in ["rootfs", "upper", "overlay-work", "runtime", "empty"] {
            fs::create_dir(dir.join(name))?;
        }
        let mut lower = Vec::new();
        let mut seen = HashSet::new();
        for (i, d) in image.layers.iter().enumerate().rev() {
            // Repeated empty RUN layers, for instance, have the same digest.
            if seen.insert(&d.digest) {
                lower.push(snapshots.get(store, i, d)?);
            }
        }
        if lower.is_empty() {
            lower.push(dir.join("empty"));
        }
        // The mount(2) options buffer is limited to one page. Give long
        // lowerdir lists short, private aliases in this worker's bundle.
        let short = lower.iter().map(|p| p.as_os_str().len() + 1).sum::<usize>() > 3500
            || dir.to_string_lossy().contains([',', ':', '\\']);
        let mut names = Vec::with_capacity(lower.len());
        let lowers = lower.clone();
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
        // Each writable tree is private to one RUN, never reused after a
        // crash. Only its committed OCI layer is retained. A regular overlay
        // remains available for older kernels and workloads needing sync.
        let result = if std::env::var("FLASHBAKE_SYNC_OVERLAY").as_deref() == Ok("1") {
            mount_overlay(&opts)
        } else {
            mount_overlay(&format!("{opts},volatile")).or_else(|_| mount_overlay(&opts))
        };
        std::env::set_current_dir(previous)?;
        result.context(
            "mounting rootless OverlayFS (kernel and filesystem must support user namespaces)",
        )?;
        Ok(Mounted(root, lowers))
    }

    /// The lower file a RUN saw at `rel`, honouring whiteouts and opaque
    /// directories of the extracted snapshots.
    fn visible_lower(lowers: &[PathBuf], rel: &Path) -> Option<PathBuf> {
        for lower in lowers {
            let path = crate::rootfs::checked_path(lower, rel).ok()?;
            if let Ok(meta) = fs::symlink_metadata(&path) {
                let whiteout = meta.is_file()
                    && xattr::get(&path, "user.overlay.whiteout").ok()?.as_deref() == Some(b"y");
                return (!whiteout).then_some(path);
            }
            let mut dir = lower.clone();
            for part in rel.parent()?.components() {
                dir.push(part);
                match fs::symlink_metadata(&dir) {
                    Ok(m) if m.is_dir() => {
                        if xattr::get(&dir, "user.overlay.opaque").ok()?.as_deref() == Some(b"y") {
                            return None;
                        }
                    }
                    Ok(_) => return None,
                    Err(_) => break,
                }
            }
        }
        None
    }

    /// OverlayFS copies a file up when it is opened for writing, even if
    /// nothing changes (`useradd` and /etc/.pwd.lock). BuildKit's differ omits
    /// such files, so a drop-in replacement must too.
    fn unchanged_copy_up(lowers: &[PathBuf], rel: &Path, src: &Path, meta: &fs::Metadata) -> bool {
        let Some(lower) = visible_lower(lowers, rel) else {
            return false;
        };
        let Ok(old) = fs::symlink_metadata(&lower) else {
            return false;
        };
        if !old.is_file()
            || meta.nlink() > 1
            || old.nlink() > 1
            || !matches!((crate::metadata::attributes(&lower), crate::metadata::attributes(src)), (Ok(a),Ok(b)) if a == b)
            || (
                old.len(),
                old.mode(),
                old.uid(),
                old.gid(),
                old.mtime(),
                old.mtime_nsec(),
            ) != (
                meta.len(),
                meta.mode(),
                meta.uid(),
                meta.gid(),
                meta.mtime(),
                meta.mtime_nsec(),
            )
        {
            return false;
        }
        same_contents(&lower, src).unwrap_or(false)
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

    fn identity(root: &Path, user: &str) -> Result<(u32, u32, String, Vec<u32>)> {
        if user.is_empty() {
            return Ok((0, 0, "/root".into(), vec![]));
        }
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
        let mut additional = Vec::new();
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
                        && id != gid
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

    fn spec(root: &Path, dir: &Path, run: &Run) -> Result<Value> {
        let (uid, gid, home, additional) = identity(root, &run.user)?;
        let policy = &run.resources;
        let mut env = run.env.clone();
        env.entry("HOME".into()).or_insert(home);
        env.entry("PATH".into())
            .or_insert("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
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
        let mut allowed = Cap::CHOWN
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
                | Cap::NET_RAW
                | Cap::SYS_PTRACE
                | Cap::MKNOD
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
            let sys = dir.join("sys");
            fs::create_dir(&sys)?;
            mounts.push(json!({"destination":"/sys","type":"bind","source":sys,"options":["bind","ro","nodev","nosuid","noexec"]}));
            for sub in ["devices", "class", "bus", "block", "module"] {
                let path = format!("/sys/{sub}");
                if Path::new(&path).is_dir() {
                    fs::create_dir(sys.join(sub))?;
                    mounts.push(json!({"destination":path,"type":"bind","source":path,"options":["bind","ro","nodev","nosuid","noexec"]}));
                }
            }
        }
        for (name, bytes) in [
            ("hosts", policy.hosts_file()?),
            ("hostname", b"buildkitsandbox\n".to_vec()),
            (
                "resolv.conf",
                if run.network == "none" {
                    Vec::new()
                } else {
                    fs::read("/etc/resolv.conf")?
                },
            ),
        ] {
            let path = dir.join(name);
            fs::write(&path, bytes)?;
            mounts.push(json!({"destination":format!("/etc/{name}"),"type":"bind","source":path,"options":["bind","ro","nodev","nosuid","noexec"]}));
        }
        if let Some(script) = &run.script {
            let path = dir.join("script");
            fs::write(&path, script)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o444))?;
            mounts.push(json!({"destination":SCRIPT,"type":"bind","source":path,
                "options":["bind","ro","nodev","nosuid","noexec"]}));
        }
        let mut config = json!({
            "ociVersion":"1.0.2","hostname":"buildkitsandbox",
            "root":{"path":"rootfs","readonly":false},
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

    fn diff(
        store: &Store,
        upper: &Path,
        lowers: &[PathBuf],
        run: &Run,
        excluded: &[PathBuf],
    ) -> Result<Layer> {
        store.make_layer(run.gzip_level, |tar| {
            let mut links = crate::context::Hardlinks::new();
            for entry in WalkDir::new(upper)
                .min_depth(1)
                .sort_by_file_name()
                .follow_links(false)
            {
                let entry = entry?;
                let src = entry.path();
                let rel = src.strip_prefix(upper)?;
                if excluded.iter().any(|target| rel.starts_with(target))
                    || rel.starts_with("sys")
                    || rel.starts_with("dev")
                    || rel.starts_with("proc")
                    || matches!(
                        rel.to_str(),
                        Some("etc/resolv.conf" | "etc/hosts" | "etc/hostname")
                    )
                {
                    continue;
                }
                let meta = fs::symlink_metadata(src)?;
                if meta.is_dir()
                    && excluded.iter().any(|target| target.starts_with(rel))
                    && visible_lower(lowers, rel).is_none()
                {
                    // crun creates missing ancestors for mount points. Descend
                    // so genuine writes next to a mount are still included.
                    continue;
                }
                if meta.file_type().is_char_device() && meta.rdev() == 0 {
                    let mut name = std::ffi::OsString::from(".wh.");
                    name.push(entry.file_name());
                    Item::whiteout(rel.with_file_name(name)).append(tar)?;
                    continue;
                }
                ensure!(
                    !entry.file_name().as_encoded_bytes().starts_with(b".wh."),
                    "reserved OCI whiteout name"
                );
                if meta.file_type().is_socket()
                    || (meta.is_file() && unchanged_copy_up(lowers, rel, src, &meta))
                {
                    continue;
                }
                let mut item = Item::from_disk(src, rel.to_owned(), None, None)?;
                item.deduplicate(&mut links);
                item.append(tar)?;
                if meta.is_dir() && xattr::get(src, "user.overlay.opaque")?.as_deref() == Some(b"y")
                {
                    Item::whiteout(rel.join(".wh..wh..opq")).append(tar)?;
                }
            }
            Ok(())
        })
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Request {
        Unpack { unpack: Descriptor },
        Stream(Descriptor),
        Execute(Box<(Image, Option<Run>, usize)>),
    }

    fn receive_layer(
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
        if crate::rootfs::stream_gzip(store, d, temp.path(), input).is_ok() {
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))?;
            fs::rename(temp.path(), root.join(id))?;
        }
        writeln!(out, "null")?;
        out.flush()?;
        Ok(())
    }

    pub fn worker(dir: &Path) -> Result<()> {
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
        let budget = super::memory::budget_mib()?;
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
            Some(Mounted(ephemeral, Vec::new()))
        } else {
            None
        };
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
            let (image, run, base_layers) = match serde_json::from_slice(&line)? {
                Request::Execute(step) => *step,
                Request::Unpack { unpack } => {
                    snapshot(&store, &unpack, None)?;
                    writeln!(out, "null")?;
                    out.flush()?;
                    continue;
                }
                Request::Stream(d) => {
                    receive_layer(&store, &d, ephemeral, &mut input, &mut out)?;
                    continue;
                }
            };
            let snapshots = Snapshots {
                base_layers,
                ephemeral,
            };
            let layer = if let Some(run) = run {
                Some(step(&store, dir, &image, &run, &snapshots)?)
            } else {
                for (i, d) in image.layers.iter().enumerate() {
                    snapshots.get(&store, i, d)?;
                }
                None
            };
            writeln!(out, "{}", serde_json::to_string(&layer)?)?;
            out.flush()?;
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

    fn step(
        store: &Store,
        dir: &Path,
        image: &Image,
        run: &Run,
        snapshots: &Snapshots<'_>,
    ) -> Result<Layer> {
        // Remove OverlayFS workdirs and subordinate-owned files before leaving the namespace.
        let mut scratch = tempfile::tempdir_in(dir)?;
        let prepare = crate::timing::start("prepare rootfs");
        let mount_root = |dir: &Path| {
            overlay(
                store,
                image,
                dir,
                snapshots,
                run.resources.no_new_privileges,
            )
        };
        let root = match mount_root(scratch.path()) {
            Ok(root) => root,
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
                scratch = tempfile::tempdir_in(snapshots.ephemeral.unwrap())?;
                mount_root(scratch.path()).context(e)?
            }
            Err(e) => return Err(e),
        };
        let dir = scratch.path();
        let mut config = spec(&root.0, dir, run)?;
        let private = dir.join("private");
        fs::create_dir(&private)?;
        // Keep secrets, SSH forwarding sockets and the OCI environment off
        // disk, even if a worker is killed before its scratch directory closes.
        let sensitive = run.mounts.iter().any(|m| {
            matches!(
                m.kind,
                crate::mounts::Kind::Secret | crate::mounts::Kind::Ssh
            )
        }) || run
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
            Some(Mounted(private.clone(), Vec::new()))
        } else {
            None
        };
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
        // crun may change ownership of the container's stdio descriptors to
        // its USER. Never pass a caller's redirected file through to crun.
        let (mut logs, output) = std::io::pipe()?;
        let (errors, stderr) = if let Some(vertex) = run.log_vertex.as_deref() {
            let (errors, writer) = std::io::pipe()?;
            (Some((errors, vertex)), writer)
        } else {
            (None, output.try_clone()?)
        };
        let mut process = Command::new("crun")
            .arg("--root")
            .arg(dir.join("runtime"))
            .arg(if run.resources.cgroups.is_empty() {
                "--cgroup-manager=disabled"
            } else {
                "--cgroup-manager=cgroupfs"
            })
            .args(["run", "--config"])
            .arg(&config_path)
            .arg("--bundle")
            .arg(dir)
            .arg("step")
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            // stdout may already be carrying a binary layer or an image ID.
            .stdout(output)
            .stderr(stderr)
            .spawn()
            .context("install crun to execute RUN")?;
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
        drop(command);
        let detach = crate::timing::start("unmount rootfs");
        drop(attached);
        drop(private_mount);
        let lowers = root.1.clone();
        drop(root);
        drop(detach);
        if !status.success() {
            bail!("container command exited with {status}")
        }
        let _elapsed = crate::timing::start("commit RUN layer");
        let layer = diff(store, &dir.join("upper"), &lowers, run, &excluded)?;
        scratch.close()?;
        Ok(layer)
    }
}
#[cfg(target_os = "linux")]
pub use linux::worker;
