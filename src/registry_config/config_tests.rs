use super::*;
use oci_client::errors::OciEnvelope;
use std::{
    cell::Cell,
    io::ErrorKind,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

/// A plain HTTP, anonymous client that reads no environment, credential
/// store or certificate directory. Tests of other modules use it to talk to
/// the fake registry in `store::fixture`.
pub(crate) fn plain_registry(retries: u8) -> Registry {
    Registry {
        client: Client::new(ClientConfig {
            protocol: ClientProtocol::Http,
            ..Default::default()
        }),
        auth: RegistryAuth::Anonymous,
        retries,
    }
}

// Throwaway self-signed P-256 material generated for these tests only.
const CA: &str = "-----BEGIN CERTIFICATE-----
MIIBhTCCASugAwIBAgIUWnJ2z4R/acOGKi23iKQdXRKd3uQwCgYIKoZIzj0EAwIw
FzEVMBMGA1UEAwwMZmxhc2hiYWtlLWNhMCAXDTI2MTIyMTExNDEzNFoYDzIxMjYx
MTI3MTE0MTM0WjAXMRUwEwYDVQQDDAxmbGFzaGJha2UtY2EwWTATBgcqhkjOPQIB
BggqhkjOPQMBBwNCAATxRFaJ1dPIruQz8FZ28bWBV9eiL0F2Uyju0F4j9VwrwVhc
VJeO6LygQp/ZoTBkK72wmdX3aUYFpIfOqweZIUP5o1MwUTAdBgNVHQ4EFgQUSc6y
46AF/LQCy75QWIavmSNNE1MwHwYDVR0jBBgwFoAUSc6y46AF/LQCy75QWIavmSNN
E1MwDwYDVR0TAQH/BAUwAwEB/zAKBggqhkjOPQQDAgNIADBFAiAHT8WEo0aueZUy
nBWPS/p8Q15lT9cq5/1/obgymeJIUAIhAKtGi1pMst8dwSppnfz8cqRqj1epJW53
LDeHf3CAq7YD
-----END CERTIFICATE-----
";
const CLIENT_CERT: &str = "-----BEGIN CERTIFICATE-----
MIIBiDCCAS+gAwIBAgIUe1uyMTuQ9ogOPaBu99A0YkzojAkwCgYIKoZIzj0EAwIw
GTEXMBUGA1UEAwwOZmxhc2hiYWtlLXRlc3QwIBcNMjYxMjIxMTE0MTM0WhgPMjEy
NjExMjcxMTQxMzRaMBkxFzAVBgNVBAMMDmZsYXNoYmFrZS10ZXN0MFkwEwYHKoZI
zj0CAQYIKoZIzj0DAQcDQgAEvRzR3fnS4eE/U8MODSO+yL+302ptWxb+pD/Cagmy
zFZN6BTAP93MjIOe8uIPK2WWQy1On9CQHkUmfxwoJ2ziEqNTMFEwHQYDVR0OBBYE
FK3VzU5nYSHkdZTyUVoi8DxOWDXRMB8GA1UdIwQYMBaAFK3VzU5nYSHkdZTyUVoi
8DxOWDXRMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDRwAwRAIgOkYscx+y
XDodi6rCRvNLLUnuyoWftUWH1BUpSMJfz2ECIDzEGEhCwtNiv/7KAUepHQ0tniRq
wGmrEgA12tRVCftW
-----END CERTIFICATE-----
";
const CLIENT_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQguc1JElW1yqSyEcov
zXL+7P/93C0WmzEIpaN+ItNgKeKhRANCAAS9HNHd+dLh4T9Tww4NI77Iv7fTam1b
Fv6kP8JqCbLMVk3oFMA/3cyMg57y4g8rZZZDLU6f0JAeRSZ/HCgnbOIS
-----END PRIVATE KEY-----
";

fn with_certs(dir: &Path) -> Settings {
    Settings {
        certs_dir: Some(dir.to_owned()),
        ..Default::default()
    }
}

fn certs(files: &[(&str, &str)]) -> Result<(Vec<reqwest::Certificate>, Option<reqwest::Identity>)> {
    let dir = tempfile::tempdir().unwrap();
    for (name, data) in files {
        fs::write(dir.path().join(name), data).unwrap();
    }
    certificates("registry.example", &with_certs(dir.path()))
}

fn message(result: Result<impl Sized>) -> String {
    format!("{:#}", result.err().expect("expected an error"))
}

#[test]
fn explicit_certs_dir_must_exist() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("absent");
    let err = message(certificates("registry.example", &with_certs(&missing)));
    assert!(
        err.starts_with(&format!("reading {}", missing.display())),
        "{err}"
    );
}

#[test]
fn empty_certs_dir_adds_no_trust_and_no_identity() {
    let (roots, identity) = certs(&[]).unwrap();
    assert!(roots.is_empty());
    assert!(identity.is_none());
}

