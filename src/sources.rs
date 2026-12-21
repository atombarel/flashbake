//! Materialize remote inputs once, before solving stages and platforms. Only
//! user-supplied CLI paths can select host files outside a build context.
use crate::{
    cli::{self, Build},
    context::{ContextFiles, Copy, Ignore},
    platform::Platform,
    rootfs::{Catalog, clean, resolve, unpack_files},
    store::{Descriptor, Image, Store, atomic, hash, hex_digest},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{StatusCode, Url, blocking::Client, header};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tempfile::{NamedTempFile, TempDir};

#[derive(Serialize, Deserialize)]
struct Download {
    blob: Descriptor,
    etag: Option<String>,
    modified: Option<String>,
}

pub fn http(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

pub fn is_git(url: &str) -> bool {
    url.starts_with("git@")
        || url.starts_with("git://")
        || url.starts_with("ssh://")
        || url.starts_with("git+https://")
        || url.starts_with("git+http://")
        || (http(url) || url.starts_with("file://"))
            && url
                .split(['#', '?'])
                .next()
                .is_some_and(|p| p.trim_end_matches('/').ends_with(".git"))
}

/// Keep credentials and signed query parameters out of history and progress.
pub fn display_source(src: &str) -> String {
    if (http(src) || is_git(src))
        && let Ok(mut url) = Url::parse(src)
    {
        url.set_query(None);
        url.set_fragment(None);
        let _ = url.set_username("");
        let _ = url.set_password(None);
        return url.to_string();
    }
    src.to_string()
}

pub fn download(
    store: &Store,
    url: &str,
    checksum: Option<&str>,
    no_cache: bool,
) -> Result<PathBuf> {
    ensure!(http(url), "expected an HTTP(S) URL");
    let expected = checksum.map(hex_digest).transpose()?;
    let dir = store.root.join("http");
    fs::create_dir_all(&dir)?;
    let path = dir.join(hash(url));
    let cached = fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Download>(&b).ok())
        .filter(|item| store.has(&item.blob).unwrap_or(false));
    if let Some(item) = &cached
        && !no_cache
        && checksum == Some(item.blob.digest.as_str())
    {
        return store.path(&item.blob);
    }
    ensure!(!cli::offline(), "offline mode cannot fetch an HTTP source");
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .build()?;
    let mut request = client.get(url);
    if let Some(item) = &cached
        && !no_cache
        && checksum.is_none()
    {
        if let Some(tag) = &item.etag {
            request = request.header(header::IF_NONE_MATCH, tag);
        }
        if let Some(date) = &item.modified {
            request = request.header(header::IF_MODIFIED_SINCE, date);
        }
    }
    let mut response = request
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(reqwest::Error::without_url)?;
    if response.status() == StatusCode::NOT_MODIFIED {
        let item = cached.context("HTTP 304 without cached content")?;
        ensure!(
            checksum.is_none_or(|s| s == item.blob.digest),
            "ADD checksum mismatch"
        );
        return store.path(&item.blob);
    }
    ensure!(
        response.status() == StatusCode::OK,
        "unexpected HTTP source status {}",
        response.status()
    );
    let mut writer = store.temp()?;
    io::copy(&mut response, &mut writer)?;
    if let Some(expected) = expected {
        ensure!(
            hex_digest(&writer.digest())? == expected,
            "ADD checksum mismatch"
        );
    }
    let field = |key| {
        response
            .headers()
            .get(key)
            .and_then(|h| h.to_str().ok())
            .map(str::to_owned)
    };
    let item = Download {
        blob: store.finish(writer, "application/octet-stream", None)?,
        etag: field(header::ETAG),
        modified: field(header::LAST_MODIFIED),
    };
    atomic(&path, &serde_json::to_vec(&item)?)?;
    store.path(&item.blob)
}

pub fn git(
    store: &Store,
    url: &str,
    keep: bool,
    cli_source: bool,
    checksum: Option<&str>,
) -> Result<(TempDir, PathBuf)> {
    let url = url.strip_prefix("git+").unwrap_or(url);
    let local = url.starts_with("file://");
    ensure!(
        cli_source || !local,
        "Dockerfile Git sources cannot select host files"
    );
    ensure!(
        local || !cli::offline(),
        "offline mode cannot fetch a Git source"
    );
    let (base, fragment) = url.split_once('#').unwrap_or((url, ""));
    let (reference, subdir) = fragment.split_once(':').unwrap_or((fragment, ""));
    let (mut reference, mut subdir, mut pin) = (
        reference.to_owned(),
        subdir.to_owned(),
        checksum.map(str::to_owned),
    );
    let (base, query) = base.split_once('?').unwrap_or((base, ""));
    if !query.is_empty() {
        for (k, v) in Url::parse(url)?.query_pairs() {
            match &*k {
                "branch" => reference = format!("refs/heads/{v}"),
                "tag" => reference = format!("refs/tags/{v}"),
                "ref" => reference = v.into_owned(),
                "subdir" => subdir = v.into_owned(),
                "checksum" | "commit" => pin = Some(v.into_owned()),
                _ => bail!("unsupported Git query {k}"),
            }
        }
    }
    ensure!(
        !reference.starts_with('-') && !reference.contains([':', '\n']),
        "invalid Git reference"
    );
    let temp = tempfile::tempdir_in(store.root.join("work"))?;
    let path = temp.path();
    let run = |args: &[&str]| -> Result<Vec<u8>> {
        let mut cmd = Command::new("git");
        // Never allow a caller's enclosing Git checkout to redirect writes
        // from the private build context to their repository or index.
        for key in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_PREFIX",
        ] {
            cmd.env_remove(key);
        }
        cmd.current_dir(path)
            .args(args)
            .stdin(Stdio::null())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env(
                "GIT_ALLOW_PROTOCOL",
                if local { "file" } else { "http:https:git:ssh" },
            );
        let result = cmd
            .output()
            .context("Git sources require the git executable")?;
        ensure!(
            result.status.success(),
            "git {} failed with {}",
            args[0],
            result.status
        );
        Ok(result.stdout)
    };
    run(&["init", "--quiet"])?;
    run(&["remote", "add", "origin", base])?;
    run(&[
        "fetch",
        "--depth=1",
        "--no-tags",
        "origin",
        if reference.is_empty() {
            "HEAD"
        } else {
            &reference
        },
    ])?;
    let head = String::from_utf8(run(&["rev-parse", "FETCH_HEAD^{commit}"])?)?;
    if let Some(pin) = pin {
        ensure!(
            pin.len() >= 7
                && pin.bytes().all(|c| c.is_ascii_hexdigit())
                && head.starts_with(&pin.to_ascii_lowercase()),
            "Git commit checksum mismatch"
        );
    }
    run(&["checkout", "--quiet", "--detach", head.trim()])?;
    if path.join(".gitmodules").is_file() {
        ensure!(!cli::offline(), "offline mode cannot fetch Git submodules");
        run(&["submodule", "update", "--init", "--recursive", "--depth=1"])?;
    }
    if !keep {
        fs::remove_dir_all(path.join(".git"))?;
        for entry in walkdir::WalkDir::new(path).follow_links(false) {
            let entry = entry?;
            if entry.file_name() == ".git" && entry.file_type().is_file() {
                fs::remove_file(entry.path())?;
            }
        }
    }
    let root = resolve(path, &clean(Path::new(&subdir))?)?;
    ensure!(root.is_dir(), "missing Git subdirectory");
    Ok((temp, root))
}

