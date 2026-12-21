//! ADD and inline COPY inputs are collected in a single layer. Temporary
//! directories stay alive until all file data has been read and hashed.
use crate::{
    context::{ContextFiles, Copy, Ignore, Item},
    rootfs::{Catalog, unpack_files},
    sources::{download, git, http, is_git, tar_reader},
    store::{Image, Layer},
    vars::{Vars, expand, heredoc},
};
use anyhow::{Context, Result, bail, ensure};
use parse_dockerfile::Source;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub struct Add {
    pub remote: bool,
    pub checksum: Option<String>,
    pub keep_git: bool,
    pub unpack: Option<bool>,
    pub inline: BTreeMap<usize, (String, String)>,
}

impl Add {
    pub fn sources(
        &mut self,
        sources: &[Source<'_>],
        text: &str,
        vars: &Vars,
        escape: char,
    ) -> Result<Vec<String>> {
        let mut paths = Vec::new();
        for src in sources {
            match src {
                Source::Path(p) => paths.push(expand(&p.value, vars, escape)?),
                Source::HereDoc(doc) => {
                    let name = text[doc.span.end..]
                        .lines()
                        .next()
                        .context("missing heredoc delimiter")?
                        .trim_start_matches('\t');
                    filename(name)?;
                    let value = if doc.expand {
                        heredoc(&doc.value, vars, escape)?
                    } else {
                        doc.value.to_string()
                    };
                    self.inline.insert(paths.len(), (name.to_owned(), value));
                    paths.push(format!("<<{name}"));
                }
                _ => bail!("unsupported COPY source"),
            }
        }
        Ok(paths)
    }

    pub fn apply(
        &self,
        files: &ContextFiles<'_>,
        image: &Image,
        view: &mut Catalog,
        spec: &Copy,
        no_cache: bool,
        gzip: Option<u8>,
    ) -> Result<(Layer, bool)> {
        let store = files.store;
        let mut temps = Vec::new();
        let mut items: BTreeMap<PathBuf, Item> = BTreeMap::new();
        let mut part = spec.clone();
        let work = store.root.join("work");
        if spec.sources.len() > 1 && !part.dest.ends_with('/') {
            part.dest.push('/');
        }
        ensure!(
            self.checksum.is_none() || spec.sources.len() == 1,
            "--checksum requires a single source"
        );
        for (i, src) in spec.sources.iter().enumerate() {
            if let Some((name, data)) = self.inline.get(&i) {
                ensure!(
                    self.checksum.is_none(),
                    "--checksum requires a remote source"
                );
                let dir = tempfile::tempdir_in(&work)?;
                let dest = dir.path().join(name);
                fs::write(&dest, data)?;
                fs::set_permissions(&dest, fs::Permissions::from_mode(0o644))?;
                part.sources = vec![name.clone()];
                let local = ContextFiles {
                    root: dir.path(),
                    store,
                    ignore: &Ignore::default(),
                    source_catalog: None,
                };
                items.extend(local.collect(image, view, &part)?);
                temps.push(dir);
            } else if self.remote && is_git(src) {
                let (dir, root) = git(store, src, self.keep_git, false, self.checksum.as_deref())?;
                part.sources = vec![".".into()];
                let source = ContextFiles {
                    root: &root,
                    store,
                    ignore: &Ignore::default(),
                    source_catalog: None,
                };
                items.extend(source.collect(image, view, &part)?);
                temps.push(dir);
            } else if self.remote && http(src) {
                let file = download(store, src, self.checksum.as_deref(), no_cache)?;
                let dir = tempfile::tempdir_in(&work)?;
                let catalog = if self.unpack == Some(true) {
                    part.sources = vec![".".into()];
                    Some(unpack_files(
                        tar_reader(&file)?.context("remote ADD --unpack requires a tar archive")?,
                        dir.path(),
                    )?)
                } else {
                    let url = reqwest::Url::parse(src)?;
                    let name = url
                        .path_segments()
                        .and_then(|mut s| s.next_back())
                        .unwrap_or("");
                    ensure!(
                        !name.is_empty() || !part.dest.ends_with('/'),
                        "cannot infer ADD filename from URL"
                    );
                    let name = if name.is_empty() { "download" } else { name };
                    filename(name)?;
                    let dest = dir.path().join(name);
                    fs::copy(&file, &dest)?;
                    fs::set_permissions(&dest, fs::Permissions::from_mode(0o600))?;
                    part.sources = vec![name.to_owned()];
                    None
                };
                let source = ContextFiles {
                    root: dir.path(),
                    store,
                    ignore: &Ignore::default(),
                    source_catalog: catalog.as_ref(),
                };
                items.extend(source.collect(image, view, &part)?);
                temps.push(dir);
            } else {
                ensure!(
                    self.checksum.is_none(),
                    "--checksum requires a remote source"
                );
                ensure!(!self.keep_git, "--keep-git-dir requires a Git source");
                if !self.remote {
                    part.sources = vec![src.clone()];
                    items.extend(files.collect(image, view, &part)?);
                    continue;
                }
                let matches = files.expand(src)?;
                ensure!(!matches.is_empty(), "ADD {src}: no files matched");
                let mut local = part.clone();
                if matches.len() > 1 && !local.dest.ends_with('/') {
                    local.dest.push('/');
                }
                for (original, path) in matches {
                    if self.unpack != Some(false)
                        && path.is_file()
                        && let Some(reader) = tar_reader(&path)?
                    {
                        let dir = tempfile::tempdir_in(&work)?;
                        let catalog = unpack_files(reader, dir.path())?;
                        local.sources = vec![".".into()];
                        let src = ContextFiles {
                            root: dir.path(),
                            ignore: &Ignore::default(),
                            source_catalog: Some(&catalog),
                            store,
                        };
                        items.extend(src.collect(image, view, &local)?);
                        temps.push(dir);
                    } else {
                        local.sources = vec![
                            original
                                .strip_prefix(files.root)?
                                .to_str()
                                .context("invalid source path")?
                                .to_owned(),
                        ];
                        if local.sources[0].is_empty() {
                            local.sources[0] = ".".into();
                        }
                        items.extend(files.collect(image, view, &local)?);
                    }
                }
            }
        }
        files.layer(
            items.into_values().collect(),
            gzip,
            no_cache,
            image.windows(),
        )
    }
}

fn filename(name: &str) -> Result<()> {
    ensure!(
        Path::new(name).file_name().is_some_and(|s| s == name) && !name.contains(['/', '\0']),
        "invalid source filename"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heredoc_and_download_names_are_single_components() {
        for name in ["file", "a.tar.gz", "...", ".hidden", "with space", "%2e%2e"] {
            assert!(filename(name).is_ok(), "{name:?}");
        }
        for name in [
            "",
            ".",
            "..",
            "a/b",
            "/etc/passwd",
            "../x",
            "dir/",
            "nul\0byte",
        ] {
            assert!(filename(name).is_err(), "{name:?}");
        }
    }
}

#[cfg(test)]
mod add_tests;
