//! Unchunked eStargz. Each nonempty file gets its own seekable gzip member.
//! See <https://github.com/containerd/stargz-snapshotter/blob/main/docs/estargz.md>
use crate::store::{BlobWriter, Descriptor, LAYER, Layer, Store, hash};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read, Write},
    path::Path,
};

const TOC_DIGEST: &str = "containerd.io/snapshot/stargz/toc.digest";

fn reserved(path: &Path) -> bool {
    matches!(
        path.to_str(),
        Some("stargz.index.json" | ".no.prefetch.landmark" | ".prefetch.landmark")
    )
}

impl Descriptor {
    pub fn estargz(&self) -> bool {
        self.extra
            .get("annotations")
            .is_some_and(|a| a[TOC_DIGEST].is_string())
    }

    pub fn internal_entry(&self, path: &Path) -> bool {
        reserved(path) && self.estargz()
    }

    // A plain gzip descriptor may legitimately expose the same filenames.
    // Keep its extracted tree separate, even when the blobs are identical.
    pub fn snapshot_id(&self) -> Result<String> {
        let id = crate::store::hex_digest(&self.digest)?;
        Ok(if self.estargz() {
            format!("{id}.estargz")
        } else {
            id.to_owned()
        })
    }
}

struct Writer {
    stream: BlobWriter,
    diff: Sha256,
    raw_len: u64,
    compression: Compression,
    entries: Vec<Value>,
}

impl Writer {
    fn member(&mut self, mut input: impl Read, pad: bool) -> Result<String> {
        let mut gz = GzEncoder::new(&mut self.stream, self.compression);
        let mut sha = Sha256::new();
        let mut buf = [0; 65536];
        let mut size = 0u64;
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            sha.update(&buf[..n]);
            self.diff.update(&buf[..n]);
            gz.write_all(&buf[..n])?;
        }
        if pad {
            let count = (512 - size % 512) % 512;
            let bytes = &[0; 512][..count as usize];
            self.diff.update(bytes);
            gz.write_all(bytes)?;
            size += count;
        }
        self.raw_len += size;
        gz.finish()?;
        Ok(format!("sha256:{}", hex::encode(sha.finalize())))
    }

    fn entry<R: Read>(&mut self, entry: &mut tar::Entry<'_, R>) -> Result<()> {
        let path = entry.path()?.into_owned();
        if reserved(&path) {
            bail!("reserved eStargz entry {}", path.display());
        }
        let link = entry.link_name()?.map(|l| l.into_owned());
        let mut header = entry.header().clone();
        let kind = match header.entry_type() {
            tar::EntryType::Regular => "reg",
            tar::EntryType::Directory => "dir",
            tar::EntryType::Symlink => "symlink",
            tar::EntryType::Link => "hardlink",
            tar::EntryType::Char => "char",
            tar::EntryType::Block => "block",
            tar::EntryType::Fifo => "fifo",
            _ => bail!("unsupported eStargz entry {}", path.display()),
        };
        let mut record = json!({"name":path,"type":kind,"size":entry.size(),"mode":header.mode()?,
            "uid":header.uid()?,"gid":header.gid()?,"modtime":crate::encoding::timestamp(header.mtime()?)?});
        if matches!(kind, "char" | "block") {
            record["devMajor"] = json!(header.device_major()?.unwrap_or(0));
            record["devMinor"] = json!(header.device_minor()?.unwrap_or(0));
        }
        let mut prefix = tar::Builder::new(Vec::new());
        if let Some(fields) = entry.pax_extensions()? {
            let mut pax = vec![];
            for f in fields {
                let f = f?;
                let key = f.key()?;
                if let Some(attr) = key.strip_prefix("SCHILY.xattr.") {
                    record["xattrs"][attr] = json!(STANDARD.encode(f.value_bytes()));
                }
                if !matches!(key, "path" | "linkpath") {
                    pax.push((key, f.value_bytes()));
                }
            }
            prefix.append_pax_extensions(pax)?;
        }
        if let Some(link) = link {
            record["linkName"] = json!(link);
            prefix.append_link(&mut header, path, link)?;
        } else {
            // Use the tar writer for GNU long names. The payload follows
            // this header in the next member, before archive termination.
            prefix.append_data(&mut header, path, io::empty())?;
        }
        self.member(&prefix.get_ref()[..], false)?;
        if entry.size() > 0 {
            ensure!(kind == "reg", "payload on a non-file eStargz entry");
            record["offset"] = json!(self.stream.len());
            let digest = self.member(entry, true)?;
            record["chunkDigest"] = json!(digest);
            record["digest"] = json!(digest);
        }
        self.entries.push(record);
        Ok(())
    }

    fn finish(mut self, store: &Store) -> Result<Layer> {
        let toc = serde_json::to_vec(&json!({"version":1,"entries":self.entries}))?;
        let offset = self.stream.len();
        let mut archive = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_mtime(0);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mode(0o644);
        h.set_size(toc.len() as u64);
        archive.append_data(&mut h, Path::new("stargz.index.json"), &toc[..])?;
        self.member(&archive.into_inner()?[..], false)?;
        // Fixed 51-byte member. FEXTRA contains SG followed by LEN and the
        // hexadecimal TOC offset. The stored deflate block and CRC are empty.
        self.stream.write_all(&[
            0x1f, 0x8b, 8, 4, 0, 0, 0, 0, 0, 255, 26, 0, b'S', b'G', 22, 0,
        ])?;
        write!(self.stream, "{offset:016x}STARGZ")?;
        self.stream
            .write_all(&[1, 0, 0, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0])?;
        let mut blob = store.finish(self.stream, &format!("{LAYER}+gzip"), None)?;
        blob.extra.insert(
            "annotations".into(),
            json!({
                (TOC_DIGEST):format!("sha256:{}",hash(&toc)),
                "io.containers.estargz.uncompressed-size":self.raw_len.to_string()
            }),
        );
        Ok(Layer {
            blob,
            diff_id: format!("sha256:{}", hex::encode(self.diff.finalize())),
        })
    }
}

pub fn encode(store: &Store, d: &Descriptor, level: u8) -> Result<Layer> {
    let mut writer = Writer {
        stream: store.temp()?,
        diff: Sha256::new(),
        raw_len: 0,
        compression: Compression::new(level.into()),
        entries: vec![],
    };
    let mut marker = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_mtime(0);
    h.set_uid(0);
    h.set_gid(0);
    h.set_size(1);
    h.set_mode(0o644);
    marker.append_data(&mut h, ".no.prefetch.landmark", &[0xf][..])?;
    let marker = marker.into_inner()?;
    let mut landmark = tar::Archive::new(marker.as_slice());
    let mut e = landmark.entries()?.next().context("missing landmark")??;
    // The marker is the only reserved entry created by the encoder.
    writer.member(&marker[..512], false)?;
    let offset = writer.stream.len();
    let digest = writer.member(&mut e, true)?;
    writer.entries.push(
        json!({"name":".no.prefetch.landmark","type":"reg","size":1,"offset":offset,
        "mode":420,"digest":digest,"chunkDigest":digest}),
    );
    let mut archive = tar::Archive::new(store.reader(d)?);
    for entry in archive.entries()? {
        writer.entry(&mut entry?)?;
    }
    io::copy(&mut archive.into_inner(), &mut io::sink())?;
    writer.finish(store)
}
