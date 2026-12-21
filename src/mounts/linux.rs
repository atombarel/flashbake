use super::{Inputs, Kind, Mount, Sharing, target};
use crate::{
    rootfs::resolve,
    store::{Store, hash},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File, TryLockError},
    io,
    net::Shutdown,
    os::unix::{
        fs::{FileTypeExt, PermissionsExt, chown},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

/// Locks, private agents and socket forwarders live exactly as long as crun.
#[derive(Default)]
pub struct Attached {
    locks: Vec<File>,
    agents: Vec<Child>,
    stop: Arc<AtomicBool>,
    threads: Vec<thread::JoinHandle<()>>,
    pub excluded: Vec<PathBuf>,
}

impl Drop for Attached {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        for mut agent in self.agents.drain(..) {
            let _ = agent.kill();
            let _ = agent.wait();
        }
    }
}

fn permissions(path: &Path, m: &Mount) -> Result<()> {
    chown(path, Some(m.uid), Some(m.gid))?;
    fs::set_permissions(path, fs::Permissions::from_mode(m.mode))?;
    Ok(())
}

fn lock(dir: &Path) -> Result<File> {
    fs::create_dir_all(dir)?;
    Ok(File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("lock"))?)
}

fn acquire(root: &Path, mode: Sharing) -> Result<(File, PathBuf)> {
    if mode == Sharing::Private {
        // Reuse a previous writer's cache when idle. Simultaneous writers
        // get separate persistent directories, never a shared writable tree.
        for n in 0.. {
            let path = root.join(format!("private-{n}"));
            let file = lock(&path)?;
            match file.try_lock() {
                Ok(()) => return Ok((file, path)),
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }
    let file = lock(root)?;
    if mode == Sharing::Locked {
        file.lock()?;
    } else {
        file.lock_shared()?;
    }
    Ok((file, root.to_path_buf()))
}

fn materialize(store: &Store, m: &Mount, dest: &Path) -> Result<()> {
    let dir = tempfile::tempdir_in(dest.parent().context("missing mount parent")?)?;
    for layer in m.seed.as_ref().context("missing bind input")? {
        crate::rootfs::extract_mount(store, layer, dir.path())?;
    }
    let path = resolve(dir.path(), Path::new(&m.source))?;
    ensure!(path.exists(), "mount source {} was not found", m.source);
    ensure!(
        m.kind == Kind::Bind || path.is_dir(),
        "cache seed must be a directory"
    );
    if path == dir.path() {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    }
    fs::rename(path, dest)?;
    Ok(())
}

fn cachedir(store: &Store, dir: &Path, m: &Mount) -> Result<PathBuf> {
    let data = dir.join("data");
    if !data.is_dir() {
        let init = lock(&dir.join("initialize"))?;
        init.lock()?;
        if !data.is_dir() {
            let temp = tempfile::tempdir_in(dir)?;
            let path = temp.path().join("seed");
            if m.seed.is_some() {
                materialize(store, m, &path)?;
            } else {
                fs::create_dir(&path)?;
            }
            permissions(&path, m)?;
            fs::rename(path, &data)?;
        }
    }
    Ok(data)
}

fn set_env(config: &mut Value, key: &str, value: &str) -> Result<()> {
    ensure!(
        !value.contains('\0'),
        "secret environment value contains a NUL"
    );
    let list = config["process"]["env"]
        .as_array_mut()
        .context("invalid OCI env")?;
    list.retain(|v| {
        v.as_str()
            .and_then(|s| s.split_once('='))
            .is_none_or(|(name, _)| name != key)
    });
    list.push(json!(format!("{key}={value}")));
    Ok(())
}

fn bridge(client: UnixStream, upstream: PathBuf) -> io::Result<()> {
    let agent = UnixStream::connect(upstream)?;
    let (mut client_read, mut agent_write) = (client.try_clone()?, agent.try_clone()?);
    let helper = thread::spawn(move || {
        let _ = io::copy(&mut client_read, &mut agent_write);
        let _ = agent_write.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut &agent, &mut &client);
    let _ = client.shutdown(Shutdown::Both);
    let _ = helper.join();
    Ok(())
}

fn ssh(state: &mut Attached, paths: &[PathBuf], dst: &Path, m: &Mount) -> Result<()> {
    if paths.len() == 1 && paths[0].metadata()?.file_type().is_socket() {
        // Proxy instead of chmod/chown on a user's real SSH_AUTH_SOCK.
        // Avoid sun_path limits when the cache directory has a long name.
        use std::os::fd::AsRawFd;
        let dir = File::open(dst.parent().context("invalid SSH mount")?)?;
        let short = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
            .join(dst.file_name().unwrap());
        let listener = UnixListener::bind(short).context("creating SSH forwarding socket")?;
        listener.set_nonblocking(true)?;
        let upstream = paths[0].clone();
        let stop = state.stop.clone();
        state.threads.push(thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((socket, _)) => {
                        let path = upstream.clone();
                        thread::spawn(move || {
                            let _ = bridge(socket, path);
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10))
                    }
                    Err(_) => break,
                }
            }
        }));
    } else {
        ensure!(
            paths.iter().all(|p| p.is_file()),
            "SSH source must be an agent socket or private key files"
        );
        let parent = dst.parent().context("invalid SSH destination")?;
        let socket = Path::new(".").join(dst.file_name().unwrap());
        let agent = Command::new("ssh-agent")
            .current_dir(parent)
            .args(["-D", "-a"])
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .context("starting private SSH agent")?;
        state.agents.push(agent);
        for _ in 0..200 {
            if dst.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let status = Command::new("ssh-add")
            .current_dir(parent)
            .arg("-q")
            .args(paths)
            .env("SSH_AUTH_SOCK", &socket)
            .env("SSH_ASKPASS_REQUIRE", "never")
            .stdin(Stdio::null())
            .status()?;
        ensure!(status.success(), "cannot load SSH identity into agent");
    }
    permissions(dst, m)
}