/// Detect tar by its header checksum, not a filename suffix. A gzip or xz
/// stream which contains an ordinary file is still a file for local ADD.
pub fn tar_reader(path: &Path) -> Result<Option<Box<dyn Read>>> {
    let decoded = crate::archive::decoded(File::open(path)?)?;
    let mut input = BufReader::new(decoded);
    let mut block = [0; 512];
    if input.read_exact(&mut block).is_err() {
        return Ok(None);
    }
    let h = tar::Header::from_byte_slice(&block);
    let sum = block
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                32
            } else {
                *b as u32
            }
        })
        .sum::<u32>();
    if h.cksum().ok() != Some(sum) && !block.iter().all(|b| *b == 0) {
        return Ok(None);
    }
    Ok(Some(Box::new(io::Cursor::new(block).chain(input))))
}

enum NamedContext {
    Directory(PathBuf),
    Image(String),
    Layout(PathBuf),
}

#[derive(Default)]
pub struct Inputs {
    pub file: PathBuf,
    stdin: Option<NamedTempFile>,
    recipe: Option<NamedTempFile>,
    temps: Vec<TempDir>,
    named: BTreeMap<String, NamedContext>,
    catalogs: BTreeMap<PathBuf, Catalog>,
}

impl Inputs {
    fn directory(
        &mut self,
        store: &Store,
        raw: &str,
        keep_git: bool,
        no_cache: bool,
    ) -> Result<PathBuf> {
        if is_git(raw) || raw.starts_with("file://") {
            let (tmp, path) = git(store, raw, keep_git, true, None)?;
            self.temps.push(tmp);
            return Ok(path);
        }
        let file = if raw == "-" {
            self.stdin
                .as_ref()
                .context("missing stdin")?
                .path()
                .to_owned()
        } else if http(raw) {
            download(store, raw, None, no_cache)?
        } else {
            ensure!(!raw.contains("://"), "unknown context protocol");
            let path = Path::new(raw)
                .canonicalize()
                .with_context(|| format!("opening context {raw}"))?;
            ensure!(path.is_dir(), "expected a build context directory");
            return Ok(path);
        };
        let dir = tempfile::tempdir_in(store.root.join("work"))?;
        if let Some(input) = tar_reader(&file)? {
            let mut catalog = unpack_files(input, dir.path())?;
            catalog.normalize_context_owners();
            self.catalogs.insert(dir.path().canonicalize()?, catalog);
        } else {
            // A plain Dockerfile on stdin or HTTP has an empty filesystem context.
            let mut recipe = NamedTempFile::new_in(store.root.join("work"))?;
            io::copy(&mut File::open(file)?, &mut recipe)?;
            recipe.flush()?;
            self.file = recipe.path().to_owned();
            self.recipe = Some(recipe);
        }
        let path = dir.path().to_owned();
        self.temps.push(dir);
        Ok(path)
    }