#[test]
fn crt_files_add_every_certificate_of_the_bundle() {
    let (roots, identity) = certs(&[
        ("ca.crt", CA),
        ("bundle.crt", &format!("{CA}{CLIENT_CERT}")),
    ])
    .unwrap();
    assert_eq!(roots.len(), 3);
    assert!(identity.is_none());
}

#[test]
fn files_with_other_extensions_are_ignored() {
    let (roots, identity) = certs(&[
        ("ca.pem", "garbage"),
        ("client.key", "garbage"),
        ("README", "garbage"),
        ("ca.crt.bak", "garbage"),
    ])
    .unwrap();
    assert!(roots.is_empty());
    assert!(identity.is_none());
}

#[test]
fn crt_without_any_certificate_is_rejected() {
    let err = message(certs(&[("ca.crt", "not a certificate\n")]));
    assert!(err.starts_with("invalid CA file"), "{err}");
    assert!(err.ends_with("ca.crt"), "{err}");
}

#[test]
fn client_cert_and_key_form_one_identity() {
    let (roots, identity) =
        certs(&[("client.cert", CLIENT_CERT), ("client.key", CLIENT_KEY)]).unwrap();
    assert!(roots.is_empty(), "a client certificate is not a trust root");
    assert!(identity.is_some());
}

#[test]
fn client_cert_without_key_is_rejected() {
    let err = message(certs(&[("client.cert", CLIENT_CERT)]));
    assert!(err.starts_with("missing client private key"), "{err}");
}

#[test]
fn two_client_identities_for_one_host_are_rejected() {
    let err = message(certs(&[
        ("a.cert", CLIENT_CERT),
        ("a.key", CLIENT_KEY),
        ("b.cert", CLIENT_CERT),
        ("b.key", CLIENT_KEY),
    ]));
    assert_eq!(err, "multiple client identities for registry.example");
}

#[test]
fn unparsable_client_identity_is_rejected_without_its_contents() {
    let err = message(certs(&[
        ("client.cert", "secret-cert"),
        ("client.key", "secret-key"),
    ]));
    assert!(err.starts_with("invalid client identity"), "{err}");
    assert!(!err.contains("secret"), "{err}");
}

fn server(code: u16) -> anyhow::Error {
    Error::ServerError {
        code,
        url: "https://registry.example/v2/".into(),
        message: String::new(),
    }
    .into()
}

fn registry_error(code: u16) -> anyhow::Error {
    Error::RegistryError {
        code,
        envelope: OciEnvelope { errors: vec![] },
        url: "https://registry.example/v2/".into(),
    }
    .into()
}

#[test]
fn only_404_server_and_registry_errors_mean_missing() {
    assert!(missing(&server(404)));
    assert!(missing(&registry_error(404)));
    assert!(missing(&server(404).context("pulling manifest")));
    for e in [
        server(401),
        server(403),
        registry_error(400),
        server(500),
        Error::UnauthorizedError { url: "u".into() }.into(),
        anyhow::anyhow!("404"),
        std::io::Error::from(ErrorKind::NotFound).into(),
    ] {
        assert!(!missing(&e), "{e:#}");
    }
}

#[test]
fn retryable_status_codes_are_transient() {
    for code in [408, 425, 429, 500, 502, 503, 504, 599] {
        assert!(is_transient(&server(code)), "{code}");
        assert!(is_transient(&registry_error(code)), "{code}");
        let auth: anyhow::Error = Error::AuthenticationFailure {
            status: code,
            reason: String::new(),
        }
        .into();
        assert!(is_transient(&auth), "{code}");
    }
    for code in [200, 301, 400, 401, 403, 404, 409, 413, 499, 600] {
        assert!(!is_transient(&server(code)), "{code}");
        assert!(!is_transient(&registry_error(code)), "{code}");
        let auth: anyhow::Error = Error::AuthenticationFailure {
            status: code,
            reason: String::new(),
        }
        .into();
        assert!(!is_transient(&auth), "{code}");
    }
}

#[test]
fn transient_detection_sees_through_added_context() {
    let e = server(503)
        .context("fetching sha256:abc")
        .context("pulling base");
    assert!(is_transient(&e));
}

#[test]
fn only_connection_level_io_errors_are_transient() {
    for kind in [
        ErrorKind::ConnectionReset,
        ErrorKind::TimedOut,
        ErrorKind::UnexpectedEof,
    ] {
        let e: anyhow::Error = Error::IoError(kind.into()).into();
        assert!(is_transient(&e), "{kind:?}");
    }
    for kind in [
        ErrorKind::PermissionDenied,
        ErrorKind::NotFound,
        ErrorKind::InvalidData,
        ErrorKind::ConnectionRefused,
    ] {
        let e: anyhow::Error = Error::IoError(kind.into()).into();
        assert!(!is_transient(&e), "{kind:?}");
    }
    // A bare io::Error is not an OCI client error.
    assert!(!is_transient(
        &std::io::Error::from(ErrorKind::TimedOut).into()
    ));
}