pub(crate) fn lock_caches(
    directory: &Path,
    mounts: &[Mount],
    state: &mut Attached,
) -> Result<BTreeMap<String, PathBuf>> {
    let mut keys = BTreeMap::new();
    for m in mounts.iter().filter(|m| m.kind == Kind::Cache) {
        let sharing = keys.entry(hash(&m.id)).or_insert(m.sharing);
        if *sharing != m.sharing {
            ensure!(
                *sharing != Sharing::Private && m.sharing != Sharing::Private,
                "conflicting private cache sharing"
            );
            *sharing = Sharing::Locked;
        }
    }
    let mut caches = BTreeMap::new();
    for (key, mode) in keys {
        let (file, path) = acquire(&directory.join(&key), mode)?;
        caches.insert(key, path);
        state.locks.push(file);
    }
    Ok(caches)
}

pub fn attach(
    store: &Store,
    root: &Path,
    dir: &Path,
    mounts: &[Mount],
    inputs: &Inputs,
    config: &mut Value,
) -> Result<Attached> {
    let mut state = Attached::default();
    let caches = lock_caches(&store.root.join("mounts"), mounts, &mut state)?;
    let mut forwarded = false;
    for (i, m) in mounts.iter().enumerate() {
        let mut data = dir.join(format!("mount-{i}"));
        let mut options = vec![
            "bind".to_owned(),
            "nosuid".into(),
            "nodev".into(),
            if m.readonly { "ro".into() } else { "rw".into() },
        ];
        let mut kind = "bind";
        match m.kind {
            Kind::Secret => {
                let Some(secret) = inputs.secrets.get(&m.id) else {
                    continue;
                };
                if let Some(name) = &m.env {
                    set_env(
                        config,
                        name,
                        std::str::from_utf8(secret).context("non-UTF8 environment secret")?,
                    )?;
                }
                if m.target.is_empty() {
                    continue;
                }
                fs::write(&data, secret)?;
                permissions(&data, m)?;
                options.push("noexec".into());
            }
            Kind::Ssh => {
                let Some(paths) = inputs.ssh.get(&m.id) else {
                    continue;
                };
                ssh(&mut state, paths, &data, m)?;
                if !forwarded {
                    set_env(config, "SSH_AUTH_SOCK", &m.target)?;
                    forwarded = true;
                }
            }
            Kind::Bind => {
                // A bind input may be much bigger than the tmpfs reserved for
                // secrets. Its executables should remain runnable.
                data = dir
                    .parent()
                    .context("missing bundle directory")?
                    .join(format!("bind-{i}"));
                materialize(store, m, &data)?;
            }
            Kind::Tmpfs => {
                kind = "tmpfs";
                data = "tmpfs".into();
                options = vec![
                    "nodev".into(),
                    "nosuid".into(),
                    format!("mode={:o}", m.mode),
                    format!("uid={}", m.uid),
                    format!("gid={}", m.gid),
                ];
                if let Some(size) = m.size {
                    options.push(format!("size={size}"));
                }
            }
            Kind::Cache => {
                data = cachedir(store, &caches[&hash(&m.id)], m)?;
            }
        }
        let resolved = resolve(root, Path::new(&m.target))?;
        let rel = resolved.strip_prefix(root)?;
        let destination = target(rel.to_str().context("non-UTF8 mount target")?, "/")?;
        if state
            .excluded
            .iter()
            .any(|other| other.starts_with(rel) || rel.starts_with(other))
        {
            bail!("overlapping mount destination {destination}");
        }
        state.excluded.push(rel.to_owned());
        config["mounts"]
            .as_array_mut()
            .context("invalid OCI mounts")?
            .push(json!({
                "type":kind, "source":data, "destination":destination,"options":options
            }));
    }
    Ok(state)
}

#[cfg(test)]
mod attach_tests;

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(crate) mod pod;
