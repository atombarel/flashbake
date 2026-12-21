use super::*;
use std::{
    cell::Cell,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
};

const STS_OK: &str = "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult><Credentials><AccessKeyId>AKIA</AccessKeyId><SecretAccessKey>s3cr3t</SecretAccessKey><SessionToken>sess</SessionToken></Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>";

fn creds(session: Option<&str>) -> Credentials {
    Credentials {
        access_key_id: "AKIDEXAMPLE".into(),
        secret_access_key: "secret".into(),
        session_token: session.map(Into::into),
    }
}

fn basic(auth: RegistryAuth) -> (String, String) {
    match auth {
        RegistryAuth::Basic(u, p) => (u, p),
        _ => panic!("expected basic auth"),
    }
}

fn body(request: &reqwest::blocking::Request) -> &str {
    std::str::from_utf8(request.body().unwrap().as_bytes().unwrap()).unwrap()
}

#[test]
fn every_supported_gcr_host_is_google() {
    for host in [
        "gcr.io",
        "us.gcr.io",
        "eu.gcr.io",
        "asia.gcr.io",
        "us-docker.pkg.dev",
    ] {
        assert_eq!(provider(host), Some(Provider::Google), "{host}");
    }
    for host in [
        "jp.gcr.io",
        "GCR.IO",
        "-docker.pkg.dev",
        "us_east-docker.pkg.dev",
        "Us-docker.pkg.dev",
    ] {
        assert_eq!(provider(host), None, "{host}");
    }
}

#[test]
fn artifact_registry_location_is_bounded_to_56_characters() {
    let ok = format!("{}-docker.pkg.dev", "a".repeat(56));
    let long = format!("{}-docker.pkg.dev", "a".repeat(57));
    assert_eq!(provider(&ok), Some(Provider::Google));
    assert_eq!(provider(&long), None);
    assert_eq!(
        provider("us--docker.pkg.dev"),
        None,
        "label must not end with a hyphen"
    );
}

#[test]
fn azure_registry_names_follow_acr_rules() {
    for name in ["abcde", &"a".repeat(50), "acr01"] {
        assert_eq!(
            provider(&format!("{name}.azurecr.io")),
            Some(Provider::Azure),
            "{name}"
        );
    }
    for name in ["abcd", &"a".repeat(51), "my-acr", "MyAcr", "my_acr", ""] {
        assert_eq!(provider(&format!("{name}.azurecr.io")), None, "{name}");
    }
    assert_eq!(provider("myacr.azurecr.cn"), None);
}

#[test]
fn ecr_hosts_need_a_12_digit_account_and_a_real_region() {
    for (host, region) in [
        ("000000000000.dkr.ecr.us-east-1.amazonaws.com", "us-east-1"),
        (
            "123456789012.dkr.ecr.us-gov-west-1.amazonaws.com",
            "us-gov-west-1",
        ),
        (
            "123456789012.dkr.ecr.ap-southeast-12.amazonaws.com",
            "ap-southeast-12",
        ),
    ] {
        assert_eq!(provider(host), Some(Provider::Ecr(region)), "{host}");
    }
    for host in [
        "1234567890123.dkr.ecr.us-east-1.amazonaws.com",
        "12345678901a.dkr.ecr.us-east-1.amazonaws.com",
        "123456789012.dkr.ecr.us-east.amazonaws.com",
        "123456789012.dkr.ecr.useast1.amazonaws.com",
        "123456789012.dkr.ecr.us-east-x.amazonaws.com",
        "123456789012.dkr.ecr.US-EAST-1.amazonaws.com",
        "123456789012.dkr.ecr.cn-north-1.amazonaws.com.cn",
        "123456789012.dkr.ecr-fips.us-east-1.amazonaws.com",
        "123456789012.dkr.ecr..amazonaws.com",
        "x.123456789012.dkr.ecr.us-east-1.amazonaws.com",
        "dkr.ecr.us-east-1.amazonaws.com",
    ] {
        assert_eq!(provider(host), None, "{host}");
    }
}

#[test]
fn ecr_region_is_taken_from_the_host_verbatim() {
    // The region is interpolated into STS and ECR URLs, so it must stay a DNS label.
    let host = "123456789012.dkr.ecr.eu-west-1.amazonaws.com";
    let Some(Provider::Ecr(region)) = provider(host) else {
        panic!("expected ECR");
    };
    assert_eq!(region, "eu-west-1");
    assert_eq!(
        provider("123456789012.dkr.ecr.eu-west-1/x.amazonaws.com"),
        None
    );
    assert_eq!(
        provider("123456789012.dkr.ecr.eu-west-1@evil.amazonaws.com"),
        None
    );
}