    pub fn prepare(store: &Store, opts: &mut Build) -> Result<Self> {
        let mut inputs = Self::default();
        let stdin_file = opts.file.as_deref() == Some(Path::new("-"));
        let stdin_context = opts.context == Path::new("-");
        ensure!(
            !stdin_context || !stdin_file,
            "cannot read both Dockerfile and context from stdin"
        );
        if stdin_file || stdin_context {
            let mut file = NamedTempFile::new_in(store.root.join("work"))?;
            io::copy(&mut io::stdin().lock(), &mut file)?;
            file.rewind()?;
            inputs.stdin = Some(file);
        }
        let raw = opts.context.to_str().context("invalid context path")?;
        let remote = stdin_context || http(raw) || is_git(raw) || raw.starts_with("file://");
        let keep = opts
            .args()
            .get("BUILDKIT_CONTEXT_KEEP_GIT_DIR")
            .is_some_and(|v| matches!(v.as_str(), "1" | "true"));
        let root = inputs.directory(store, raw, keep, opts.no_cache)?;
        if let Some(path) = &opts.file {
            inputs.file = if stdin_file {
                inputs.stdin.as_ref().unwrap().path().to_owned()
            } else if remote {
                resolve(&root, &clean(path)?)?
            } else {
                path.to_owned()
            };
        } else if inputs.file.as_os_str().is_empty() {
            let default = resolve(&root, Path::new("Dockerfile"))?;
            let lower = resolve(&root, Path::new("dockerfile"))?;
            inputs.file = if !default.exists() && lower.exists() {
                lower
            } else {
                default
            };
        }
        ensure!(
            inputs.file.is_file(),
            "missing Dockerfile {}",
            inputs.file.display()
        );
        opts.context = root.canonicalize()?;
        for entry in &opts.contexts {
            let (name, src) = entry
                .split_once('=')
                .context("--build-context requires NAME=SOURCE")?;
            ensure!(
                !name.is_empty() && !src.is_empty() && src != "-" && !name.contains(['/', ':']),
                "invalid named build context"
            );
            let context = if let Some(image) = src.strip_prefix("docker-image://") {
                NamedContext::Image(image.to_owned())
            } else if let Some(layout) = src.strip_prefix("oci-layout://") {
                NamedContext::Layout(PathBuf::from(layout))
            } else {
                let saved = inputs.file.clone();
                let dir = inputs.directory(store, src, keep, opts.no_cache)?;
                ensure!(inputs.file == saved, "named HTTP contexts must be archives");
                NamedContext::Directory(dir)
            };
            ensure!(
                inputs
                    .named
                    .insert(name.to_ascii_lowercase(), context)
                    .is_none(),
                "duplicate build context {name}"
            );
        }
        Ok(inputs)
    }

    pub fn metadata(&self, root: &Path) -> Option<&Catalog> {
        self.catalogs.get(root)
    }
    pub fn stdin(&self) -> Option<&Path> {
        self.stdin.as_ref().map(|t| t.path())
    }

    pub fn named(
        &self,
        store: &Store,
        name: &str,
        platform: &Platform,
        opts: &Build,
    ) -> Result<Option<Image>> {
        let Some(context) = self.named.get(&name.to_ascii_lowercase()) else {
            return Ok(None);
        };
        let image = match context {
            NamedContext::Image(reference) => crate::registry::base(
                store,
                reference,
                platform,
                opts.pull,
                cli::offline(),
                opts.docker_source,
                None,
            )?,
            NamedContext::Layout(path) => {
                let mut file = tempfile::tempfile_in(store.root.join("work"))?;
                let mut tar = tar::Builder::new(&mut file);
                tar.follow_symlinks(false);
                tar.append_dir_all("", path)?;
                tar.into_inner()?;
                file.rewind()?;
                crate::archive::selected(store.import(file, Some(platform))?)?.image(store)?
            }
            NamedContext::Directory(root) => {
                let ignore = Ignore::load(root, &root.join("Dockerfile"))?;
                let untracked = store.untracked();
                let files = ContextFiles {
                    root,
                    ignore: &ignore,
                    store: &untracked,
                    source_catalog: self.metadata(root),
                };
                let mut image = Image::empty(platform);
                let spec = Copy {
                    sources: vec![".".into()],
                    dest: "/".into(),
                    ..Default::default()
                };
                let (layer, _) = files.copy(
                    &image,
                    &mut Catalog::default(),
                    &spec,
                    opts.no_cache,
                    Some(1),
                )?;
                image.append(&layer);
                image
            }
        };
        Ok(Some(image))
    }
}

#[cfg(test)]
pub(crate) mod http_fixture;
#[cfg(test)]
mod sources_tests;
