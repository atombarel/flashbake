//! Explicit, per-registry workload identity fallback. Never follow token redirects.
use super::RegistryAuth;
use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::blocking::{Client, RequestBuilder};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{env, fs::File, io::Read, time::Duration};

#[derive(Debug, PartialEq)]
enum Provider<'a> {
    Ecr(&'a str),
    Google,
    Azure,
}

fn provider(host: &str) -> Option<Provider<'_>> {
    let label = |s: &str| {
        (1..=63).contains(&s.len())
            && !s.starts_with('-')
            && !s.ends_with('-')
            && s.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    };
    if matches!(host, "gcr.io" | "us.gcr.io" | "eu.gcr.io" | "asia.gcr.io")
        || host
            .strip_suffix("-docker.pkg.dev")
            .is_some_and(|s| s.len() <= 56 && label(s))
    {
        return Some(Provider::Google);
    }
    if host
        .strip_suffix(".azurecr.io")
        .is_some_and(|s| (5..=50).contains(&s.len()) && label(s) && !s.contains('-'))
    {
        return Some(Provider::Azure);
    }
    let (account, region) = host
        .strip_suffix(".amazonaws.com")?
        .split_once(".dkr.ecr.")?;
    (account.len() == 12
        && account.bytes().all(|c| c.is_ascii_digit())
        && label(region)
        && region.split('-').count() >= 3
        && region.ends_with(|c: char| c.is_ascii_digit()))
    .then_some(Provider::Ecr(region))
}

fn selected<'a>(host: &'a str, hosts: &str, secure: bool) -> Result<Option<Provider<'a>>> {
    if !hosts.split(',').any(|entry| entry.trim() == host) {
        return Ok(None);
    }
    ensure!(
        secure,
        "cloud registry authentication requires verified HTTPS"
    );
    Ok(Some(
        provider(host).context("unsupported cloud registry host")?,
    ))
}

pub(super) fn resolve(host: &str, secure: bool) -> Result<RegistryAuth> {
    let hosts = env::var("FLASHBAKE_CLOUD_AUTH").unwrap_or_default();
    let Some(provider) = selected(host, &hosts, secure)? else {
        return Ok(RegistryAuth::Anonymous);
    };
    let client = Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?;
    match provider {
        Provider::Google => google(&client),
        Provider::Azure => azure(&client, host),
        Provider::Ecr(region) => ecr(&client, region),
    }
}

fn required(name: &str) -> Result<String> {
    env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .with_context(|| format!("missing {name}"))
}

fn assertion(name: &str) -> Result<String> {
    let mut token = String::new();
    File::open(required(name)?)
        .and_then(|f| f.take(65537).read_to_string(&mut token))
        .map_err(|_| anyhow!("cannot read {name}"))?;
    ensure!(
        token.len() <= 65536 && !token.trim().is_empty(),
        "invalid {name}"
    );
    Ok(token.trim().to_owned())
}

// Do not propagate HTTP bodies, parser diagnostics or request details.
fn send(request: RequestBuilder, service: &str) -> Result<Vec<u8>> {
    let response = request
        .send()
        .map_err(|_| anyhow!("{service} request failed"))?;
    ensure!(
        response.status().is_success(),
        "{service} returned HTTP {}",
        response.status().as_u16()
    );
    let mut bytes = vec![];
    response
        .take(1048577)
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow!("cannot read {service} response"))?;
    ensure!(bytes.len() <= 1048576, "{service} response too large");
    Ok(bytes)
}

fn token(bytes: &[u8], pointer: &str) -> Result<String> {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|v| v.pointer(pointer)?.as_str().map(str::to_owned))
        .filter(|s| !s.trim().is_empty())
        .context("invalid cloud token response")
}

fn google(client: &Client) -> Result<RegistryAuth> {
    let access = if let Ok(access) = required("GOOGLE_OAUTH_ACCESS_TOKEN") {
        access
    } else {
        let audience = required("FLASHBAKE_GOOGLE_AUDIENCE")?;
        let jwt = assertion("FLASHBAKE_GOOGLE_TOKEN_FILE")?;
        let request = google_request(client, &audience, &jwt);
        token(&send(request, "Google STS")?, "/access_token")?
    };
    Ok(RegistryAuth::Basic("oauth2accesstoken".into(), access))
}

