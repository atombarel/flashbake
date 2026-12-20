//! Streaming imports. Never unpack untrusted archive paths to the host.
//! Even with a warm CAS, every referenced blob must be in this archive.
use crate::{
    bundle::{Bundle, NAME, Named, REF},
    platform::Platform,
    registry,
    store::{
        BlobWriter, CONFIG, Committed, Descriptor, DigestWriter, Image, LAYER, Store, hex_digest,
    },
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

/// bsdtar rounds a gzip stream on stdout up to a full tape block with
/// zeroes. Consume and verify every gzip member, including its CRC, but
/// don't try to parse final block padding as another gzip header.
fn gzip<R: BufRead>(input: R) -> impl Read {
    use flate2::bufread::GzDecoder;
    struct Members<R>(Option<GzDecoder<R>>);
    impl<R: BufRead> Read for Members<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            while let Some(member) = self.0.as_mut() {
                let read = member.read(buf)?;
                if read != 0 {
                    return Ok(read);
                }
                let mut input = self.0.take().unwrap().into_inner();
                if input.fill_buf()?.first() == Some(&0) {
                    loop {
                        let bytes = input.fill_buf()?;
                        if bytes.is_empty() {
                            return Ok(0);
                        }
                        if bytes.iter().any(|&b| b != 0) {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid gzip padding",
                            ));
                        }
                        let n = bytes.len();
                        input.consume(n);
                    }
                }
                if !input.fill_buf()?.is_empty() {
                    self.0 = Some(GzDecoder::new(input));
                }
            }
            Ok(0)
        }
    }
    Members(Some(GzDecoder::new(input)))
}

/// Context, ADD, OCI and docker save archives use the same compression
/// detection. The first read on stdin may contain just one byte.
pub fn decoded<'a>(mut source: impl Read + 'a) -> Result<Box<dyn Read + 'a>> {
    let mut magic = Vec::with_capacity(6);
    source.by_ref().take(6).read_to_end(&mut magic)?;
    let input = BufReader::with_capacity(256 * 1024, io::Cursor::new(magic.clone()).chain(source));
    let decoded: Box<dyn Read + 'a> = if magic.starts_with(&[0x1f, 0x8b]) {
        Box::new(gzip(input))
    } else if magic.starts_with(b"BZh") {
        Box::new(bzip2::bufread::MultiBzDecoder::new(input))
    } else if magic.starts_with(b"\xfd7zXZ\0") {
        Box::new(lzma_rust2::XzReader::new_mem_limit(input, true, 256 * 1024))
    } else if magic.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Box::new(zstd::Decoder::with_buffer(input)?)
    } else {
        Box::new(input)
    };
    Ok(decoded)
}

fn json<T: serde::de::DeserializeOwned>(reader: impl Read) -> Result<T> {
    Ok(serde_json::from_reader(reader.take(16 * 1024 * 1024))?)
}

#[derive(Deserialize)]
struct Legacy {
    #[serde(rename = "Config")]
    config: PathBuf,
    #[serde(rename = "RepoTags")]
    tags: Option<Vec<String>>,
    #[serde(rename = "Layers")]
    layers: Vec<PathBuf>,
}