#[test]
fn selection_matches_whole_trimmed_list_entries() {
    assert_eq!(
        selected("myacr.azurecr.io", " gcr.io ,\tmyacr.azurecr.io ", true).unwrap(),
        Some(Provider::Azure)
    );
    for list in [
        "xmyacr.azurecr.io",
        "myacr.azurecr.io.evil",
        "gcr.io;myacr.azurecr.io",
        "MYACR.AZURECR.IO",
    ] {
        assert_eq!(
            selected("myacr.azurecr.io", list, true).unwrap(),
            None,
            "{list}"
        );
    }
}

#[test]
fn unselected_hosts_are_anonymous_even_over_plain_http() {
    assert_eq!(selected("localhost:5000", "gcr.io", false).unwrap(), None);
}

#[test]
fn selected_host_over_unverified_transport_is_refused() {
    let err = selected("myacr.azurecr.io", "myacr.azurecr.io", false).unwrap_err();
    assert_eq!(
        err.to_string(),
        "cloud registry authentication requires verified HTTPS"
    );
}

#[test]
fn selected_unknown_host_is_refused() {
    let err = selected("registry.example", "registry.example", true).unwrap_err();
    assert_eq!(err.to_string(), "unsupported cloud registry host");
}

#[test]
fn token_reads_a_non_blank_string_at_the_pointer() {
    assert_eq!(
        token(br#"{"access_token":"abc"}"#, "/access_token").unwrap(),
        "abc"
    );
    assert_eq!(
        token(br#"{"a":[{"b":" x "}]}"#, "/a/0/b").unwrap(),
        " x ",
        "the value is not trimmed"
    );
    for bytes in [
        &br#"{"access_token":""}"#[..],
        br#"{"access_token":"  \n"}"#,
        br#"{"access_token":null}"#,
        br#"{"access_token":42}"#,
        br#"{"access_token":["abc"]}"#,
        br#"{"refresh_token":"abc"}"#,
        br#"["abc"]"#,
        b"access_token=abc",
        b"",
        b"\xff\xfe",
    ] {
        let err = token(bytes, "/access_token").unwrap_err();
        assert_eq!(err.to_string(), "invalid cloud token response");
    }
}

#[test]
fn sts_credentials_parse_all_three_fields() {
    let c = sts_credentials(STS_OK.as_bytes()).unwrap();
    assert_eq!(c.access_key_id, "AKIA");
    assert_eq!(c.secret_access_key, "s3cr3t");
    assert_eq!(c.session_token.as_deref(), Some("sess"));
}

#[test]
fn sts_credentials_without_a_session_token_are_incomplete() {
    for xml in [
        STS_OK.replace("<SessionToken>sess</SessionToken>", ""),
        STS_OK.replace(
            "<SessionToken>sess</SessionToken>",
            "<SessionToken></SessionToken>",
        ),
        STS_OK.replace(
            "<AccessKeyId>AKIA</AccessKeyId>",
            "<AccessKeyId></AccessKeyId>",
        ),
        STS_OK.replace(
            "<SecretAccessKey>s3cr3t</SecretAccessKey>",
            "<SecretAccessKey/>",
        ),
    ] {
        let err = sts_credentials(xml.as_bytes())
            .err()
            .expect("expected an error");
        assert_eq!(err.to_string(), "incomplete AWS STS credentials", "{xml}");
    }
}

#[test]
fn malformed_sts_responses_hide_their_contents() {
    for xml in [
        STS_OK.replace("<AccessKeyId>AKIA</AccessKeyId>", ""),
        STS_OK.replace("AssumeRoleWithWebIdentityResult", "Other"),
        "<ErrorResponse><Error><Message>s3cr3t</Message></Error></ErrorResponse>".into(),
        STS_OK[..STS_OK.len() / 2].to_owned(),
        String::new(),
    ] {
        let err = sts_credentials(xml.as_bytes())
            .err()
            .expect("expected an error");
        assert_eq!(format!("{err:#}"), "invalid AWS STS response", "{xml}");
    }
}

#[test]
fn ecr_token_keeps_colons_in_the_password() {
    // "AWS:pa:ss" in base64.
    let (user, pass) = basic(
        ecr_auth(br#"{"authorizationData":[{"authorizationToken":"QVdTOnBhOnNz"}]}"#).unwrap(),
    );
    assert_eq!((user.as_str(), pass.as_str()), ("AWS", "pa:ss"));
}

#[test]
fn ecr_token_must_be_base64_of_aws_user_and_a_password() {
    for token in [
        "dXNlcjpwYXNz", // user:pass
        "QVdTOg==",     // AWS:
        "QVdT",         // AWS
        "YXdzOnBhc3M=", // aws:pass
        "//79",         // not UTF-8
        "QVdTOnBhc3M",  // unpadded
    ] {
        let json = format!(r#"{{"authorizationData":[{{"authorizationToken":"{token}"}}]}}"#);
        let err = ecr_auth(json.as_bytes()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid ECR authorization token",
            "{token}"
        );
    }
    for json in [
        r#"{"authorizationData":[]}"#,
        r#"{"authorizationData":{"0":{}}}"#,
        "{}",
    ] {
        let err = ecr_auth(json.as_bytes()).unwrap_err();
        assert_eq!(err.to_string(), "invalid cloud token response", "{json}");
    }
}

#[test]
fn hmac_matches_rfc_4231_test_case_2() {
    assert_eq!(
        hex::encode(mac(b"Jefe", "what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
}

#[test]
fn ecr_request_without_session_token_signs_four_headers() {
    let request = ecr_request(
        &Client::new(),
        "us-east-1",
        &creds(None),
        "20260101T120000Z",
    )
    .build()
    .unwrap();
    let headers = request.headers();
    assert!(headers.get("x-amz-security-token").is_none());
    assert_eq!(request.method(), reqwest::Method::POST);
    assert_eq!(
        request.url().as_str(),
        "https://api.ecr.us-east-1.amazonaws.com/"
    );
    assert_eq!(body(&request), "{}");
    assert_eq!(headers["content-type"], "application/x-amz-json-1.1");
    assert_eq!(headers["x-amz-date"], "20260101T120000Z");
    assert_eq!(
        headers["x-amz-target"],
        "AmazonEC2ContainerRegistry_V20150921.GetAuthorizationToken"
    );
    // Independently computed with Python hashlib and hmac.
    assert_eq!(
        headers["authorization"],
        "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20260101/us-east-1/ecr/aws4_request, \
         SignedHeaders=content-type;host;x-amz-date;x-amz-target, \
         Signature=3f8404f538409315268ff18b83bf6232dc64a76b5dc4c8c0304ec1aa3943b697"
    );
}

#[test]
fn ecr_request_never_sends_the_secret_key() {
    let request = ecr_request(
        &Client::new(),
        "us-east-1",
        &creds(Some("sess")),
        "20260101T120000Z",
    )
    .build()
    .unwrap();
    let signed = request.headers()["authorization"].to_str().unwrap();
    assert!(
        signed.contains(
            "SignedHeaders=content-type;host;x-amz-date;x-amz-security-token;x-amz-target,"
        )
    );
    for (_, value) in request.headers() {
        assert!(!value.to_str().unwrap().contains("secret"), "{value:?}");
    }
    assert!(!body(&request).contains("secret"));
}

#[test]
fn ecr_signature_depends_on_time_region_and_key() {
    let sign = |region: &str, c: &Credentials, now: &str| {
        let request = ecr_request(&Client::new(), region, c, now).build().unwrap();
        request.headers()["authorization"]
            .to_str()
            .unwrap()
            .to_owned()
    };
    let base = sign("us-east-1", &creds(None), "20260101T120000Z");
    assert_eq!(base, sign("us-east-1", &creds(None), "20260101T120000Z"));
    let other_key = Credentials {
        secret_access_key: "other".into(),
        ..creds(None)
    };
    for other in [
        sign("us-east-1", &creds(None), "20260101T120001Z"),
        sign("us-east-2", &creds(None), "20260101T120000Z"),
        sign("us-east-1", &other_key, "20260101T120000Z"),
        sign("us-east-1", &creds(Some("s")), "20260101T120000Z"),
    ] {
        assert_ne!(base, other);
    }
}

#[test]
fn azure_exchange_sends_registry_service_and_tenant() {
    let auth = azure_exchange(
        &Client::new(),
        "myacr.azurecr.io",
        "00000000-1111-2222-3333-444444444444",
        "client-id",
        "jwt",
        |builder, service| {
            let r = builder.build().unwrap();
            assert_eq!(r.method(), reqwest::Method::POST);
            Ok(if service == "Microsoft Entra" {
                let b = body(&r);
                assert!(b.contains("grant_type=client_credentials"), "{b}");
                assert!(b.contains("client_id=client-id"), "{b}");
                assert!(
                    b.contains("scope=https%3A%2F%2Fcontainerregistry.azure.net%2F.default"),
                    "{b}"
                );
                br#"{"access_token":"a&b"}"#.to_vec()
            } else {
                assert_eq!(service, "Azure ACR");
                let b = body(&r);
                assert!(b.contains("grant_type=access_token"), "{b}");
                assert!(b.contains("service=myacr.azurecr.io"), "{b}");
                assert!(
                    b.contains("tenant=00000000-1111-2222-3333-444444444444"),
                    "{b}"
                );
                assert!(b.contains("access_token=a%26b"), "{b}");
                br#"{"refresh_token":"refresh"}"#.to_vec()
            })
        },
    )
    .unwrap();
    assert_eq!(
        basic(auth),
        (
            "00000000-0000-0000-0000-000000000000".into(),
            "refresh".into()
        )
    );
}

#[test]
fn azure_entra_failure_stops_before_the_registry_exchange() {
    let calls = Cell::new(0);
    let err = azure_exchange(
        &Client::new(),
        "myacr.azurecr.io",
        "t",
        "id",
        "jwt",
        |_, service| {
            calls.set(calls.get() + 1);
            assert_eq!(service, "Microsoft Entra");
            anyhow::bail!("Microsoft Entra returned HTTP 401")
        },
    )
    .unwrap_err();
    assert_eq!(calls.get(), 1);
    assert_eq!(err.to_string(), "Microsoft Entra returned HTTP 401");
}

#[test]
fn azure_exchange_requires_both_tokens() {
    let calls = Cell::new(0);
    let err = azure_exchange(
        &Client::new(),
        "myacr.azurecr.io",
        "t",
        "id",
        "jwt",
        |_, _| {
            calls.set(calls.get() + 1);
            Ok(br#"{"token":"x"}"#.to_vec())
        },
    )
    .unwrap_err();
    assert_eq!(calls.get(), 1, "no exchange without an Entra access token");
    assert_eq!(err.to_string(), "invalid cloud token response");
    let err = azure_exchange(
        &Client::new(),
        "myacr.azurecr.io",
        "t",
        "id",
        "jwt",
        |_, service| {
            Ok(if service == "Microsoft Entra" {
                br#"{"access_token":"a"}"#.to_vec()
            } else {
                br#"{"access_token":"not a refresh token"}"#.to_vec()
            })
        },
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "invalid cloud token response");
}

/// Answer one HTTP request with `status` and `body`, then close.
fn serve_once(status: &str, body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/token?secret=query",
        listener.local_addr().unwrap()
    );
    let status = status.to_owned();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) <= 2 {
                break;
            }
        }
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(&body);
    });
    url
}

#[test]
fn send_returns_the_body_of_a_successful_response() {
    let url = serve_once("200 OK", b"{\"access_token\":\"t\"}".to_vec());
    let bytes = send(Client::new().get(url), "Test").unwrap();
    assert_eq!(bytes, b"{\"access_token\":\"t\"}");
}

#[test]
fn send_reports_only_the_status_of_a_failed_response() {
    let url = serve_once("403 Forbidden", b"secret-body".to_vec());
    let err = send(Client::new().get(url), "Test").unwrap_err();
    assert_eq!(format!("{err:#}"), "Test returned HTTP 403");
}

#[test]
fn send_accepts_exactly_one_mebibyte() {
    let url = serve_once("200 OK", vec![b'a'; 1 << 20]);
    assert_eq!(send(Client::new().get(url), "Test").unwrap().len(), 1 << 20);
}

#[test]
fn send_rejects_a_body_over_one_mebibyte() {
    let url = serve_once("200 OK", vec![b'a'; (1 << 20) + 1]);
    let err = send(Client::new().get(url), "Test").unwrap_err();
    assert_eq!(format!("{err:#}"), "Test response too large");
}

#[test]
fn send_hides_the_url_of_a_failed_request() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let err = send(
        Client::new().get(format!("http://127.0.0.1:{port}/token?secret=query")),
        "Test",
    )
    .unwrap_err();
    assert_eq!(format!("{err:#}"), "Test request failed");
}
