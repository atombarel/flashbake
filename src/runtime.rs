//! Execute cache misses in a private Linux mount namespace. The builder never
//! evaluates a Dockerfile command with a host shell.
use crate::store::{Image, Layer, Store, key};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Serialize, Deserialize)]
pub struct Run {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: String,
    pub user: String,
    pub network: String,
    pub gzip_level: Option<u8>,
    pub mounts: Vec<crate::mounts::CacheMount>,
}

impl Run {
    pub fn execute(
        self,
        executor: &Executor,
        store: &Store,
        image: &Image,
        base_layers: usize,
        no_cache: bool,
    ) -> Result<(Layer, bool)> {
        ensure!(
            matches!(self.network.as_str(), "default" | "none" | "host"),
            "invalid network {}",
            self.network
        );
        ensure!(
            image.config["architecture"] == crate::registry::arch(None)?,
            "RUN for a foreign architecture needs BuildKit and emulation"
        );
        let id = key((
            "run-v3",
            &self,
            &image.config["rootfs"],
            &image.config["architecture"],
        ))?;
        if !no_cache && let Some(layer) = store.cached_step(&id)? {
            return Ok((layer, true));
        }
        let _elapsed = crate::timing::start("RUN miss");
        let layer = executor
            .launch(store, image, &self, base_layers)
            .context("executing RUN")?;
        store.remember(&id, &layer)?;
        Ok((layer, false))
    }
}

/// A lazy private worker reused across build steps. During base extraction
/// a second worker may prepare independent persistent layers in parallel.
#[derive(Default)]
pub struct Executor {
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
        if crate::rootfs::needs_index(store, image)? {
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
                .filter(|layer| seen.insert(&layer.digest))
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
                    let id = crate::store::hex_digest(&layer.digest)?;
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
        store::{Descriptor, hex_digest},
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
        extract(store, d, tmp.path(), true)?;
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
        let id = hex_digest(&d.digest)?;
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
            extract(store, d, tmp.path(), true).with_context(|| {
                format!("unpacking {} (check subordinate UID/GID ranges)", d.digest)
            })?;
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
                MsFlags::MS_NODEV | MsFlags::MS_NOSUID,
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
            let path = lower.join(rel);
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

    fn identity(root: &Path, user: &str) -> Result<(u32, u32, String)> {
        if user.is_empty() {
            return Ok((0, 0, "/root".into()));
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
        Ok((
            uid,
            gid,
            record
                .get(5)
                .cloned()
                .unwrap_or_else(|| if uid == 0 { "/root".into() } else { "/".into() }),
        ))
    }

    fn spec(root: &Path, dir: &Path, run: &Run) -> Result<Value> {
        let (uid, gid, home) = identity(root, &run.user)?;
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
        let caps = if uid == 0 {
            vec![
                "CAP_CHOWN",
                "CAP_DAC_OVERRIDE",
                "CAP_FOWNER",
                "CAP_FSETID",
                "CAP_KILL",
                "CAP_SETGID",
                "CAP_SETUID",
                "CAP_SETPCAP",
                "CAP_NET_BIND_SERVICE",
                "CAP_SYS_CHROOT",
                "CAP_SETFCAP",
                "CAP_AUDIT_WRITE",
            ]
        } else {
            vec![]
        };
        let mut mounts = vec![
            json!({"destination":"/proc","type":"proc","source":"proc","options":["nosuid","noexec","nodev"]}),
            json!({"destination":"/dev","type":"tmpfs","source":"tmpfs","options":["nosuid","mode=755","size=65536k"]}),
            json!({"destination":"/dev/pts","type":"devpts","source":"devpts","options":["nosuid","noexec","newinstance","ptmxmode=0666","mode=0620"]}),
            json!({"destination":"/dev/shm","type":"tmpfs","source":"shm","options":["nosuid","nodev","noexec","mode=1777","size=65536k"]}),
        ];
        for (name, bytes) in [
            (
                "hosts",
                b"127.0.0.1 localhost buildkitsandbox\n::1 localhost\n".to_vec(),
            ),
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
        Ok(json!({
            "ociVersion":"1.0.2","hostname":"buildkitsandbox",
            "root":{"path":"rootfs","readonly":false},
            "process":{"terminal":false,"args":run.argv,"env":env,"cwd":run.cwd,
                "user":{"uid":uid,"gid":gid},"noNewPrivileges":true,
                "capabilities":{"bounding":caps,"effective":caps,"permitted":caps}},
            "mounts":mounts,
            "linux":{"namespaces":namespaces,
                "maskedPaths":["/proc/acpi","/proc/asound","/proc/kcore","/proc/keys","/proc/latency_stats","/proc/timer_list","/proc/timer_stats","/proc/sched_debug","/proc/scsi","/sys/firmware"],
                "readonlyPaths":["/proc/bus","/proc/fs","/proc/irq","/proc/sys","/proc/sysrq-trigger"]}
        }))
    }

    fn diff(store: &Store, upper: &Path, lowers: &[PathBuf], run: &Run) -> Result<Layer> {
        store.make_layer(run.gzip_level, |tar| {
            for entry in WalkDir::new(upper)
                .min_depth(1)
                .sort_by_file_name()
                .follow_links(false)
            {
                let entry = entry?;
                let src = entry.path();
                let rel = src.strip_prefix(upper)?;
                if run
                    .mounts
                    .iter()
                    .any(|m| rel.starts_with(m.target.trim_start_matches('/')))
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
                Item::from_disk(src, rel.to_owned(), None, None)?.append(tar)?;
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
        let id = hex_digest(&d.digest)?;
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

    fn step(
        store: &Store,
        dir: &Path,
        image: &Image,
        run: &Run,
        snapshots: &Snapshots<'_>,
    ) -> Result<Layer> {
        // Remove OverlayFS workdirs and subordinate-owned files before leaving the namespace.
        let scratch = tempfile::tempdir_in(dir)?;
        let dir = scratch.path();
        let prepare = crate::timing::start("prepare rootfs");
        let root = overlay(store, image, dir, snapshots)?;
        let mut config = spec(&root.0, dir, run)?;
        let _locks = crate::mounts::attach(store, &root.0, &run.mounts, &mut config)?;
        fs::write(dir.join("config.json"), serde_json::to_vec(&config)?)?;
        drop(prepare);
        let command = crate::timing::start("crun");
        // crun may change ownership of the container's stdio descriptors to
        // its USER. Never pass a caller's redirected file through to crun.
        let (mut logs, output) = std::io::pipe()?;
        let mut process = Command::new("crun")
            .arg("--root")
            .arg(dir.join("runtime"))
            .arg("--cgroup-manager=disabled")
            .args(["run", "--bundle"])
            .arg(dir)
            .arg("step")
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            // stdout may already be carrying a binary layer or an image ID.
            .stdout(output.try_clone()?)
            .stderr(output)
            .spawn()
            .context("install crun to execute RUN")?;
        let copy = std::io::copy(&mut logs, &mut std::io::stderr().lock());
        drop(logs);
        let status = process.wait()?;
        copy.context("forwarding RUN logs")?;
        drop(command);
        let detach = crate::timing::start("unmount rootfs");
        let lowers = root.1.clone();
        drop(root);
        drop(detach);
        if !status.success() {
            bail!("container command exited with {status}")
        }
        let _elapsed = crate::timing::start("commit RUN layer");
        let layer = diff(store, &dir.join("upper"), &lowers, run)?;
        scratch.close()?;
        Ok(layer)
    }
}
#[cfg(target_os = "linux")]
pub use linux::worker;