fn read_legacy(
    store: &Store,
    records: Vec<Legacy>,
    files: &BTreeMap<PathBuf, Descriptor>,
) -> Result<Vec<Named>> {
    let get = |path: &Path| -> Result<Descriptor> {
        files
            .get(&crate::rootfs::clean(path)?)
            .cloned()
            .with_context(|| format!("missing archive member {}", path.display()))
    };
    let mut groups = vec![];
    for record in records {
        let config = get(&record.config)?;
        if let Some(id) = record.config.file_stem().and_then(|v| v.to_str())
            && id.len() == 64
            && id.bytes().all(|b| b.is_ascii_hexdigit())
        {
            ensure!(
                hex_digest(&config.digest)? == id,
                "invalid Docker configuration digest"
            );
        }
        let descriptor = config;
        let config: Value = json(&store.read(&descriptor)?[..])?;
        let platform = Platform::from_config(&config, None)?;
        let mut image = Image {
            config,
            layers: vec![],
            source_layers: 0,
            evidence: Default::default(),
            docker_layers: 0,
        };
        for (i, path) in record.layers.iter().enumerate() {
            let mut d = get(path)?;
            let mut magic = [0; 4];
            File::open(store.path(&d)?)?.read_exact(&mut magic)?;
            d.media_type = if magic.starts_with(&[0x1f, 0x8b]) {
                format!("{LAYER}+gzip")
            } else if magic == [0x28, 0xb5, 0x2f, 0xfd] {
                format!("{LAYER}+zstd")
            } else {
                LAYER.to_owned()
            };
            let diff_id = if d.media_type == LAYER {
                d.digest.clone()
            } else {
                let mut digest = DigestWriter::new(io::sink());
                io::copy(&mut store.reader(&d)?, &mut digest)?;
                digest.digest()
            };
            ensure!(
                image.config["rootfs"]["diff_ids"][i] == diff_id,
                "invalid Docker layer diff ID for {}",
                path.display()
            );
            image.layers.push(d);
        }
        image.validate(&platform)?;
        let names = record
            .tags
            .unwrap_or_default()
            .iter()
            .map(|s| registry::tag(s))
            .collect::<Result<_>>()?;
        groups.push(Named {
            bundle: Bundle::single(crate::encoding::document(
                store,
                descriptor,
                image.layers,
                true,
                &BTreeMap::new(),
            )?),
            names,
        });
    }
    Ok(groups)
}

fn read_layout(store: &Store, index: Value, received: &HashSet<String>) -> Result<Vec<Named>> {
    let mut groups: BTreeMap<Option<String>, Vec<Bundle>> = BTreeMap::new();
    for entry in index["manifests"].as_array().context("missing OCI index")? {
        let name = entry["annotations"][NAME]
            .as_str()
            .or_else(|| entry["annotations"][REF].as_str())
            .filter(|s| hex_digest(s).is_err())
            .map(registry::tag)
            .transpose()?;
        let mut d: Descriptor = serde_json::from_value(entry.clone())?;
        if let Some(Value::Object(annotations)) = d.extra.get_mut("annotations") {
            annotations.remove(NAME);
            annotations.remove(REF);
            if annotations.is_empty() {
                d.extra.remove("annotations");
            }
        }
        ensure!(
            received.contains(&d.digest),
            "OCI archive is missing {}",
            d.digest
        );
        let bundle = Bundle::read(store, d)?;
        for d in bundle.blobs() {
            ensure!(
                received.contains(&d.digest) && store.has(d)?,
                "OCI archive is missing {}",
                d.digest
            );
        }
        let group = groups.entry(name).or_default();
        if !group.iter().any(|b| b.root.digest == bundle.root.digest) {
            group.push(bundle);
        }
    }
    let mut results = Vec::<Named>::new();
    for (name, parts) in groups {
        let annotations = if name.is_none() && !index["annotations"].is_null() {
            serde_json::from_value(index["annotations"].clone())?
        } else {
            BTreeMap::new()
        };
        let bundle = Bundle::combine(store, parts, false, &annotations, false)?;
        if let Some(old) = results
            .iter_mut()
            .find(|r| r.bundle.root.digest == bundle.root.digest)
        {
            old.names.extend(name);
        } else {
            results.push(Named {
                bundle,
                names: name.into_iter().collect(),
            });
        }
    }
    Ok(results)
}

impl Store {
    pub fn import(&self, input: impl Read, platform: Option<&Platform>) -> Result<Vec<Named>> {
        self.import_with(input, platform, |_, src, dest| {
            io::copy(src, dest)?;
            Ok(())
        })
    }

