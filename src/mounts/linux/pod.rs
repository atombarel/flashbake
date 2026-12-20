//! Temporary replacements on the job root. Restore in reverse order even on spawn failure.
use super::*;
use crate::{cli, rootfs, runtime::Run};
use std::os::unix::fs::{OpenOptionsExt, symlink};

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
                    let data = cachedir(store, &caches[&hash(&m.id)], m)?;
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
                    ensure!(m.size.is_none(), "pod tmpfs substitute cannot enforce size");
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
impl Drop for Mounts {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}
