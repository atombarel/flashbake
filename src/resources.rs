//! Validate user-supplied runtime policy before preparing a build worker.
use crate::cli::Build;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, net::IpAddr, path::Path};

pub fn bytes(input: &str) -> Result<u64> {
    let n = input
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(input.len());
    let (value, suffix) = input.split_at(n);
    let factor = match suffix.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => bail!("invalid size {input}"),
    };
    let bytes = value
        .parse::<u64>()?
        .checked_mul(factor)
        .context("size overflow")?;
    ensure!(
        bytes > 0 && bytes <= i64::MAX as u64,
        "size out of range {input}"
    );
    Ok(bytes)
}

fn ulimit(text: &str) -> Result<Value> {
    let (name, value) = text
        .split_once('=')
        .context("--ulimit expects NAME=SOFT[:HARD]")?;
    ensure!(
        matches!(
            name,
            "as" | "core"
                | "cpu"
                | "data"
                | "fsize"
                | "locks"
                | "memlock"
                | "msgqueue"
                | "nice"
                | "nofile"
                | "nproc"
                | "rss"
                | "rtprio"
                | "rttime"
                | "sigpending"
                | "stack"
        ),
        "unsupported ulimit {name}"
    );
    let parse = |s: &str| -> Result<u64> {
        if matches!(s, "-1" | "unlimited") {
            Ok(u64::MAX)
        } else {
            Ok(s.parse()?)
        }
    };
    let (soft, hard) = value.split_once(':').unwrap_or((value, value));
    let (soft, hard) = (parse(soft)?, parse(hard)?);
    ensure!(soft <= hard, "soft ulimit exceeds hard limit");
    Ok(json!({"type":format!("RLIMIT_{}",name.to_ascii_uppercase()), "soft":soft, "hard":hard}))
}

#[cfg(target_os = "linux")]
fn gateway() -> Result<IpAddr> {
    for line in std::fs::read_to_string("/proc/net/route")?.lines().skip(1) {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() >= 3 && fields[1] == "00000000" {
            let addr = u32::from_str_radix(fields[2], 16)?.to_le_bytes();
            return Ok(IpAddr::from(addr));
        }
    }
    bail!("host-gateway requires a default IPv4 route")
}

fn hosts(list: &[String]) -> Result<String> {
    let mut hosts =
        "127.0.0.1 localhost buildkitsandbox\n::1 localhost ip6-localhost ip6-loopback\n"
            .to_owned();
    for spec in list {
        let (names, addr) = spec
            .split_once(['=', ':'])
            .context("--add-host expects NAME=IP")?;
        let addr = if addr == "host-gateway" {
            "host-gateway".to_owned()
        } else {
            addr.strip_prefix('[')
                .and_then(|v| v.strip_suffix(']'))
                .unwrap_or(addr)
                .parse::<IpAddr>()?
                .to_string()
        };
        for name in names.split(',') {
            ensure!(
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
                "invalid hostname {name}"
            );
            hosts.push_str(&format!("{addr} {name}\n"));
        }
    }
    Ok(hosts)
}

#[derive(Serialize, Deserialize)]
pub struct Device {
    pub name: String,
    pub required: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Resources {
    pub hosts: String,
    pub shm: u64,
    pub limits: Vec<Value>,
    pub cgroups: BTreeMap<String, Value>,
    pub no_new_privileges: bool,
    pub insecure: bool,
    pub seccomp: Option<Value>,
    pub devices: Vec<Device>,
}

impl Resources {
    /// Resolve on the worker, whose default route can differ from the
    /// controller's. Match the address field only, never a hostname.
    #[cfg(target_os = "linux")]
    pub fn hosts_file(&self) -> Result<Vec<u8>> {
        if self.hosts.contains("\nhost-gateway ") {
            Ok(self
                .hosts
                .replace("\nhost-gateway ", &format!("\n{} ", gateway()?))
                .into_bytes())
        } else {
            Ok(self.hosts.as_bytes().to_vec())
        }
    }

