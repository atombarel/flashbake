//! The same OCI layout can live on disk, in S3, or in the GitHub Actions
//! results cache. Only the small index is mutable. Never send a credentials
//! header to a signed object URL or include a signed URL in diagnostic output.
use super::Options;
use crate::{cli, store};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use reqwest::{
    StatusCode, Url,
    blocking::{Client, RequestBuilder, Response},
};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub enum Objects {
    Local(PathBuf),
    Remote(Client, Service),
}
pub enum Service {
    S3 {
        bucket: Box<Bucket>,
        auth: Credentials,
        prefix: String,
        name: String,
        blobs: String,
        manifests: String,
    },
    Actions {
        base: String,
        token: String,
        scope: String,
    },
}

fn take(opts: &mut Options, key: &str, var: &str) -> Option<String> {
    opts.remove(key)
        .or_else(|| env::var(var).ok())
        .filter(|v| !v.is_empty())
}
fn send(req: RequestBuilder) -> Result<Response> {
    Ok(req.send().map_err(|e| e.without_url())?)
}
fn success(response: Response) -> Result<Response> {
    ensure!(
        response.status().is_success(),
        "cache service returned {}",
        response.status()
    );
    Ok(response)
}
fn relative(s: &str) -> Result<()> {
    ensure!(
        !s.starts_with('/') && !s.split('/').any(|p| matches!(p, ".." | ".")),
        "invalid cache object prefix"
    );
    Ok(())
}
const TTL: Duration = Duration::from_secs(3600);
impl Objects {
    pub fn new(kind: &str, opts: &mut Options, export: bool) -> Result<Self> {
        if kind == "local" {
            let field = if export { "dest" } else { "src" };
            let path = opts
                .remove(field)
                .filter(|v| !v.is_empty())
                .with_context(|| format!("local cache requires {field}"))?;
            return Ok(Self::Local(path.into()));
        }
        ensure!(!cli::offline(), "{kind} cache requires network access");
        let timeout = opts
            .remove("timeout")
            .map(|v| humantime::parse_duration(&v))
            .transpose()?
            .unwrap_or(Duration::from_secs(600));
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let service = match kind {
            "s3" => {
                let name = opts.remove("name").unwrap_or_else(|| "flashbake".into());
                let prefix = opts.remove("prefix").unwrap_or_default();
                let blobs = opts
                    .remove("blobs_prefix")
                    .unwrap_or_else(|| "blobs/".into());
                let manifests = opts
                    .remove("manifests_prefix")
                    .unwrap_or_else(|| "manifests/".into());
                for part in [&name, &prefix, &blobs, &manifests] {
                    relative(part)?;
                }
                let bucket = opts
                    .remove("bucket")
                    .filter(|s| !s.is_empty())
                    .context("S3 cache requires bucket")?;
                let region = take(opts, "region", "AWS_REGION")
                    .or_else(|| env::var("AWS_DEFAULT_REGION").ok())
                    .unwrap_or_else(|| "us-east-1".into());
                let endpoint = take(opts, "endpoint_url", "AWS_ENDPOINT_URL_S3")
                    .or_else(|| env::var("AWS_ENDPOINT_URL").ok())
                    .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
                let path = opts
                    .remove("use_path_style")
                    .or_else(|| opts.remove("force_path_style"))
                    .map(|s| s.parse::<bool>())
                    .transpose()?
                    .unwrap_or(false);
                let style = if path {
                    UrlStyle::Path
                } else {
                    UrlStyle::VirtualHost
                };
                let bucket = Bucket::new(endpoint.parse()?, style, bucket, region)?;
                let key = take(opts, "access_key_id", "AWS_ACCESS_KEY_ID")
                    .context("S3 cache requires AWS_ACCESS_KEY_ID")?;
                let secret = take(opts, "secret_access_key", "AWS_SECRET_ACCESS_KEY")
                    .context("S3 cache requires AWS_SECRET_ACCESS_KEY")?;
                let auth = match take(opts, "session_token", "AWS_SESSION_TOKEN") {
                    Some(token) => Credentials::new_with_token(key, secret, token),
                    None => Credentials::new(key, secret),
                };
                Service::S3 {
                    bucket: Box::new(bucket),
                    auth,
                    prefix,
                    name,
                    blobs,
                    manifests,
                }
            }
            "gha" => {
                ensure!(
                    opts.remove("version").as_deref().is_none_or(|v| v == "2"),
                    "GitHub Actions requires cache service v2"
                );
                let base = opts
                    .remove("url_v2")
                    .or_else(|| opts.remove("url"))
                    .or_else(|| env::var("ACTIONS_RESULTS_URL").ok())
                    .context("GitHub cache requires ACTIONS_RESULTS_URL")?;
                let endpoint: Url = base.parse()?;
                ensure!(
                    endpoint.scheme() == "https"
                        || matches!(
                            endpoint.host_str(),
                            Some("localhost" | "127.0.0.1" | "[::1]")
                        ),
                    "GitHub cache requires HTTPS"
                );
                let token = take(opts, "token", "ACTIONS_RUNTIME_TOKEN")
                    .context("GitHub cache requires ACTIONS_RUNTIME_TOKEN")?;
                let scope = opts.remove("scope").unwrap_or_else(|| "flashbake".into());
                Service::Actions { base, token, scope }
            }
            _ => bail!("unsupported object store {kind}"),
        };
        Ok(Self::Remote(client, service))
    }
    pub fn get(&self, path: &str) -> Result<Option<Box<dyn Read>>> {
        let response = match self {
            Self::Local(root) => {
                let path = crate::rootfs::checked_path(root, Path::new(path))?;
                ensure!(!path.is_symlink(), "symlink in cache layout");
                return match File::open(path) {
                    Ok(file) => Ok(Some(Box::new(file))),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e.into()),
                };
            }
            Self::Remote(client, svc @ Service::S3 { bucket, auth, .. }) => {
                let key = svc.key(path);
                send(client.get(bucket.get_object(Some(auth), &key).sign(TTL)))?
            }
            Self::Remote(client, svc @ Service::Actions { .. }) => {
                let Some(url) = svc.download(client, &svc.key(path))? else {
                    return Ok(None);
                };
                send(client.get(url))?
            }
        };
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(Box::new(success(response)?)))
    }

    pub fn metadata(&self, path: &str, bytes: &[u8]) -> Result<()> {
        if let Self::Local(root) = self {
            fs::create_dir_all(root)?;
            return store::atomic(&root.join(path), bytes);
        }
        use std::io::{Seek, Write};
        let mut f = tempfile::tempfile()?;
        f.write_all(bytes)?;
        f.rewind()?;
        self.upload(path, f)
    }
    pub fn put(&self, path: &str, src: &Path) -> Result<()> {
        if let Self::Local(root) = self {
            let dest = crate::rootfs::checked_path(root, Path::new(path))?;
            let parent = store::parent(&dest);
            fs::create_dir_all(parent)?;
            // Never hard-link mutable external files to the private CAS.
            let mut f = tempfile::NamedTempFile::new_in(parent)?;
            io::copy(&mut File::open(src)?, &mut f)?;
            f.persist(&dest)?;
            return Ok(());
        }
        self.upload(path, File::open(src)?)
    }
    fn upload(&self, path: &str, file: File) -> Result<()> {
        let Self::Remote(client, svc) = self else {
            unreachable!()
        };
        let mut key = svc.key(path);
        let size = file.metadata()?.len();
        let mutable = path == "index.json";
        match svc {
            Service::S3 { bucket, auth, .. } => {
                if !mutable {
                    let response =
                        send(client.head(bucket.head_object(Some(auth), &key).sign(TTL)))?;
                    if response.status().is_success()
                        && response
                            .headers()
                            .get("content-length")
                            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                            == Some(size)
                    {
                        return Ok(());
                    }
                }
                let url = bucket.put_object(Some(auth), &key).sign(TTL);
                success(send(client.put(url).body(file))?)?;
            }
            Service::Actions { .. } => {
                if mutable {
                    // GitHub cache entries are immutable. Resolve the newest
                    // completed generation by a restore-key prefix on read.
                    key.push_str(&format!(
                        "-{}",
                        SystemTime::now()
                            .duration_since(SystemTime::UNIX_EPOCH)?
                            .as_nanos()
                    ));
                } else if svc.download(client, &key)?.is_some() {
                    return Ok(());
                }
                let mut data = json!({"key":key,"version":store::hash("flashbake-oci-v1")});
                let created = svc.api(client, "CreateCacheEntry", &data)?;
                if created["ok"] != true && !mutable && svc.download(client, &key)?.is_some() {
                    return Ok(());
                }
                let url = created["signed_upload_url"]
                    .as_str()
                    .context("GitHub cache entry could not be reserved")?;
                upload_blocks(client, url.parse()?, file, size)?;
                data["size_bytes"] = json!(size);
                let done = svc.api(client, "FinalizeCacheEntryUpload", &data)?;
                ensure!(done["ok"] == true, "GitHub cache publication failed");
            }
        }
        Ok(())
    }
}