fn google_request(client: &Client, audience: &str, jwt: &str) -> RequestBuilder {
    client.post("https://sts.googleapis.com/v1/token").form(&[
        (
            "grant_type",
            "urn:ietf:params:oauth:grant-type:token-exchange",
        ),
        ("audience", audience),
        ("scope", "https://www.googleapis.com/auth/cloud-platform"),
        (
            "requested_token_type",
            "urn:ietf:params:oauth:token-type:access_token",
        ),
        ("subject_token_type", "urn:ietf:params:oauth:token-type:jwt"),
        ("subject_token", jwt),
    ])
}

fn azure(client: &Client, host: &str) -> Result<RegistryAuth> {
    let tenant = required("AZURE_TENANT_ID")?;
    ensure!(
        tenant.len() == 36 && tenant.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'),
        "invalid AZURE_TENANT_ID"
    );
    let id = required("AZURE_CLIENT_ID")?;
    let jwt = assertion("AZURE_FEDERATED_TOKEN_FILE")?;
    azure_exchange(client, host, &tenant, &id, &jwt, send)
}

fn azure_exchange(
    client: &Client,
    host: &str,
    tenant: &str,
    id: &str,
    jwt: &str,
    send: impl Fn(RequestBuilder, &str) -> Result<Vec<u8>>,
) -> Result<RegistryAuth> {
    let request = client
        .post(format!(
            "https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token"
        ))
        .form(&[
            ("grant_type", "client_credentials"),
            ("client_id", id),
            ("scope", "https://containerregistry.azure.net/.default"),
            (
                "client_assertion_type",
                "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
            ),
            ("client_assertion", jwt),
        ]);
    let access = token(&send(request, "Microsoft Entra")?, "/access_token")?;
    let request = client
        .post(format!("https://{host}/oauth2/exchange"))
        .form(&[
            ("grant_type", "access_token"),
            ("service", host),
            ("tenant", tenant),
            ("access_token", &access),
        ]);
    let refresh = token(&send(request, "Azure ACR")?, "/refresh_token")?;
    Ok(RegistryAuth::Basic(
        "00000000-0000-0000-0000-000000000000".into(),
        refresh,
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Credentials {
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
}

fn sts_credentials(bytes: &[u8]) -> Result<Credentials> {
    #[derive(Deserialize)]
    struct Response {
        #[serde(rename = "AssumeRoleWithWebIdentityResult")]
        result: Role,
    }
    #[derive(Deserialize)]
    struct Role {
        #[serde(rename = "Credentials")]
        credentials: Credentials,
    }
    let c = quick_xml::de::from_reader::<_, Response>(bytes)
        .map_err(|_| anyhow!("invalid AWS STS response"))?
        .result
        .credentials;
    ensure!(
        !c.access_key_id.is_empty()
            && !c.secret_access_key.is_empty()
            && c.session_token.as_ref().is_some_and(|s| !s.is_empty()),
        "incomplete AWS STS credentials"
    );
    Ok(c)
}

fn aws_credentials(client: &Client, region: &str) -> Result<Credentials> {
    if env::var_os("AWS_ACCESS_KEY_ID").is_some() || env::var_os("AWS_SECRET_ACCESS_KEY").is_some()
    {
        return Ok(Credentials {
            access_key_id: required("AWS_ACCESS_KEY_ID")?,
            secret_access_key: required("AWS_SECRET_ACCESS_KEY")?,
            session_token: required("AWS_SESSION_TOKEN").ok(),
        });
    }
    let role = required("AWS_ROLE_ARN")?;
    let name = env::var("AWS_ROLE_SESSION_NAME").unwrap_or_else(|_| "flashbake".into());
    let jwt = assertion("AWS_WEB_IDENTITY_TOKEN_FILE")?;
    let request = client
        .post(format!("https://sts.{region}.amazonaws.com/"))
        .form(&[
            ("Action", "AssumeRoleWithWebIdentity"),
            ("Version", "2011-06-15"),
            ("RoleArn", &role),
            ("RoleSessionName", &name),
            ("WebIdentityToken", &jwt),
        ]);
    sts_credentials(&send(request, "AWS STS")?)
}

fn mac(key: &[u8], input: &str) -> Vec<u8> {
    let mut h = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    h.update(input.as_bytes());
    h.finalize().into_bytes().to_vec()
}

// SigV4 for this single fixed AWS JSON operation.
fn ecr_request(client: &Client, region: &str, c: &Credentials, now: &str) -> RequestBuilder {
    let date = &now[..8];
    let host = format!("api.ecr.{region}.amazonaws.com");
    let mut headers = std::collections::BTreeMap::from([
        ("content-type", "application/x-amz-json-1.1"),
        ("host", host.as_str()),
        ("x-amz-date", now),
        (
            "x-amz-target",
            "AmazonEC2ContainerRegistry_V20150921.GetAuthorizationToken",
        ),
    ]);
    if let Some(session) = &c.session_token {
        headers.insert("x-amz-security-token", session);
    }
    let signed = headers.keys().copied().collect::<Vec<_>>().join(";");
    let lines: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let body = "{}";
    let canonical = format!(
        "POST\n/\n\n{lines}\n{signed}\n{}",
        hex::encode(Sha256::digest(body))
    );
    let scope = format!("{date}/{region}/ecr/aws4_request");
    let message = format!(
        "AWS4-HMAC-SHA256\n{now}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical))
    );
    let mut key = format!("AWS4{}", c.secret_access_key).into_bytes();
    for part in scope.split('/') {
        key = mac(&key, part);
    }
    let signature = hex::encode(mac(&key, &message));
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
        c.access_key_id
    );
    let mut request = client
        .post(format!("https://{host}/"))
        .header("authorization", auth);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    request.body(body)
}

fn ecr_auth(bytes: &[u8]) -> Result<RegistryAuth> {
    let encoded = token(bytes, "/authorizationData/0/authorizationToken")?;
    let decoded = STANDARD
        .decode(encoded)
        .ok()
        .and_then(|v| String::from_utf8(v).ok());
    let password = decoded
        .as_deref()
        .and_then(|s| s.strip_prefix("AWS:"))
        .filter(|s| !s.is_empty())
        .context("invalid ECR authorization token")?;
    Ok(RegistryAuth::Basic("AWS".into(), password.into()))
}

fn ecr(client: &Client, region: &str) -> Result<RegistryAuth> {
    let credentials = aws_credentials(client, region)?;
    let now = jiff::Timestamp::now()
        .strftime("%Y%m%dT%H%M%SZ")
        .to_string();
    ecr_auth(&send(
        ecr_request(client, region, &credentials, &now),
        "AWS ECR",
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry_config::{DockerCredential, resolve_auth};

    #[test]
    fn docker_wins_before_any_cloud_lookup() {
        for docker in [
            DockerCredential::UsernamePassword("user".into(), "pass".into()),
            DockerCredential::IdentityToken("identity".into()),
        ] {
            resolve_auth(Some(docker), || panic!("unexpected cloud lookup")).unwrap();
        }
    }

    #[test]
    fn exact_hosts_and_verified_tls_only() {
        assert_eq!(
            provider("123456789012.dkr.ecr.eu-west-1.amazonaws.com"),
            Some(Provider::Ecr("eu-west-1"))
        );
        assert_eq!(provider("myacr.azurecr.io"), Some(Provider::Azure));
        assert_eq!(
            provider("europe-west1-docker.pkg.dev"),
            Some(Provider::Google)
        );
        assert_eq!(
            selected("gcr.io", "eu.gcr.io, gcr.io", true).unwrap(),
            Some(Provider::Google)
        );
        for host in [
            "gcr.io:443",
            "gcr.io.bad",
            "foo.gcr.io",
            "bad@myacr.azurecr.io",
            "a.myacr.azurecr.io",
            "foo.us-docker.pkg.dev",
            "123.dkr.ecr.us-east-1.amazonaws.com",
            "123456789012.dkr.ecr.us-east-1.bad.amazonaws.com",
            "myacr.azurecr.io/",
        ] {
            assert!(selected(host, host, true).is_err(), "{host}");
        }
        assert!(selected("gcr.io", "gcr.io", false).is_err());
        for list in ["", "*", "eu.gcr.io"] {
            assert_eq!(selected("gcr.io", list, true).unwrap(), None);
        }
    }

    #[test]
    fn aws_web_identity_and_signature() {
        let c = sts_credentials(br#"<AssumeRoleWithWebIdentityResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/"><AssumeRoleWithWebIdentityResult><Credentials><AccessKeyId>key</AccessKeyId><SecretAccessKey>secret</SecretAccessKey><SessionToken>session</SessionToken></Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>"#).unwrap();
        let request = ecr_request(&Client::new(), "eu-west-1", &c, "20260101T120000Z")
            .build()
            .unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://api.ecr.eu-west-1.amazonaws.com/"
        );
        assert_eq!(request.headers()["x-amz-security-token"], "session");
        // Independently computed with Python hashlib and hmac.
        assert!(
            request.headers()["authorization"]
                .to_str()
                .unwrap()
                .ends_with(
                    "Signature=569607d1b17d658ebeca9cc1091fb7b1e974546d26f15d3764f90d5806bf7f96"
                )
        );
        let auth =
            ecr_auth(br#"{"authorizationData":[{"authorizationToken":"QVdTOnBhc3M="}]}"#).unwrap();
        assert!(matches!(auth, RegistryAuth::Basic(u,p) if u=="AWS" && p=="pass"));
    }

    fn body(request: &reqwest::blocking::Request) -> &str {
        std::str::from_utf8(request.body().unwrap().as_bytes().unwrap()).unwrap()
    }

    #[test]
    fn google_sts_encodes_assertion_in_body() {
        let request = google_request(
            &Client::new(),
            "//iam.googleapis.com/projects/1",
            "jwt&test",
        )
        .build()
        .unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://sts.googleapis.com/v1/token"
        );
        assert!(body(&request).contains("subject_token=jwt%26test"));
        assert!(body(&request).contains("audience=%2F%2Fiam.googleapis.com"));
    }

    #[test]
    fn azure_exchanges_only_entra_token_at_registry() {
        let auth = azure_exchange(
            &Client::new(),
            "myacr.azurecr.io",
            "tenant",
            "id",
            "assertion-secret",
            |builder, service| {
                let r = builder.build().unwrap();
                if service == "Microsoft Entra" {
                    assert_eq!(
                        r.url().as_str(),
                        "https://login.microsoftonline.com/tenant/oauth2/v2.0/token"
                    );
                    assert!(body(&r).contains("client_assertion=assertion-secret"));
                    Ok(br#"{"access_token":"access"}"#.to_vec())
                } else {
                    assert_eq!(r.url().as_str(), "https://myacr.azurecr.io/oauth2/exchange");
                    assert!(!body(&r).contains("assertion-secret"));
                    assert!(body(&r).contains("access_token=access"));
                    Ok(br#"{"refresh_token":"refresh"}"#.to_vec())
                }
            },
        )
        .unwrap();
        assert!(matches!(auth, RegistryAuth::Basic(_,p) if p=="refresh"));
    }

    #[test]
    fn errors_omit_untrusted_contents() {
        for e in [
            sts_credentials(b"<secret>").err().unwrap(),
            token(br#"{"access_token":{"secret":true}}"#, "/access_token").unwrap_err(),
            ecr_auth(br#"{"authorizationData":[{"authorizationToken":"secret!"}]}"#).unwrap_err(),
        ] {
            assert!(!format!("{e:?}").contains("secret"));
        }
    }
}

#[cfg(test)]
mod cloud_auth_tests;