#[test]
fn transport_errors_are_transient_and_other_errors_are_not() {
    let e: anyhow::Error = Error::TransportError("connection closed".into()).into();
    assert!(is_transient(&e));
    for e in [
        Error::UnauthorizedError { url: "u".into() }.into(),
        Error::ImageManifestNotFoundError("x".into()).into(),
        anyhow::anyhow!("HTTP 503"),
    ] {
        assert!(!is_transient(&e), "{e:#}");
    }
}

#[test]
fn refused_connections_are_transient_request_errors() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let err = reqwest::blocking::get(format!("http://127.0.0.1:{port}/v2/")).unwrap_err();
    assert!(err.is_connect(), "{err}");
    assert!(is_transient(&Error::RequestError(err).into()));
}

#[test]
fn docker_credentials_map_to_registry_auth_exactly() {
    let auth = resolve_auth(
        Some(DockerCredential::UsernamePassword(
            "user".into(),
            "p:ss".into(),
        )),
        || unreachable!(),
    )
    .unwrap();
    assert!(matches!(auth, RegistryAuth::Basic(u, p) if u == "user" && p == "p:ss"));
    let auth = resolve_auth(
        Some(DockerCredential::IdentityToken("tok".into())),
        || unreachable!(),
    )
    .unwrap();
    assert!(matches!(auth, RegistryAuth::Bearer(t) if t == "tok"));
}

#[test]
fn without_docker_credentials_the_fallback_decides() {
    let auth = resolve_auth(None, || Ok(RegistryAuth::Anonymous)).unwrap();
    assert!(matches!(auth, RegistryAuth::Anonymous));
    let err = resolve_auth(None, || anyhow::bail!("missing AZURE_TENANT_ID")).unwrap_err();
    assert_eq!(err.to_string(), "missing AZURE_TENANT_ID");
}

#[test]
fn retry_runs_once_when_retries_are_disabled() {
    let calls = Cell::new(0);
    let err = plain_registry(0)
        .retry(|| -> Result<()> {
            calls.set(calls.get() + 1);
            Err(server(503))
        })
        .unwrap_err();
    assert_eq!(calls.get(), 1);
    assert!(is_transient(&err));
}

#[test]
fn retry_never_repeats_a_permanent_error() {
    let calls = Cell::new(0);
    let err = plain_registry(8)
        .retry(|| -> Result<()> {
            calls.set(calls.get() + 1);
            Err(server(401))
        })
        .unwrap_err();
    assert_eq!(calls.get(), 1);
    assert!(err.to_string().contains("code: 401"), "{err}");
}

#[test]
fn retry_returns_the_first_success() {
    let calls = Cell::new(0);
    let value = plain_registry(3)
        .retry(|| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                Err(server(503))
            } else {
                Ok(42)
            }
        })
        .unwrap();
    assert_eq!((value, calls.get()), (42, 2));
}

#[test]
fn retry_gives_up_after_the_configured_attempts() {
    let calls = AtomicUsize::new(0);
    let err = plain_registry(1)
        .retry(|| -> Result<()> {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            Err(server(500 + n as u16))
        })
        .unwrap_err();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    // The caller sees the last failure, not the first.
    assert!(err.to_string().contains("code: 501"), "{err}");
}

#[test]
fn registry_config_rejects_unknown_keys() {
    // A misspelled policy key must not silently fall back to the default.
    let err = serde_json::from_str::<BTreeMap<String, Settings>>(
        r#"{"r.example":{"insecure_tls":true}}"#,
    )
    .err()
    .unwrap();
    assert!(
        err.to_string().contains("unknown field `insecure_tls`"),
        "{err}"
    );
}

/// Like hyper::Error, whose source is the h2 error.
#[derive(Debug)]
struct Http2(h2::Error);
impl std::fmt::Display for Http2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("http2 error")
    }
}
impl std::error::Error for Http2 {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

#[test]
fn refused_http2_streams_can_be_sent_again() {
    let wrapped = |reason| Http2(h2::Error::from(reason));
    for reason in [
        h2::Reason::CANCEL,
        h2::Reason::REFUSED_STREAM,
        h2::Reason::NO_ERROR,
    ] {
        assert!(http2_refused(&wrapped(reason)), "{reason:?}");
    }
    for reason in [h2::Reason::PROTOCOL_ERROR, h2::Reason::FRAME_SIZE_ERROR] {
        assert!(!http2_refused(&wrapped(reason)), "{reason:?}");
    }
    assert!(!http2_refused(&std::io::Error::other("plain")));
}