    pub fn parse(opts: &Build, security: &str, devices: &[&str]) -> Result<Self> {
        let mut cgroups = BTreeMap::new();
        if let Some(value) = &opts.memory {
            cgroups.insert("memory".into(), json!({"limit":bytes(value)?}));
        }
        if let Some(cpus) = &opts.cpus {
            let cores: f64 = cpus.parse()?;
            ensure!((0.01..=1_000_000.0).contains(&cores), "invalid CPU count");
            cgroups.insert(
                "cpu".into(),
                json!({"period":100000, "quota":(cores*100000.).round() as i64}),
            );
        }
        if let Some(limit) = opts.pids_limit {
            ensure!(limit == -1 || limit > 0, "invalid PID limit");
            cgroups.insert("pids".into(), json!({"limit":limit}));
        }
        let insecure = match security {
            "insecure" => {
                ensure!(
                    opts.allow.iter().any(|a| a == "security.insecure"),
                    "RUN --security=insecure requires --allow security.insecure"
                );
                true
            }
            "sandbox" => false,
            _ => bail!("unknown RUN security mode {security}"),
        };
        for allow in &opts.allow {
            ensure!(
                matches!(
                    allow.as_str(),
                    "security.insecure" | "network.host" | "device"
                ) || allow.starts_with("device="),
                "unknown entitlement {allow}"
            );
        }
        // Like BuildKit, setuid programs work in a RUN (`sudo` after USER).
        // The command already runs in its own user namespace.
        let mut no_new_privileges = false;
        let mut seccomp = (!insecure).then(||json!({
            "defaultAction":"SCMP_ACT_ALLOW",
            "syscalls":[{"action":"SCMP_ACT_ERRNO","errnoRet":1,"names":[
                "add_key","bpf","delete_module","finit_module","init_module","kexec_load",
                "keyctl","mount","move_mount","open_by_handle_at","perf_event_open","pivot_root",
                "reboot","request_key","setns","swapoff","swapon","umount2","userfaultfd"
            ]}]
        }));
        for option in &opts.security_opt {
            let (key, value) = option.split_once(['=', ':']).unwrap_or((option, "true"));
            match key {
                "no-new-privileges" => no_new_privileges = value.parse()?,
                "seccomp" if value == "unconfined" => seccomp = None,
                "seccomp" => {
                    let profile: Value = serde_json::from_slice(
                        &std::fs::read(value).context("reading OCI seccomp profile")?,
                    )?;
                    ensure!(
                        profile["defaultAction"].is_string() && profile["syscalls"].is_array(),
                        "invalid OCI seccomp profile"
                    );
                    seccomp = Some(profile);
                }
                _ => bail!("unsupported --security-opt {key}"),
            }
        }
        let mut selected = vec![];
        for raw in devices {
            let mut fields = raw.split(',');
            let name = fields.next().unwrap();
            let mut required = false;
            for field in fields {
                required = if field == "required" {
                    true
                } else {
                    field
                        .strip_prefix("required=")
                        .context("unknown --device option")?
                        .parse()?
                };
            }
            ensure!(
                opts.allow
                    .iter()
                    .any(|a| a == "device" || a.strip_prefix("device=") == Some(name)),
                "RUN --device={name} requires --allow device={name}"
            );
            ensure!(
                !name.is_empty()
                    && !name.contains("..")
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/_-.=*".contains(&b)),
                "invalid device selector"
            );
            if name.starts_with('/') {
                let path = Path::new(name);
                ensure!(
                    path.starts_with("/dev") && path.components().count() >= 3,
                    "device paths must be under /dev"
                );
            }
            selected.push(Device {
                name: name.into(),
                required,
            });
        }
        Ok(Self {
            hosts: hosts(&opts.add_host)?,
            shm: opts
                .shm_size
                .as_deref()
                .map(bytes)
                .transpose()?
                .unwrap_or(64 << 20),
            limits: opts
                .ulimit
                .iter()
                .map(|s| ulimit(s))
                .collect::<Result<_>>()?,
            cgroups,
            no_new_privileges,
            insecure,
            seccomp,
            devices: selected,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sizing_and_host_entries() {
        assert_eq!(bytes("128MiB").unwrap(), 128 << 20);
        for value in ["-1", "0", "9999999999999999999G", "4x"] {
            assert!(bytes(value).is_err());
        }
        assert!(
            hosts(&["test:[::1]".into()])
                .unwrap()
                .contains("::1 test\n")
        );
        assert!(hosts(&["x\nbad=1.2.3.4".into()]).is_err());
        assert_eq!(ulimit("nofile=512:1024").unwrap()["hard"], 1024);
        assert!(ulimit("nofile=1024:8").is_err());
    }
}

#[cfg(test)]
mod resources_tests;
