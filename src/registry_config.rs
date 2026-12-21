//! Registry policy is host-scoped, including credentials, TLS and mirror use.
mod cloud_auth;

use anyhow::{Context, Result, ensure};
use docker_credential::{DockerCredential, get_credential};
use oci_client::{
    Reference,
    blocking::Client,
    client::{ClientConfig, ClientProtocol},
    errors::OciDistributionError as Error,
    secrets::RegistryAuth,
    transport,
};
use serde::Deserialize;
use std::{collections::BTreeMap, env, fs, path::PathBuf, time::Duration};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    http: bool,
    insecure: bool,
    mirrors: Vec<String>,
    certs_dir: Option<PathBuf>,
    retries: Option<u8>,
}

fn settings(host: &str) -> Result<Settings> {
    let path = env::var_os("FLASHBAKE_REGISTRY_CONFIG").map(PathBuf::from);
    let mut result = if let Some(path) = path {
        let mut all: BTreeMap<String, Settings> = serde_json::from_slice(
            &fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
        )
        .context("invalid registry configuration")?;
        all.remove(host).unwrap_or_default()
    } else {
        Settings::default()
    };
    if let Ok(insecure) = env::var("FLASHBAKE_INSECURE_REGISTRIES") {
        result.http |= insecure.split(',').any(|entry| entry.trim() == host);
    }
    if let Ok(mirrors) = env::var("FLASHBAKE_REGISTRY_MIRRORS") {
        for entry in mirrors.split(',') {
            let (origin, mirror) = entry
                .split_once('=')
                .context("registry mirror must be host=mirror")?;
            if origin.trim() == host {
                result.mirrors.push(mirror.trim().to_owned());
            }
        }
    }
    Ok(result)
}

pub fn sources(image: &Reference) -> Result<Vec<Reference>> {
    let mut sources = Vec::new();
    for mirror in settings(image.registry())?.mirrors {
        let endpoint = mirror.trim_end_matches('/');
        ensure!(
            !endpoint.is_empty()
                && !endpoint.contains(['@', '?', '#'])
                && !endpoint.contains("://"),
            "mirror must be a registry hostname with optional port and repository prefix"
        );
        let (host, prefix) = endpoint.split_once('/').unwrap_or((endpoint, ""));
        ensure!(
            !host.is_empty() && !host.starts_with('.') && !host.contains('\\'),
            "invalid mirror host"
        );
        let repository = if prefix.is_empty() {
            image.repository().to_owned()
        } else {
            format!("{prefix}/{}", image.repository())
        };
        let reference = if let Some(digest) = image.digest() {
            Reference::with_digest(host.into(), repository, digest.into())
        } else {
            Reference::with_tag(
                host.into(),
                repository,
                image.tag().unwrap_or("latest").into(),
            )
        };
        sources.push(reference);
    }
    sources.push(image.clone());
    Ok(sources)
}

fn certificates(
    host: &str,
    settings: &Settings,
) -> Result<(Vec<reqwest::Certificate>, Option<reqwest::Identity>)> {
    let mut dirs = Vec::new();
    if let Some(path) = &settings.certs_dir {
        dirs.push(path.clone());
    } else if let Some(base) = env::var_os("FLASHBAKE_CERTS_DIR") {
        dirs.push(PathBuf::from(base).join(host));
    } else {
        if let Some(config) = env::var_os("DOCKER_CONFIG")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".docker")))
        {
            dirs.push(config.join("certs.d").join(host));
        }
        dirs.push(PathBuf::from("/etc/docker/certs.d").join(host));
    }
    let mut roots = vec![];
    let mut identity = None;
    for dir in dirs {
        if !dir.try_exists()? && settings.certs_dir.is_none() {
            continue;
        }
        for item in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let path = item?.path();
            match path.extension().and_then(|s| s.to_str()) {
                Some("crt") => {
                    let certs = reqwest::Certificate::from_pem_bundle(&fs::read(&path)?)?;
                    ensure!(!certs.is_empty(), "invalid CA file {}", path.display());
                    roots.extend(certs);
                }
                Some("cert") => {
                    ensure!(identity.is_none(), "multiple client identities for {host}");
                    let mut pem = fs::read(&path)?;
                    pem.push(b'\n');
                    pem.extend(
                        fs::read(path.with_extension("key"))
                            .context("missing client private key")?,
                    );
                    identity =
                        Some(reqwest::Identity::from_pem(&pem).context("invalid client identity")?);
                }
                _ => {}
            }
        }
    }
    Ok((roots, identity))
}

pub struct Registry {
    pub client: Client,
    pub auth: RegistryAuth,
    retries: u8,
}

pub fn missing(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<Error>(),
        Some(Error::ServerError { code: 404, .. } | Error::RegistryError { code: 404, .. })
    )
}

/// A server or CDN may cancel an HTTP/2 stream or close the connection
/// while the request is sent (mcr.microsoft.com answers "stream no longer
/// needed"). The request never completed, so it can be sent again.
fn http2_refused(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut source = Some(err);
    while let Some(e) = source {
        if let Some(h2) = e.downcast_ref::<h2::Error>() {
            return h2.reason().is_some_and(|r| {
                [
                    h2::Reason::NO_ERROR,
                    h2::Reason::CANCEL,
                    h2::Reason::REFUSED_STREAM,
                    h2::Reason::INTERNAL_ERROR,
                    h2::Reason::ENHANCE_YOUR_CALM,
                ]
                .contains(&r)
            });
        }
        source = e.source();
    }
    false
}

