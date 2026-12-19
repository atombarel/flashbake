//! Windows container layers have a registry tree and a separate filesystem.
//! Translate at the tar boundary, keeping the solver's paths root-relative.
use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::LazyLock,
};

pub fn path(value: &str) -> Result<String> {
    let path = value.replace('\\', "/");
    let path = if path.as_bytes().get(1) == Some(&b':') {
        ensure!(
            path.starts_with("C:/") || path.starts_with("c:/"),
            "expected an absolute C: path, got {value}"
        );
        &path[2..]
    } else {
        &path
    };
    ensure!(
        !path.starts_with("//") && !path.contains(':'),
        "unsupported Windows path {value}"
    );
    Ok(path.to_owned())
}

pub fn working_dir(path: &str) -> String {
    format!("C:{}", path.replace('/', "\\"))
}

pub fn logical(path: &Path) -> Option<PathBuf> {
    path.strip_prefix("Files").ok().map(Path::to_owned)
}

pub fn roots(tar: &mut tar::Builder<&mut dyn Write>) -> Result<()> {
    for name in ["Hives", "Files"] {
        let mut h = tar::Header::new_gnu();
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        h.set_size(0);
        h.set_mode(0o755);
        h.set_entry_type(tar::EntryType::Directory);
        header(tar, &mut h, true, false)?;
        tar.append_data(&mut h, name, std::io::empty())?;
    }
    Ok(())
}

pub fn header(
    tar: &mut tar::Builder<&mut dyn Write>,
    h: &mut tar::Header,
    dir: bool,
    acl: bool,
) -> Result<()> {
    static FILE: LazyLock<String> = LazyLock::new(|| descriptor(false));
    static DIR: LazyLock<String> = LazyLock::new(|| descriptor(true));
    h.set_mode(h.mode()? | if dir { 0o40000 } else { 0o100000 });
    let creation = format!("{}.0", h.mtime()?);
    let mut fields = vec![
        (
            "MSWINDOWS.fileattr",
            if dir { &b"16"[..] } else { &b"32"[..] },
        ),
        ("LIBARCHIVE.creationtime", creation.as_bytes()),
    ];
    if acl {
        let sd = if dir { &*DIR } else { &*FILE };
        fields.push(("MSWINDOWS.rawsd", sd.as_bytes()));
    }
    tar.append_pax_extensions(fields)?;
    Ok(())
}

// Self-relative SECURITY_DESCRIPTOR. Administrators own the object. SYSTEM
// and Administrators get full control, Users read and execute. Inherit those
// permissions on newly created children of a directory.
fn descriptor(dir: bool) -> String {
    fn sid(ids: &[u32]) -> Vec<u8> {
        let mut sid = vec![1, ids.len() as u8, 0, 0, 0, 0, 0, 5]; // NT authority
        sid.extend(ids.iter().flat_map(|id| id.to_le_bytes()));
        sid
    }
    let admins = sid(&[32, 544]);
    let system = sid(&[18]);
    let users = sid(&[32, 545]);
    let mut data = vec![1, 0, 4, 0x80]; // DACL present, self-relative
    for offset in [20u32, 36, 0, 48] {
        data.extend(offset.to_le_bytes());
    }
    data.extend(&admins);
    data.extend(&system);
    let start = data.len();
    data.extend([2, 0, 0, 0, 3, 0, 0, 0]); // ACL_REVISION, three allow ACEs
    for (who, mask) in [
        (&admins, 0x1f01ffu32),
        (&system, 0x1f01ff),
        (&users, 0x1200a9),
    ] {
        data.extend([0, if dir { 3 } else { 0 }]);
        data.extend(((8 + who.len()) as u16).to_le_bytes());
        data.extend(mask.to_le_bytes());
        data.extend(who);
    }
    let size = (data.len() - start) as u16;
    data[start + 2..start + 4].copy_from_slice(&size.to_le_bytes());
    STANDARD.encode(data)
}