    pub fn import_with(
        &self,
        input: impl Read,
        platform: Option<&Platform>,
        mut copy: impl FnMut(&Descriptor, &mut dyn Read, &mut BlobWriter) -> Result<()>,
    ) -> Result<Vec<Named>> {
        let mut index: Option<Value> = None;
        let mut legacy = None;
        let mut files = BTreeMap::new();
        let mut received = HashSet::new();
        let mut archive = tar::Archive::new(decoded(input)?);
        for entry in archive.entries()? {
            let mut entry = entry?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let p = crate::rootfs::clean(&entry.path()?)?;
            if p == Path::new("index.json") {
                ensure!(index.is_none(), "duplicate OCI index");
                index = Some(json(entry)?);
            } else if p == Path::new("manifest.json") {
                ensure!(legacy.is_none(), "duplicate Docker manifest");
                legacy = Some(json(entry)?);
            } else if let Ok(id) = p.strip_prefix("blobs/sha256") {
                let expected = Descriptor {
                    digest: format!("sha256:{}", id.to_str().context("non-UTF8 blob ID")?),
                    size: entry.size(),
                    media_type: String::new(),
                    extra: Default::default(),
                };
                hex_digest(&expected.digest)?;
                let mut writer = self.temp()?;
                copy(&expected, &mut entry, &mut writer)?;
                let d = self.finish(writer, "", Some(&expected))?;
                received.insert(d.digest.clone());
                files.insert(p, d);
            } else if p != Path::new("oci-layout") && index.is_none() {
                // Docker's older format can put manifest.json last.
                let mut writer = self.temp()?;
                io::copy(&mut entry, &mut writer)?;
                let d = self.finish(writer, CONFIG, None)?;
                ensure!(
                    files.insert(p, d).is_none(),
                    "duplicate Docker archive path"
                );
            }
        }
        io::copy(&mut archive.into_inner(), &mut io::sink())?;
        let groups = if let Some(index) = index {
            read_layout(self, index, &received)?
        } else {
            read_legacy(
                self,
                legacy.context("no OCI index or Docker manifest in archive")?,
                &files,
            )?
        };
        let mut result = Vec::new();
        for mut group in groups {
            if let Some(p) = platform {
                let Some(image) = group.bundle.select(self, p)? else {
                    continue;
                };
                group.bundle = Bundle::single(image.clone());
            }
            if group.bundle.images().next().is_some() {
                result.push(group);
            }
        }
        ensure!(!result.is_empty(), "no matching image in archive");
        Ok(result)
    }
}

pub fn only(mut groups: Vec<Named>) -> Result<Bundle> {
    ensure!(
        groups.len() == 1,
        "archive contains multiple images, omit --tag or select a platform"
    );
    Ok(groups.pop().unwrap().bundle)
}

pub fn selected(groups: Vec<Named>) -> Result<Committed> {
    let bundle = only(groups)?;
    let mut images = bundle.images();
    let first = images.next().context("no image in archive")?.clone();
    ensure!(images.next().is_none(), "multiple images match platform");
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct Trickle<'a>(&'a [u8]);
    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let count = buf.len().min(1);
            self.0.read(&mut buf[..count])
        }
    }

    #[test]
    fn short_reads_and_multiple_gzip_members() {
        let data = b"contents of a tar stream";
        let mut gz = Vec::new();
        for part in data.chunks(7) {
            let mut writer = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::fast());
            writer.write_all(part).unwrap();
            writer.finish().unwrap();
        }
        gz.extend([0; 31]);
        let zstd = zstd::encode_all(&data[..], 1).unwrap();
        for input in [&data[..], &gz, &zstd] {
            let mut bytes = vec![];
            decoded(Trickle(input))
                .unwrap()
                .read_to_end(&mut bytes)
                .unwrap();
            assert_eq!(bytes, data);
        }
        gz.push(7);
        let mut decoded = decoded(Trickle(&gz)).unwrap();
        assert!(io::copy(&mut decoded, &mut io::sink()).is_err());
    }
}
