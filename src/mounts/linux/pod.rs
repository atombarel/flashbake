//! Temporary replacements on the job root. Restore in reverse order even on spawn failure.
use super::*;
use crate::{cli, rootfs, runtime::Run};
use std::os::unix::fs::{OpenOptionsExt, symlink};

#[cfg(test)]
mod restore_tests;

struct Entry {
    target: PathBuf,
    backup: Option<PathBuf>,
    cache: Option<PathBuf>,
}

#[derive(Default)]
pub(crate) struct Mounts {
    state: Attached,
    entries: Vec<Entry>,
    parents: Vec<PathBuf>,
    work: Option<tempfile::TempDir>,
}

impl Mounts {
    pub(crate) fn attach(
        &mut self,
        store: &Store,
        run: &Run,
        protected: &[PathBuf],
        cmd: &mut Command,
    ) -> Result<()> {
        if run.mounts.is_empty() {
            return Ok(());
        }
        let work = self.work.insert(tempfile::tempdir_in("/flashbake")?);
        let caches = lock_caches(&store.root.join("mounts/pod"), &run.mounts, &mut self.state)?;
        let mut forwarded = false;
        for (i, m) in run.mounts.iter().enumerate() {
            if m.kind == Kind::Secret {
                let Some(secret) = run.inputs.secrets.get(&m.id) else {
                    continue;
                };
                if let Some(name) = &m.env {
                    cmd.env(name, std::str::from_utf8(secret)?);
                }
                if m.target.is_empty() {
                    continue;
                }
            }
            if m.kind == Kind::Ssh && !run.inputs.ssh.contains_key(&m.id) {
                continue;
            }
            let dst = resolve(Path::new("/"), Path::new(&m.target))?;
            let rel = dst.strip_prefix("/")?;
            target(rel.to_str().context("invalid destination")?, "/")?;
            ensure!(
                !protected
                    .iter()
                    .chain(&self.state.excluded)
                    .any(|p| rel.starts_with(p) || p.starts_with(rel)),
                "protected or overlapping mount {}",
                dst.display()
            );
            self.state.excluded.push(rel.to_owned());
            let parent = dst.parent().context("missing mount parent")?;
            let mut missing = parent
                .ancestors()
                .take_while(|p| !p.exists())
                .map(Path::to_owned)
                .collect::<Vec<_>>();
            missing.reverse();
            self.parents.extend(missing);
            fs::create_dir_all(parent)?;
            let backup = if dst.try_exists()? {
                let path = work.path().join(i.to_string());
                fs::rename(&dst, &path)?;
                Some(path)
            } else {
                None
            };
            self.entries.push(Entry {
                target: dst.clone(),
                backup,
                cache: None,
            });
            match m.kind {
                Kind::Cache => {
                    ensure!(
                        !m.readonly,
                        "read-only cache mounts are unsupported in pod mode"
                    );
                    let mut data = cachedir(store, &caches[&hash(&m.id)], m)?;
                    if !same_device(&data, parent)? {
                        data = staged(&data)?;
                    }
                    match fs::rename(&data, &dst) {
                        Ok(()) => self.entries.last_mut().unwrap().cache = Some(data),
                        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                            cli::status(format_args!(
                                "[flashbake] cache {} crosses devices, using a symlink",
                                m.target
                            ));
                            symlink(data.canonicalize()?, &dst)?;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                Kind::Bind => materialize(store, m, &dst)?,
                Kind::Tmpfs => {
                    // A directory cannot enforce a size. Ignoring the limit
                    // only differs from BuildKit when a command fills it.
                    if let Some(size) = m.size {
                        cli::status(format_args!(
                            "[flashbake] tmpfs {} ignores size={size} in pod mode",
                            m.target
                        ));
                    }
                    fs::create_dir(&dst)?;
                    permissions(&dst, m)?;
                }
                Kind::Secret => {
                    use io::Write;
                    let mut file = File::options()
                        .create_new(true)
                        .write(true)
                        .mode(0o400)
                        .open(&dst)?;
                    file.write_all(&run.inputs.secrets[&m.id])?;
                    permissions(&dst, m)?;
                }
                Kind::Ssh => {
                    ssh(&mut self.state, &run.inputs.ssh[&m.id], &dst, m)?;
                    if !forwarded {
                        cmd.env("SSH_AUTH_SOCK", &m.target);
                        forwarded = true;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn restore(&mut self) -> Result<Vec<PathBuf>> {
        let mut restored = Vec::new();
        while let Some(entry) = self.entries.pop() {
            let dst = &entry.target;
            rootfs::checked_path(Path::new("/"), dst.strip_prefix("/")?)?;
            if let Some(cache) = entry.cache {
                fs::rename(dst, cache)?;
            } else {
                rootfs::remove(dst)?;
            }
            if let Some(backup) = entry.backup {
                fs::rename(backup, dst)?;
                restored.push(dst.strip_prefix("/")?.to_owned());
            }
        }
        while let Some(parent) = self.parents.pop() {
            if let Err(e) = fs::remove_dir(parent)
                && !matches!(
                    e.kind(),
                    io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound
                )
            {
                return Err(e.into());
            }
        }
        Ok(restored)
    }
}
fn same_device(a: &Path, b: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::metadata(a)?.dev() == fs::metadata(b)?.dev())
}

/// Cache directories of a store on another device than `/`, by store path.
/// BuildKit mounts a real directory. A symbolic link differs (`find`, `du`,
/// `rm -rf`, `pwd -P`), so the first RUN copies the cache next to `/` once,
/// each RUN renames it in place, and [`flush_staged`] writes it back.
static STAGED: std::sync::Mutex<BTreeMap<PathBuf, PathBuf>> =
    std::sync::Mutex::new(BTreeMap::new());

fn staged(data: &Path) -> Result<PathBuf> {
    let mut staged = STAGED.lock().unwrap();
    if let Some(path) = staged.get(data) {
        return Ok(path.clone());
    }
    let dir = tempfile::Builder::new()
        .prefix("cache-")
        .tempdir_in("/flashbake")?
        .keep();
    let path = dir.join("data");
    copy_tree(data, &path)?;
    staged.insert(data.to_owned(), path.clone());
    Ok(path)
}

/// Write the staged caches back to the store, each replaced atomically under
/// its lock. A build that fails still keeps its cache, as with BuildKit.
pub(crate) fn flush_staged() -> Result<()> {
    let staged = std::mem::take(&mut *STAGED.lock().unwrap());
    for (data, path) in staged {
        let dir = data.parent().context("missing cache directory")?;
        let file = lock(dir)?;
        file.lock()?;
        let temp = tempfile::tempdir_in(dir)?;
        let copy = temp.path().join("data");
        copy_tree(&path, &copy)?;
        fs::rename(&data, temp.path().join("old"))?;
        fs::rename(&copy, &data)?;
        drop(temp);
        fs::remove_dir_all(path.parent().context("missing staged cache")?)?;
    }
    Ok(())
}

/// Copy a directory tree with owners, modes, times, symbolic and hard links.
/// Other special files are left out, as a cache never needs them.
fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, lchown};
    let mut links = BTreeMap::new();
    let mut dirs = Vec::new();
    for entry in walkdir::WalkDir::new(src).follow_links(false) {
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        let target = dst.join(entry.path().strip_prefix(src)?);
        let kind = meta.file_type();
        if kind.is_dir() {
            fs::create_dir(&target)?;
            dirs.push((target.clone(), meta.clone()));
        } else if kind.is_symlink() {
            symlink(fs::read_link(entry.path())?, &target)?;
        } else if kind.is_file() {
            if meta.nlink() > 1 {
                if let Some(first) = links.get(&(meta.dev(), meta.ino())) {
                    fs::hard_link(first, &target)?;
                    continue;
                }
                links.insert((meta.dev(), meta.ino()), target.clone());
            }
            fs::copy(entry.path(), &target)?;
        } else {
            continue;
        }
        lchown(&target, Some(meta.uid()), Some(meta.gid()))?;
        if !kind.is_symlink() {
            fs::set_permissions(&target, fs::Permissions::from_mode(meta.mode() & 0o7777))?;
            if kind.is_file() {
                times(&target, &meta)?;
            }
        }
    }
    // Directory times change while their entries are created.
    for (dir, meta) in dirs.iter().rev() {
        times(dir, meta)?;
    }
    Ok(())
}

fn times(path: &Path, meta: &fs::Metadata) -> Result<()> {
    use nix::sys::{
        stat::{UtimensatFlags, utimensat},
        time::TimeSpec,
    };
    use std::os::unix::fs::MetadataExt;
    utimensat(
        nix::fcntl::AT_FDCWD,
        path,
        &TimeSpec::new(meta.atime(), meta.atime_nsec()),
        &TimeSpec::new(meta.mtime(), meta.mtime_nsec()),
        UtimensatFlags::NoFollowSymlink,
    )?;
    Ok(())
}

impl Drop for Mounts {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}