fn transient(e: &anyhow::Error) -> bool {
    let status = |c: u16| matches!(c, 408 | 425 | 429 | 500..=599);
    match e.downcast_ref::<Error>() {
        Some(
            Error::AuthenticationFailure { status: code, .. }
            | Error::ServerError { code, .. }
            | Error::RegistryError { code, .. },
        ) => status(*code),
        Some(Error::TransportError(_)) => true,
        Some(Error::RequestError(err)) => {
            err.is_timeout()
                || err.is_connect()
                || err.is_body()
                || err.status().is_some_and(|s| status(s.as_u16()))
                || http2_refused(err)
        }
        Some(Error::IoError(err)) => matches!(
            err.kind(),
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::UnexpectedEof
        ),
        _ => false,
    }
}

pub fn is_transient(err: &anyhow::Error) -> bool {
    transient(err)
}

fn resolve_auth(
    docker: Option<DockerCredential>,
    fallback: impl FnOnce() -> Result<RegistryAuth>,
) -> Result<RegistryAuth> {
    match docker {
        Some(DockerCredential::UsernamePassword(user, pass)) => Ok(RegistryAuth::Basic(user, pass)),
        Some(DockerCredential::IdentityToken(token)) => Ok(RegistryAuth::Bearer(token)),
        None => fallback(),
    }
}

impl Registry {
    pub fn retry<T>(&self, mut operation: impl FnMut() -> Result<T>) -> Result<T> {
        for attempt in 0..self.retries {
            match operation() {
                Err(e) if transient(&e) => {
                    std::thread::sleep(Duration::from_millis(150 << attempt.min(5)))
                }
                result => return result,
            }
        }
        operation()
    }

    pub fn open(image: &Reference) -> Result<Self> {
        let host = image.registry();
        let server = if host == "docker.io" {
            "https://index.docker.io/v1/"
        } else {
            host
        };
        let settings = settings(host)?;
        let (roots, identity) = certificates(host, &settings)?;
        let local = matches!(host.split(':').next(), Some("localhost" | "127.0.0.1"))
            || host.starts_with("[::1]");
        let plain = settings.http
            || (local && roots.is_empty() && identity.is_none() && !settings.insecure);
        ensure!(
            !plain || identity.is_none(),
            "cannot use client TLS certificates over HTTP"
        );
        let auth = resolve_auth(get_credential(server).ok(), || {
            cloud_auth::resolve(host, !plain && !settings.insecure)
        })?;
        let config = ClientConfig {
            protocol: if plain {
                ClientProtocol::Http
            } else {
                ClientProtocol::Https
            },
            connect_timeout: Some(Duration::from_secs(15)),
            read_timeout: Some(Duration::from_secs(120)),
            ..Default::default()
        };
        let client = if roots.is_empty() && identity.is_none() && !settings.insecure {
            Client::new(config)
        } else {
            // The OCI client handles challenges and token scopes. Restrict
            // private TLS material and any certificate exception to this exact
            // origin, including when blobs are redirected to object storage.
            let origin =
                reqwest::Url::parse(&format!("https://{}", image.resolve_registry()))?.origin();
            let builder = || {
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(Duration::from_secs(15))
                    .read_timeout(Duration::from_secs(120))
            };
            let mut custom = builder()
                .tls_certs_merge(roots)
                .danger_accept_invalid_certs(settings.insecure);
            if let Some(identity) = identity {
                custom = custom.identity(identity);
            }
            let private = custom.build()?;
            let public = builder().build()?;
            let service = tower::service_fn(move |request: transport::Request| {
                let (private, public, origin) = (private.clone(), public.clone(), origin.clone());
                async move {
                    let redirects = request
                        .extensions()
                        .get::<transport::NoRedirect>()
                        .is_none();
                    let mut request = reqwest::Request::try_from(request)?;
                    for _ in 0..10 {
                        let client = if request.url().origin() == origin {
                            &private
                        } else {
                            &public
                        };
                        let get = request.method() == http::Method::GET;
                        let response = client
                            .execute(request)
                            .await
                            .map_err(reqwest::Error::without_url)?;
                        if redirects
                            && get
                            && response.status().is_redirection()
                            && let Some(location) = response.headers().get(http::header::LOCATION)
                        {
                            let url = response.url().join(location.to_str()?)?;
                            if url.scheme() != "https" {
                                return Err::<_, transport::BoxError>(
                                    "refusing insecure blob redirect".into(),
                                );
                            }
                            request = reqwest::Request::new(http::Method::GET, url);
                            continue;
                        }
                        let url = response.url().as_str().parse::<http::Uri>()?;
                        let mut out = http::Response::from(response).map(transport::Body::wrap);
                        out.extensions_mut().insert(transport::EffectiveUrl(url));
                        return Ok(out);
                    }
                    Err("too many registry redirects".into())
                }
            });
            Client::new_with_transport(config, service)
        };
        Ok(Self {
            client,
            auth,
            retries: settings.retries.unwrap_or(3).min(8),
        })
    }
}

#[cfg(test)]
pub(crate) mod config_tests;
