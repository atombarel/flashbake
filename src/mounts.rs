//! RUN mount descriptions are cache inputs. Secret bytes, SSH agent sockets
//! and the mutable contents of cache directories never enter a step key.
use crate::{
    cli::Build,
    rootfs::{absolute, clean},
    store::Descriptor,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Bind,
    Cache,
    Tmpfs,
    Secret,
    Ssh,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sharing {
    Shared,
    Locked,
    Private,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Mount {
    pub kind: Kind,
    pub id: String,
    pub target: String,
    pub from: Option<String>,
    pub source: String,
    pub readonly: bool,
    pub sharing: Sharing,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub size: Option<u64>,
    pub required: bool,
    pub env: Option<String>,
    pub seed: Option<Vec<Descriptor>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_diff_ids: Option<Vec<String>>,
}

pub(crate) fn target(raw: &str, cwd: &str) -> Result<String> {
    ensure!(!raw.is_empty(), "mount requires target");
    let path = clean(Path::new(raw))?;
    let absolute = absolute(cwd, raw)?;
    let normal = clean(Path::new(&absolute))?;
    ensure!(
        !normal.as_os_str().is_empty()
            && ![
                "proc",
                "sys",
                "dev",
                "etc/hosts",
                "etc/resolv.conf",
                "etc/hostname"
            ]
            .iter()
            .any(|s| normal.starts_with(s) || Path::new(s).starts_with(&normal)),
        "invalid mount target {}",
        path.display()
    );
    Ok(absolute)
}

impl Mount {
    pub fn parse(raw: &str, cwd: &str, index: usize) -> Result<Self> {
        let options = crate::cli::options(raw)?;
        let kind = match options
            .iter()
            .find_map(|s| s.strip_prefix("type="))
            .unwrap_or("bind")
        {
            "bind" => Kind::Bind,
            "cache" => Kind::Cache,
            "tmpfs" => Kind::Tmpfs,
            "secret" => Kind::Secret,
            "ssh" => Kind::Ssh,
            other => bail!("unsupported mount type {other}"),
        };
        let mut m = Self {
            kind,
            id: String::new(),
            target: String::new(),
            from: None,
            source: "/".into(),
            readonly: matches!(kind, Kind::Bind | Kind::Secret | Kind::Ssh),
            sharing: Sharing::Shared,
            uid: 0,
            gid: 0,
            mode: match kind {
                Kind::Secret => 0o400,
                Kind::Ssh => 0o600,
                Kind::Tmpfs => 0o1777,
                _ => 0o755,
            },
            size: None,
            required: false,
            env: None,
            seed: None,
            seed_diff_ids: None,
        };
        for part in options {
            let (key, v) = part.split_once('=').unwrap_or((&part, "true"));
            match key {
                "type" => {}
                "dst" | "target" | "destination" => m.target = target(v, cwd)?,
                "id" if matches!(kind, Kind::Secret | Kind::Cache | Kind::Ssh) => {
                    m.id = v.to_owned()
                }
                "from" if matches!(kind, Kind::Cache | Kind::Bind) => m.from = Some(v.to_owned()),
                "source" | "src" if matches!(kind, Kind::Cache | Kind::Bind) => {
                    clean(Path::new(v))?;
                    m.source = v.to_owned();
                }
                "sharing" if kind == Kind::Cache => {
                    m.sharing = match v {
                        "locked" => Sharing::Locked,
                        "shared" => Sharing::Shared,
                        "private" => Sharing::Private,
                        _ => bail!("unsupported cache sharing {v}"),
                    }
                }
                "ro" | "readonly" if matches!(kind, Kind::Bind | Kind::Cache) => {
                    m.readonly = parse_bool(v)?
                }
                "rw" | "readwrite" if matches!(kind, Kind::Bind | Kind::Cache) => {
                    m.readonly = !parse_bool(v)?
                }
                "uid" if kind != Kind::Bind => m.uid = v.parse()?,
                "gid" if kind != Kind::Bind => m.gid = v.parse()?,
                "mode" if kind != Kind::Bind => {
                    m.mode = u32::from_str_radix(v, 8)?;
                    ensure!(m.mode <= 0o7777, "invalid mount mode");
                }
                "size" if kind == Kind::Tmpfs => m.size = Some(crate::resources::bytes(v)?),
                "required" if matches!(kind, Kind::Secret | Kind::Ssh) => {
                    m.required = parse_bool(v)?
                }
                "env" if kind == Kind::Secret => {
                    ensure!(
                        !v.is_empty() && !v.contains(['=', '\0']),
                        "invalid secret environment name"
                    );
                    m.env = Some(v.to_owned());
                }
                _ => bail!("unsupported {kind:?} mount option {key}"),
            }
        }
        if kind == Kind::Secret {
            if m.id.is_empty() {
                m.id = m
                    .env
                    .clone()
                    .or_else(|| {
                        Path::new(&m.target)
                            .file_name()?
                            .to_str()
                            .map(str::to_owned)
                    })
                    .context("secret requires id, target or env")?;
            }
            if m.target.is_empty() && m.env.is_none() {
                m.target = target(&format!("/run/secrets/{}", m.id), cwd)?;
            }
        }
        if kind == Kind::Ssh {
            if m.id.is_empty() {
                m.id = "default".into();
            }
            if m.target.is_empty() {
                m.target = format!("/run/buildkit/ssh_agent.{index}");
            }
        }
        if kind == Kind::Cache && m.id.is_empty() {
            m.id = m.target.clone();
        }
        ensure!(
            !m.target.is_empty() || m.env.is_some(),
            "mount requires a target"
        );
        Ok(m)
    }

    /// Cache identity for a mount. Uses uncompressed `diff_ids` when known so
    /// recompressing an intermediate stage layer on remote cache export does
    /// not invalidate downstream `RUN --mount=from=...` steps.
    pub fn cache_key(&self) -> impl Serialize + '_ {
        (
            self.kind,
            &self.id,
            &self.target,
            &self.from,
            &self.source,
            self.readonly,
            self.sharing,
            self.uid,
            self.gid,
            self.mode,
            self.size,
            self.required,
            &self.env,
            &self.seed_diff_ids,
            self.seed_diff_ids.is_none().then_some(&self.seed),
        )
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Inputs {
    secrets: BTreeMap<String, Vec<u8>>,
    ssh: BTreeMap<String, Vec<PathBuf>>,
}

impl Inputs {
    #[cfg(target_os = "linux")]
    pub fn forward_agent(&mut self) -> Result<()> {
        for paths in self.ssh.values_mut() {
            ensure!(paths.is_empty(), "cannot access remote SSH key files");
            paths.push(
                PathBuf::from(
                    std::env::var_os("SSH_AUTH_SOCK")
                        .context("forward an agent to the Linux worker")?,
                )
                .canonicalize()?,
            );
        }
        Ok(())
    }
    pub fn load(opts: &Build, mounts: &[Mount]) -> Result<Self> {
        let mut result = Self::default();
        for spec in &opts.secret {
            let mut id = None;
            let mut src = None;
            let mut env = None;
            let mut kind = None;
            for part in crate::cli::options(spec)? {
                let (k, v) = part
                    .split_once('=')
                    .context("invalid --secret specification")?;
                match k {
                    "id" => id = Some(v.to_owned()),
                    "src" | "source" => src = Some(v.to_owned()),
                    "env" => env = Some(v.to_owned()),
                    "type" if matches!(v, "env" | "file") => kind = Some(v.to_owned()),
                    _ => bail!("invalid secret option {k}"),
                }
            }
            let id = id
                .filter(|s| !s.is_empty())
                .context("--secret requires id")?;
            ensure!(
                !(src.is_some() && env.is_some()),
                "secret cannot use both env and src"
            );
            if !mounts.iter().any(|m| m.kind == Kind::Secret && m.id == id) {
                continue;
            }
            let from_env = env.is_some()
                || kind.as_deref() == Some("env")
                || (kind.is_none() && src.is_none() && std::env::var_os(&id).is_some());
            let name = env.or(src).unwrap_or_else(|| id.clone());
            let data = if from_env {
                std::env::var_os(&name)
                    .with_context(|| format!("missing environment for secret {id}"))?
                    .into_encoded_bytes()
            } else {
                let path = Path::new(&name);
                ensure!(path.is_file(), "missing file for secret {id}");
                std::fs::read(path)?
            };
            ensure!(data.len() <= 512 * 1024, "secret {id} exceeds 512 KiB");
            ensure!(
                result.secrets.insert(id.clone(), data).is_none(),
                "duplicate secret {id}"
            );
        }
        for spec in &opts.ssh {
            let (id, paths) = spec.split_once('=').unwrap_or((spec, ""));
            ensure!(!id.is_empty(), "missing SSH id");
            if !mounts.iter().any(|m| m.kind == Kind::Ssh && m.id == id) {
                continue;
            }
            if crate::runtime::remote::enabled() {
                ensure!(
                    paths.is_empty(),
                    "a remote worker requires --ssh ID and an agent forwarded by the transport"
                );
                ensure!(
                    result.ssh.insert(id.to_owned(), vec![]).is_none(),
                    "duplicate SSH id"
                );
                continue;
            }
            let paths = if paths.is_empty() {
                vec![PathBuf::from(
                    std::env::var_os("SSH_AUTH_SOCK").context("missing SSH_AUTH_SOCK")?,
                )]
            } else {
                paths.split(',').map(PathBuf::from).collect()
            };
            let paths = paths
                .into_iter()
                .map(|p| p.canonicalize())
                .collect::<std::io::Result<_>>()?;
            ensure!(
                result.ssh.insert(id.to_owned(), paths).is_none(),
                "duplicate SSH id"
            );
        }
        for mount in mounts.iter().filter(|m| m.required) {
            let supplied = match mount.kind {
                Kind::Ssh => result.ssh.contains_key(&mount.id),
                Kind::Secret => result.secrets.contains_key(&mount.id),
                _ => true,
            };
            ensure!(
                supplied,
                "missing required {:?} mount {}",
                mount.kind,
                mount.id
            );
        }
        Ok(result)
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "linux")]
pub use linux::attach;

/// The spellings of Go's `strconv.ParseBool`, which BuildKit uses for mount
/// options.
fn parse_bool(value: &str) -> Result<bool> {
    match value {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Ok(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Ok(false),
        _ => bail!("invalid boolean {value:?}"),
    }
}

#[cfg(test)]
mod mount_tests;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mount_validation() {
        let m = Mount::parse(
            "type=cache,target=.cache,sharing=private,mode=0700,uid=1000",
            "/app",
            0,
        )
        .unwrap();
        assert_eq!(m.target, "/app/.cache");
        assert_eq!(m.sharing, Sharing::Private);
        assert_eq!(m.mode, 0o700);
        assert_eq!(m.uid, 1000);
        let m = Mount::parse("type=secret,env=TOKEN,required", "/", 0).unwrap();
        assert!(m.target.is_empty() && m.required);
        assert_eq!(m.id, "TOKEN");
        for bad in [
            "type=cache,dst=/",
            "type=cache,target=/a/../b",
            "type=cache,target=/dev/null",
            "type=bind,target=/etc",
            "type=secret,id=../../x",
            "type=ssh,sharing=private",
            "type=tmpfs,target=/x,size=bad",
        ] {
            assert!(Mount::parse(bad, "/", 0).is_err(), "{bad}");
        }
    }
}