impl Service {
    fn key(&self, path: &str) -> String {
        match self {
            Self::S3 {
                prefix,
                name,
                blobs,
                manifests,
                ..
            } => {
                if let Some(id) = path.strip_prefix("blobs/sha256/") {
                    format!("{prefix}{blobs}sha256/{id}")
                } else {
                    format!("{prefix}{manifests}{name}/{path}")
                }
            }
            Self::Actions { scope, .. } => {
                format!("flashbake-{}-{}", store::hash(scope), store::hash(path))
            }
        }
    }
    fn api(&self, client: &Client, method: &str, data: &Value) -> Result<Value> {
        let Self::Actions { base, token, .. } = self else {
            unreachable!()
        };
        let url = format!(
            "{}/twirp/github.actions.results.api.v1.CacheService/{method}",
            base.trim_end_matches('/')
        );
        let response = success(send(
            client
                .post(url)
                .bearer_auth(token)
                .header("content-type", "application/json")
                .body(serde_json::to_vec(data)?),
        )?)?;
        Ok(serde_json::from_reader(response.take(1 << 20))?)
    }
    fn download(&self, client: &Client, key: &str) -> Result<Option<String>> {
        let data =
            json!({"key":key,"restore_keys":[key],"version":store::hash("flashbake-oci-v1")});
        let entry = self.api(client, "GetCacheEntryDownloadURL", &data)?;
        if entry["ok"] != true {
            return Ok(None);
        }
        Ok(Some(
            entry["signed_download_url"]
                .as_str()
                .context("missing GitHub cache URL")?
                .into(),
        ))
    }
}

fn upload_blocks(client: &Client, url: Url, mut file: File, size: u64) -> Result<()> {
    const BLOCK: u64 = 8 * 1024 * 1024;
    let put = |url: Url| client.put(url).header("x-ms-version", "2023-11-03");
    if size <= BLOCK {
        success(send(
            put(url).header("x-ms-blob-type", "BlockBlob").body(file),
        )?)?;
        return Ok(());
    }
    let mut list = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>");
    for n in 0..size.div_ceil(BLOCK) {
        let id = base64::engine::general_purpose::STANDARD.encode(n.to_be_bytes());
        let mut part = url.clone();
        part.query_pairs_mut()
            .append_pair("comp", "block")
            .append_pair("blockid", &id);
        let mut block = vec![0; BLOCK.min(size - n * BLOCK) as usize];
        file.read_exact(&mut block)?;
        success(send(put(part).body(block))?)?;
        list.push_str(&format!("<Latest>{id}</Latest>"));
    }
    list.push_str("</BlockList>");
    let mut target = url;
    target.query_pairs_mut().append_pair("comp", "blocklist");
    success(send(
        put(target)
            .header("content-type", "application/xml")
            .body(list),
    )?)?;
    Ok(())
}

#[cfg(test)]
mod objects_tests;
