//! File metadata shared by build contexts, OCI diffs and rootfs extraction.
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, fs, io::Read, path::Path};

pub type Attributes = BTreeMap<String, Vec<u8>>;

fn supported(key: &str) -> bool {
    // OverlayFS bookkeeping is private to the snapshotter. Never let a tar
    // entry supply redirect, metacopy, opaque or whiteout attributes.
    (key.starts_with("user.") && !key.starts_with("user.overlay."))
        || matches!(
            key,
            "security.capability"
                | "security.selinux"
                | "system.posix_acl_access"
                | "system.posix_acl_default"
        )
}

pub fn attributes(path: &Path) -> Result<Attributes> {
    let mut attrs = Attributes::new();
    let names = match xattr::list(path) {
        Ok(list) => list,
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => return Ok(attrs),
        Err(e) => return Err(e.into()),
    };
    for name in names {
        let Some(key) = name.to_str().filter(|n| supported(n)) else {
            continue;
        };
        if let Some(value) = xattr::get(path, key)? {
            attrs.insert(key.to_owned(), value);
        }
    }
    Ok(attrs)
}

pub fn pax<R: Read>(entry: &mut tar::Entry<'_, R>) -> Result<Attributes> {
    let mut attrs = Attributes::new();
    if let Some(fields) = entry.pax_extensions()? {
        for field in fields {
            let field = field?;
            if let Some(name) = field
                .key()?
                .strip_prefix("SCHILY.xattr.")
                .filter(|n| supported(n))
            {
                attrs.insert(name.to_owned(), field.value_bytes().to_vec());
            }
        }
    }
    Ok(attrs)
}

pub fn restore(path: &Path, attrs: &Attributes, overlay: bool) -> Result<()> {
    for (name, value) in attrs {
        // Setting file capabilities on host exports would grant privileges
        // outside the build. Only restore those inside the Linux worker.
        if !overlay && !name.starts_with("user.") {
            continue;
        }
        xattr::set(path, name, value)
            .with_context(|| format!("restoring {name} on {}", path.display()))?;
    }
    Ok(())
}

pub fn emit<W: std::io::Write>(tar: &mut tar::Builder<W>, attrs: &Attributes) -> Result<()> {
    if attrs.is_empty() {
        return Ok(());
    }
    let mut fields = Vec::with_capacity(attrs.len());
    for (name, value) in attrs {
        ensure!(
            !name.contains(['=', '\n', '\0']),
            "invalid PAX attribute name"
        );
        fields.push((format!("SCHILY.xattr.{name}"), value.as_slice()));
    }
    tar.append_pax_extensions(fields.iter().map(|(key, value)| (key.as_str(), *value)))?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn device_numbers(n: u64) -> (u32, u32) {
    (
        nix::sys::stat::major(n) as u32,
        nix::sys::stat::minor(n) as u32,
    )
}
#[cfg(not(target_os = "linux"))]
pub fn device_numbers(n: u64) -> (u32, u32) {
    ((n >> 24) as u32, (n & 0x00ff_ffff) as u32)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Device {
    pub block: bool,
    pub major: u32,
    pub minor: u32,
}

impl Device {
    pub fn from_header(header: &tar::Header) -> Result<Option<Self>> {
        let kind = header.entry_type();
        if !kind.is_character_special() && !kind.is_block_special() {
            return Ok(None);
        }
        let major = header.device_major()?.context("missing device major")?;
        let minor = header.device_minor()?.context("missing device minor")?;
        ensure!(major != 0 || minor != 0, "0:0 is reserved for whiteouts");
        Ok(Some(Self {
            block: kind.is_block_special(),
            major,
            minor,
        }))
    }
}

/// A private staging tree needs a non-regular placeholder only. The catalog
/// supplies the original device type and numbers when serializing it again.
/// Reserve mknod for a real worker filesystem or an explicit local export.
pub fn special(path: &Path, header: &tar::Header, materialize: bool) -> Result<()> {
    use nix::sys::stat::{Mode, SFlag, mknod};
    use std::os::unix::fs::PermissionsExt;
    let mode = Mode::from_bits_truncate(header.mode()? as _);
    if materialize
        && let Some(Device {
            block,
            major,
            minor,
        }) = Device::from_header(header)?
    {
        #[cfg(target_os = "linux")]
        let dev = nix::sys::stat::makedev(major.into(), minor.into());
        #[cfg(not(target_os = "linux"))]
        let dev = ((major << 24) | minor) as _;
        let flag = if block {
            SFlag::S_IFBLK
        } else {
            SFlag::S_IFCHR
        };
        mknod(path, flag, mode, dev)
            .context("creating device node requires mknod support and privileges")?;
    } else {
        nix::unistd::mkfifo(path, mode)?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(header.mode()? & 0o777))?;
    Ok(())
}
