//! Persistent caches are inputs to RUN, never part of a committed OCI layer.
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Serialize, Deserialize)]
pub struct CacheMount {
    pub id: String,
    pub target: String,
    pub locked: bool,
    pub readonly: bool,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

impl CacheMount {
    pub fn parse(raw: &str) -> Result<Self> {
        let mut mount = Self {
            id: String::new(),
            target: String::new(),
            locked: false,
            readonly: false,
            uid: 0,
            gid: 0,
            mode: 0o755,
        };
        let mut is_cache = false;
        for pair in raw.split(',') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, "true"));
            match k {
                "type" => is_cache = v == "cache",
                "id" => mount.id = v.to_owned(),
                "target" | "dst" | "destination" => mount.target = v.to_owned(),
                "uid" => mount.uid = v.parse()?,
                "gid" => mount.gid = v.parse()?,
                "mode" => {
                    mount.mode = u32::from_str_radix(v, 8)?;
                    ensure!(mount.mode <= 0o7777, "invalid cache mode");
                }
                "sharing" => {
                    mount.locked = match v {
                        "locked" => true,
                        "shared" => false,
                        _ => bail!("unsupported cache sharing"),
                    }
                }
                "ro" | "readonly" => mount.readonly = v.parse()?,
                "rw" | "readwrite" => mount.readonly = !v.parse::<bool>()?,
                other => bail!("unsupported mount option {other}"),
            }
        }
        ensure!(is_cache, "expected type=cache");
        ensure!(
            mount.target.starts_with('/'),
            "mount target must be absolute"
        );
        let target = crate::rootfs::clean(Path::new(&mount.target))?;
        ensure!(
            !target.as_os_str().is_empty()
                && ![
                    "proc",
                    "sys",
                    "dev",
                    "etc/hosts",
                    "etc/resolv.conf",
                    "etc/hostname"
                ]
                .iter()
                .any(|s| target.starts_with(s) || Path::new(s).starts_with(&target)),
            "invalid cache target"
        );
        mount.target = format!("/{}", target.display());
        if mount.id.is_empty() {
            mount.id = mount.target.clone();
        }
        Ok(mount)
    }
}

#[cfg(target_os = "linux")]
pub fn attach(
    store: &crate::store::Store,
    root: &Path,
    mounts: &[CacheMount],
    config: &mut serde_json::Value,
) -> Result<Vec<std::fs::File>> {
    use crate::{rootfs::resolve, store::hash};
    use anyhow::Context;
    use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt};
    let mut keys = BTreeMap::new();
    for mount in mounts {
        let id = hash(&mount.id);
        keys.entry(id)
            .and_modify(|v| *v |= mount.locked)
            .or_insert(mount.locked);
    }
    let base = store.root.join("mounts");
    let mut locks = Vec::new();
    // Stable lock order avoids deadlocks when a RUN names multiple cache IDs.
    for (id, locked) in keys {
        let path = base.join(id);
        fs::create_dir_all(&path)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.join("lock"))?;
        if locked {
            lock.lock()?
        } else {
            lock.lock_shared()?
        }
        locks.push(lock);
    }
    for mount in mounts {
        let raw = Path::new(&mount.target);
        let path = resolve(root, raw)?;
        ensure!(
            path == root.join(raw.strip_prefix("/")?),
            "cache mount through symlink requires BuildKit"
        );
        let dir = base.join(hash(&mount.id));
        let data = dir.join("data");
        if !data.exists() {
            let tmp = tempfile::tempdir_in(&dir)?;
            std::os::unix::fs::chown(tmp.path(), Some(mount.uid), Some(mount.gid))?;
            fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mount.mode))?;
            if let Err(e) = fs::rename(tmp.path(), &data)
                && !data.is_dir()
            {
                return Err(e.into());
            }
        }
        let access = if mount.readonly { "ro" } else { "rw" };
        config["mounts"].as_array_mut().context("missing OCI mount list")?.push(serde_json::json!({
            "type":"bind","source":data,"destination":mount.target,"options":["bind","nodev","nosuid",access]
        }));
    }
    Ok(locks)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cache_validation() {
        let parsed = CacheMount::parse(
            "type=cache,target=/root/.cache,id=compile,sharing=locked,mode=0700,uid=1000",
        )
        .unwrap();
        assert_eq!(parsed.uid, 1000);
        assert!(parsed.locked);
        assert_eq!(parsed.mode, 0o700);
        for bad in [
            "type=cache,dst=/",
            "type=secret,dst=/secret",
            "type=cache,target=/a/../b",
            "type=cache,target=/dev/null",
            "type=cache,dst=relative",
            "type=cache,dst=/etc",
        ] {
            assert!(CacheMount::parse(bad).is_err(), "{bad}");
        }
    }
}
