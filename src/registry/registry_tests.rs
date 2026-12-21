use super::*;
use crate::{
    registry_config::config_tests::plain_registry,
    store::{CONFIG, LAYER, fixture},
};
use serde_json::json;
use std::{path::Path, sync::atomic::AtomicUsize, time::Duration};

const D1: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const D2: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

fn parts(r: &Reference) -> (String, String, Option<String>, Option<String>) {
    (
        r.registry().to_owned(),
        r.repository().to_owned(),
        r.tag().map(str::to_owned),
        r.digest().map(str::to_owned),
    )
}

fn expect(raw: &str, registry: &str, repository: &str, tag: Option<&str>, digest: Option<&str>) {
    let r = reference(raw).unwrap_or_else(|e| panic!("{raw}: {e:#}"));
    assert_eq!(
        parts(&r),
        (
            registry.to_owned(),
            repository.to_owned(),
            tag.map(str::to_owned),
            digest.map(str::to_owned)
        ),
        "{raw}"
    );
}

#[test]
fn short_names_resolve_to_docker_hub_library() {
    expect(
        "alpine",
        "docker.io",
        "library/alpine",
        Some("latest"),
        None,
    );
    expect(
        "alpine:3.20",
        "docker.io",
        "library/alpine",
        Some("3.20"),
        None,
    );
    expect("user/app", "docker.io", "user/app", Some("latest"), None);
    expect("a/b/c:v1", "docker.io", "a/b/c", Some("v1"), None);
}

#[test]
fn index_docker_io_is_normalized_to_docker_io() {
    expect(
        "index.docker.io/user/app:1",
        "docker.io",
        "user/app",
        Some("1"),
        None,
    );
    expect(
        "index.docker.io/alpine",
        "docker.io",
        "library/alpine",
        Some("latest"),
        None,
    );
    expect(
        "docker.io/alpine",
        "docker.io",
        "library/alpine",
        Some("latest"),
        None,
    );
}

#[test]
fn first_component_is_a_host_only_with_a_dot_colon_or_localhost() {
    expect("localhost/app", "localhost", "app", Some("latest"), None);
    expect(
        "localhost:5000/app:v2",
        "localhost:5000",
        "app",
        Some("v2"),
        None,
    );
    expect(
        "registry.example/team/app",
        "registry.example",
        "team/app",
        Some("latest"),
        None,
    );
    expect(
        "127.0.0.1:5000/app",
        "127.0.0.1:5000",
        "app",
        Some("latest"),
        None,
    );
    // "registry" alone is a Docker Hub namespace, never a host.
    expect(
        "registry/app",
        "docker.io",
        "registry/app",
        Some("latest"),
        None,
    );
}

#[test]
fn a_port_colon_is_not_mistaken_for_a_tag() {
    expect(
        "registry.example:5000/app",
        "registry.example:5000",
        "app",
        Some("latest"),
        None,
    );
}

#[test]
fn digests_are_kept_with_or_without_tag() {
    expect(
        &format!("alpine@{D1}"),
        "docker.io",
        "library/alpine",
        None,
        Some(D1),
    );
    expect(
        &format!("registry.example/app:v1@{D2}"),
        "registry.example",
        "app",
        Some("v1"),
        Some(D2),
    );
}

#[test]
fn separators_in_repository_names_are_accepted() {
    expect(
        "a-b__c/d.e-f_g:t",
        "docker.io",
        "a-b__c/d.e-f_g",
        Some("t"),
        None,
    );
    // A dot in the first component makes it a registry host.
    expect("a.b/c", "a.b", "c", Some("latest"), None);
    expect(
        "registry.example/a-b.c_d/e",
        "registry.example",
        "a-b.c_d/e",
        Some("latest"),
        None,
    );
}

#[test]
fn invalid_references_are_rejected() {
    for raw in [
        "",
        "Alpine",
        "registry.example/Team/app",
        "alpine:",
        "alpine:-bad",
        "alpine:.bad",
        &format!("alpine:{}", "t".repeat(129)),
        "alpine:bad tag",
        "alpine@sha256:short",
        "alpine@md5:0123456789abcdef0123456789abcdef",
        "registry.example/",
        "registry.example//app",
        "/app",
        "app/",
        "app//x",
        "a..b",
        "-app",
        "app-",
        "app_",
        "registry.example/app:t:u",
        "https://registry.example/app",
        "registry.example/app?x=1",
        "registry.example/app#frag",
    ] {
        assert!(reference(raw).is_err(), "{raw:?} was accepted");
    }
}

#[test]
fn tag_length_and_repository_length_limits() {
    let tag128 = "t".repeat(128);
    expect(
        &format!("alpine:{tag128}"),
        "docker.io",
        "library/alpine",
        Some(&tag128),
        None,
    );
    // 255 characters including the implicit "library/".
    let name = "a".repeat(247);
    expect(
        &name,
        "docker.io",
        &format!("library/{name}"),
        Some("latest"),
        None,
    );
    assert!(reference(&"a".repeat(248)).is_err());
}

/// Random short inputs over the reference alphabet: whenever the fast path
/// accepts one, the full grammar must accept it with the same parts.
#[test]
fn fast_path_never_disagrees_with_the_full_parser_on_random_inputs() {
    const ALPHABET: &[u8] = b"ab0.-_:/@AZ";
    let mut rng = crate::testing::XorShift::new(7);
    let suffixes = [
        "",
        "@sha256:1111111111111111111111111111111111111111111111111111111111111111",
    ];
    for _ in 0..20000 {
        let len = (rng.next_u64() % 14) as usize;
        let mut raw: String = (0..len)
            .map(|_| ALPHABET[(rng.next_u64() as usize) % ALPHABET.len()] as char)
            .collect();
        raw.push_str(suffixes[(rng.next_u64() % 2) as usize]);
        let Ok(fast) = reference(&raw) else { continue };
        let full: Reference = raw
            .parse()
            .unwrap_or_else(|e| panic!("{raw:?} accepted by the fast path only: {e}"));
        assert_eq!(parts(&fast), parts(&full), "{raw:?}");
    }
}

/// Every combination of tricky host, path, tag and digest shapes: whenever
/// the fast path accepts one, the full grammar must agree on all parts.
#[test]
fn fast_path_agrees_with_the_full_parser_on_edge_shapes() {
    let hosts = [
        "",
        "a",
        "a.b",
        "a-b.c",
        "-a.b",
        "a-.b",
        "a..b",
        "localhost",
        "localhost:5000",
        "host:0",
        "h.io:65535",
        "h.io:65536",
        "h.io:",
        "h.io:abc",
        "[::1]:5000",
        "index.docker.io",
        "docker.io",
        "A.io",
        "a_b.io",
        "1.2.3.4",
        "xn--a.io",
        "h.io:00080",
    ];
    let paths = [
        "a",
        "a/b",
        "library/a",
        "a_b",
        "a__b",
        "a___b",
        "a.b",
        "a..b",
        "a-b",
        "a--b",
        "a-_b",
        "_a",
        "a_",
        "a/",
        "a//b",
        "Ab",
        "a b",
        "0",
        "a.-b",
    ];
    let tags = ["", ":t", ":", ":T", ":_t", ":-t", ":.t", ":t.t-t_t", ":a/b"];
    let digests = [
        "",
        &format!("@{D1}"),
        &format!("@sha256:{}", "A".repeat(64)),
        "@sha256:11",
    ];
    for h in hosts {
        for p in paths {
            for t in tags {
                for d in digests {
                    let raw = if h.is_empty() {
                        format!("{p}{t}{d}")
                    } else {
                        format!("{h}/{p}{t}{d}")
                    };
                    let Ok(fast) = reference(&raw) else { continue };
                    let full: Reference = raw
                        .parse()
                        .unwrap_or_else(|e| panic!("{raw:?} accepted by the fast path only: {e}"));
                    assert_eq!(parts(&fast), parts(&full), "{raw:?}");
                }
            }
        }
    }
}

#[test]
fn port_with_a_plus_sign_is_rejected() {
    // u16::from_str accepts "+80": the port must be checked digit by digit.
    assert!("h.io:+80/app".parse::<Reference>().is_err());
    assert!(reference("h.io:+80/app").is_err());
    assert!(tag("localhost:+5000/app:v1").is_err());
}

/// The ASCII fast path must agree with the full reference grammar wherever
/// it accepts an input.
#[test]
fn fast_path_agrees_with_the_full_parser() {
    for raw in [
        "alpine",
        "alpine:3",
        "user/app:v1.2-rc_3",
        "index.docker.io/user/app",
        "docker.io/library/alpine",
        "localhost/app",
        "localhost:5000/a/b/c:t",
        "registry.example:443/app",
        "127.0.0.1:5000/app",
        "registry-1.example/team/app",
        "a.b-c__d/e:t",
        &format!("alpine@{D1}"),
        &format!("registry.example/app:v1@{D2}"),
    ] {
        let full: Reference = raw.parse().unwrap();
        assert_eq!(parts(&reference(raw).unwrap()), parts(&full), "{raw}");
    }
}

#[test]
fn tag_returns_the_canonical_name() {
    assert_eq!(tag("alpine").unwrap(), "docker.io/library/alpine:latest");
    assert_eq!(
        tag("localhost:5000/app:v2").unwrap(),
        "localhost:5000/app:v2"
    );
}

#[test]
fn tag_refuses_digest_references() {
    let err = tag(&format!("alpine@{D1}")).unwrap_err();
    assert_eq!(err.to_string(), "cannot tag with a digest");
    let err = tag(&format!("alpine:3@{D1}")).unwrap_err();
    assert_eq!(err.to_string(), "cannot tag with a digest");
}

#[test]
fn tag_names_the_invalid_input() {
    let err = tag("Bad/Name").unwrap_err();
    assert!(err.to_string().starts_with("invalid tag Bad/Name"), "{err}");
}

#[test]
fn local_name_keeps_image_ids_and_canonicalizes_tags() {
    assert_eq!(local_name(D1).unwrap(), D1);
    assert_eq!(
        local_name("alpine:3").unwrap(),
        "docker.io/library/alpine:3"
    );
    // Not a full digest, so it is an ordinary Docker Hub repository and tag.
    assert_eq!(
        local_name("sha256:abc").unwrap(),
        "docker.io/library/sha256:abc"
    );
}

fn store(dir: &Path) -> Store {
    Store::locked_in(dir, false).unwrap()
}

fn platform(s: &str) -> Platform {
    s.parse().unwrap()
}

#[test]
fn record_source_maps_digest_to_repository_per_registry() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let d = store.put(LAYER, b"layer").unwrap();
    let image = reference("registry.example/team/app:v1").unwrap();
    record_source(&store, &image, &d).unwrap();
    let path = store
        .root
        .join("sources")
        .join(hash("registry.example"))
        .join(crate::store::hex_digest(&d.digest).unwrap());
    assert_eq!(fs::read_to_string(path).unwrap(), "team/app");
}

#[test]
fn record_source_rejects_non_sha256_digests() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let d = Descriptor {
        media_type: LAYER.into(),
        digest: "sha256:../../escape".into(),
        size: 1,
        extra: Default::default(),
    };
    let image = reference("registry.example/app").unwrap();
    assert!(record_source(&store, &image, &d).is_err());
    let dir = store.root.join("sources").join(hash("registry.example"));
    assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
}

#[test]
fn fetch_downloads_a_missing_blob_once() {
    let server = fixture::Registry::start(Duration::ZERO);
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let registry = plain_registry(0);
    let d = server.blob(LAYER, b"blob bytes");
    fetch(&store, &registry, &server.reference(), &d).unwrap();
    assert_eq!(store.read(&d).unwrap(), b"blob bytes");
    fetch(&store, &registry, &server.reference(), &d).unwrap();
    assert_eq!(server.downloads_of(&d), 1);
}

#[test]
fn fetch_rejects_a_blob_that_does_not_match_its_descriptor() {
    let server = fixture::Registry::start(Duration::ZERO);
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let served = server.blob(LAYER, b"blob bytes");
    let wrong = Descriptor {
        size: served.size + 1,
        ..served.clone()
    };
    assert!(fetch(&store, &plain_registry(0), &server.reference(), &wrong).is_err());
    assert!(!store.has(&wrong).unwrap());
    assert!(!store.has(&served).unwrap());
}

#[test]
fn fetch_of_an_unknown_blob_is_a_missing_error() {
    let server = fixture::Registry::start(Duration::ZERO);
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let d = Descriptor {
        media_type: LAYER.into(),
        digest: D1.into(),
        size: 1,
        extra: Default::default(),
    };
    let err = fetch(&store, &plain_registry(0), &server.reference(), &d).unwrap_err();
    assert!(registry_config::missing(&err), "{err:#}");
}

fn layer(store: &Store, data: &[u8]) -> Descriptor {
    let d = store.put(LAYER, data).unwrap();
    fs::remove_file(store.root.join(d.path().unwrap())).unwrap();
    d
}

#[test]
fn transfer_skips_present_layers_and_fetches_duplicates_once() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let present = store.put(LAYER, b"present").unwrap();
    let a = layer(&store, b"a");
    let b = layer(&store, b"b");
    let layers = [a.clone(), present, b.clone(), a.clone()];
    let calls = Mutex::new(Vec::new());
    transfer(
        &store,
        &layers,
        |i, missing, stream| {
            assert!(stream.is_none(), "no unpack streams without an executor");
            calls.lock().unwrap().push((i, missing));
            Ok(())
        },
        None,
    )
    .unwrap();
    let mut calls = calls.into_inner().unwrap();
    calls.sort();
    assert_eq!(calls, [(0, true), (2, true)]);
}

#[test]
fn transfer_with_everything_present_does_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let layers = [store.put(LAYER, b"x").unwrap()];
    transfer(&store, &layers, |_, _, _| unreachable!(), None).unwrap();
    transfer(&store, &[], |_, _, _| unreachable!(), None).unwrap();
}

#[test]
fn transfer_rejects_conflicting_descriptors_for_one_digest() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let a = layer(&store, b"a");
    let conflicting = Descriptor {
        media_type: format!("{LAYER}+gzip"),
        ..a.clone()
    };
    let err = transfer(&store, &[a.clone(), conflicting], |_, _, _| Ok(()), None).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("conflicting descriptors for {}", a.digest)
    );
}

#[test]
fn transfer_stops_handing_out_layers_after_a_failure() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let layers: Vec<_> = (0..16u8).map(|i| layer(&store, &[i])).collect();
    let calls = AtomicUsize::new(0);
    let err = transfer(
        &store,
        &layers,
        |_, _, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("network down")
        },
        None,
    )
    .unwrap_err();
    // Each of the at most four workers fails on its first layer.
    assert!(calls.load(Ordering::SeqCst) <= 4);
    let text = format!("{err:#}");
    assert!(text.starts_with("fetching sha256:"), "{text}");
    assert!(text.ends_with(": network down"), "{text}");
}

fn image_manifest(config: &Descriptor, layers: &[Descriptor]) -> Value {
    json!({"schemaVersion":2,"mediaType":MANIFEST,"config":config,"layers":layers})
}

fn entry(d: &Descriptor, platform: Option<Value>) -> Value {
    let mut v = json!(d);
    if let Some(p) = platform {
        v["platform"] = p;
    }
    v
}

fn index(entries: Vec<Value>) -> Value {
    json!({"schemaVersion":2,"mediaType":INDEX,"manifests":entries})
}

#[test]
fn manifest_returns_body_and_verified_digest() {
    let server = fixture::Registry::start(Duration::ZERO);
    let config = server.blob(CONFIG, b"{}");
    let body = image_manifest(&config, &[]);
    let d = server.manifest("v1", &body);
    let (value, digest) = manifest(&plain_registry(0), &server.reference()).unwrap();
    assert_eq!((value, digest.clone()), (body.clone(), d.digest.clone()));
    let pinned = server.reference().clone_with_digest(d.digest.clone());
    assert_eq!(manifest(&plain_registry(0), &pinned).unwrap().1, d.digest);
}

#[test]
fn manifest_rejects_schema_version_1() {
    let server = fixture::Registry::start(Duration::ZERO);
    server.manifest(
        "v1",
        &json!({"schemaVersion":1,"name":"lazy/test","fsLayers":[]}),
    );
    let err = manifest(&plain_registry(0), &server.reference()).unwrap_err();
    assert_eq!(err.to_string(), "expected OCI schema version 2");
}

#[test]
fn manifest_rejects_a_body_without_schema_version() {
    let server = fixture::Registry::start(Duration::ZERO);
    server.manifest("v1", &json!("not a manifest"));
    let err = manifest(&plain_registry(0), &server.reference()).unwrap_err();
    assert_eq!(err.to_string(), "expected OCI schema version 2");
}

#[test]
fn manifest_served_for_another_digest_is_rejected() {
    let server = fixture::Registry::start(Duration::ZERO);
    let config = server.blob(CONFIG, b"{}");
    // The registry answers a request for D1 with a different document.
    server.manifest(D1, &image_manifest(&config, &[]));
    let pinned = server.reference().clone_with_digest(D1.into());
    assert!(manifest(&plain_registry(0), &pinned).is_err());
}

#[test]
fn absent_manifest_is_a_missing_error() {
    let server = fixture::Registry::start(Duration::ZERO);
    let err = manifest(&plain_registry(0), &server.reference()).unwrap_err();
    assert!(registry_config::missing(&err), "{err:#}");
}

type Visit = (String, Option<Platform>);

fn walk_all(
    server: &fixture::Registry,
    root: &Value,
    requested: Option<&Platform>,
) -> Result<Vec<Visit>> {
    let data = serde_json::to_vec(root).unwrap();
    let digest = format!("sha256:{}", hash(&data));
    let mut visits = Vec::new();
    walk(
        &plain_registry(0),
        &server.reference(),
        (root.clone(), digest),
        requested,
        |_, digest, declared| {
            visits.push((digest.to_owned(), declared.cloned()));
            Ok(false)
        },
    )?;
    Ok(visits)
}

#[test]
fn walk_visits_a_plain_manifest_without_fetching() {
    let server = fixture::Registry::start(Duration::ZERO);
    let config = server.blob(CONFIG, b"{}");
    let body = image_manifest(&config, &[]);
    let digest = format!("sha256:{}", hash(serde_json::to_vec(&body).unwrap()));
    assert_eq!(
        walk_all(&server, &body, Some(&platform("linux/amd64"))).unwrap(),
        [(digest, None)]
    );
}

#[test]
fn walk_selects_matching_platforms_and_skips_attestations() {
    let server = fixture::Registry::start(Duration::ZERO);
    let config = server.blob(CONFIG, b"{}");
    let amd = server.manifest("amd", &image_manifest(&config, &[]));
    let arm = server.manifest(
        "arm",
        &json!({"schemaVersion":2,"config":config,"layers":[]}),
    );
    let att = server.manifest("att", &json!({"schemaVersion":2,"config":config,"layers":[{"mediaType":"x","digest":D1,"size":1}]}));
    let root = index(vec![
        entry(&amd, Some(json!({"os":"linux","architecture":"amd64"}))),
        entry(&att, Some(json!({"os":"unknown","architecture":"unknown"}))),
        entry(
            &arm,
            Some(json!({"os":"linux","architecture":"arm64","variant":"v8"})),
        ),
        {
            let mut e = entry(&att, None);
            e["annotations"] = json!({"vnd.docker.reference.type":"attestation-manifest"});
            e
        },
    ]);
    assert_eq!(
        walk_all(&server, &root, Some(&platform("linux/arm64"))).unwrap(),
        [(arm.digest.clone(), Some(platform("linux/arm64/v8")))]
    );
    // Without a requested platform every image is visited, in index order.
    let all = walk_all(&server, &root, None).unwrap();
    let digests: Vec<_> = all.iter().map(|(d, _)| d.as_str()).collect();
    assert_eq!(digests, [amd.digest.as_str(), arm.digest.as_str()]);
}

#[test]
fn walk_keeps_entries_without_a_platform_as_candidates() {
    let server = fixture::Registry::start(Duration::ZERO);
    let config = server.blob(CONFIG, b"{}");
    let m = server.manifest("m", &image_manifest(&config, &[]));
    let root = index(vec![entry(&m, None)]);
    assert_eq!(
        walk_all(&server, &root, Some(&platform("linux/s390x"))).unwrap(),
        [(m.digest, None)]
    );
}

#[test]
fn walk_stops_once_the_visitor_is_satisfied() {
    let server = fixture::Registry::start(Duration::ZERO);
    let config = server.blob(CONFIG, b"{}");
    let first = server.manifest("first", &image_manifest(&config, &[]));
    // The second entry would fail to fetch if the walk continued.
    let missing = Descriptor {
        digest: D2.into(),
        ..first.clone()
    };
    let root = index(vec![entry(&first, None), entry(&missing, None)]);
    let digest = format!("sha256:{}", hash(serde_json::to_vec(&root).unwrap()));
    let mut visits = 0;
    walk(
        &plain_registry(0),
        &server.reference(),
        (root, digest),
        None,
        |_, d, _| {
            visits += 1;
            assert_eq!(d, first.digest);
            Ok(true)
        },
    )
    .unwrap();
    assert_eq!(visits, 1);
}

#[test]
fn walk_visits_a_digest_listed_twice_once() {
    let server = fixture::Registry::start(Duration::ZERO);
    let config = server.blob(CONFIG, b"{}");
    let m = server.manifest("m", &image_manifest(&config, &[]));
    let root = index(vec![entry(&m, None), entry(&m, None)]);
    assert_eq!(walk_all(&server, &root, None).unwrap().len(), 1);
}

#[test]
fn walk_propagates_platform_fields_into_nested_indexes() {
    let server = fixture::Registry::start(Duration::ZERO);
    let config = server.blob(CONFIG, b"{}");
    let m = server.manifest("m", &image_manifest(&config, &[]));
    let inner = server.manifest(
        "inner",
        &index(vec![entry(
            &m,
            Some(json!({"os":"windows","architecture":"amd64"})),
        )]),
    );
    let root = index(vec![entry(
        &inner,
        Some(json!({"os":"windows","architecture":"amd64","os.version":"10.0.20348.1"})),
    )]);
    assert_eq!(
        walk_all(&server, &root, Some(&platform("windows/amd64"))).unwrap(),
        [(m.digest, Some(platform("windows(10.0.20348.1)/amd64")))]
    );
}

#[test]
fn walk_rejects_a_nested_platform_that_contradicts_its_parent() {
    let server = fixture::Registry::start(Duration::ZERO);
    let config = server.blob(CONFIG, b"{}");
    let m = server.manifest("m", &image_manifest(&config, &[]));
    let inner = server.manifest(
        "inner",
        &index(vec![entry(
            &m,
            Some(json!({"os":"linux","architecture":"arm64"})),
        )]),
    );
    let root = index(vec![entry(
        &inner,
        Some(json!({"os":"linux","architecture":"amd64"})),
    )]);
    let err = walk_all(&server, &root, None).unwrap_err();
    assert!(
        err.to_string().contains("conflicts with descriptor"),
        "{err}"
    );
}

#[test]
fn walk_rejects_child_digests_that_are_not_sha256() {
    let server = fixture::Registry::start(Duration::ZERO);
    // Rejected before any request is built from the digest.
    for (digest, error) in [
        ("sha512:abcd", "only sha256 digests are supported"),
        ("sha256:../../v2/evil", "invalid SHA-256 digest"),
        ("sha256:XYZ", "invalid SHA-256 digest"),
    ] {
        let root = index(vec![json!({"mediaType":MANIFEST,"digest":digest,"size":1})]);
        let err = walk_all(&server, &root, None).unwrap_err();
        assert_eq!(err.to_string(), error, "{digest}");
    }
}

#[test]
fn walk_rejects_an_invalid_child_platform() {
    let server = fixture::Registry::start(Duration::ZERO);
    let root = index(vec![
        json!({"mediaType":MANIFEST,"digest":D1,"size":1,"platform":{"os":1}}),
    ]);
    let err = walk_all(&server, &root, None).unwrap_err();
    assert!(
        !registry_config::missing(&err),
        "failed at fetch, not at parse: {err:#}"
    );
    assert!(err.to_string().contains("invalid type"), "{err:#}");
}

#[test]
fn walk_limits_the_number_of_child_manifests() {
    let server = fixture::Registry::start(Duration::ZERO);
    let entries = (0..1025u32)
        .map(|i| json!({"mediaType":MANIFEST,"digest":format!("sha256:{:064x}", i),"size":1}))
        .collect();
    let err = walk_all(&server, &index(entries), None).unwrap_err();
    assert_eq!(err.to_string(), "too many nested OCI manifests");
}

/// An index whose innermost empty index sits `depth` levels below the root.
fn nested(server: &fixture::Registry, depth: usize) -> Value {
    let mut body = index(vec![]);
    for level in 0..depth {
        let d = server.manifest(&format!("level{level}"), &body);
        body = index(vec![entry(&d, None)]);
    }
    body
}

#[test]
fn walk_accepts_fifteen_levels_of_nested_indexes() {
    let server = fixture::Registry::start(Duration::ZERO);
    assert_eq!(walk_all(&server, &nested(&server, 15), None).unwrap(), []);
}

#[test]
fn walk_rejects_sixteen_levels_of_nested_indexes() {
    let server = fixture::Registry::start(Duration::ZERO);
    let err = walk_all(&server, &nested(&server, 16), None).unwrap_err();
    assert_eq!(err.to_string(), "OCI index nested too deeply");
}

#[test]
fn walk_fetches_a_child_shared_by_two_parents_once() {
    let server = fixture::Registry::start(Duration::ZERO);
    let config = server.blob(CONFIG, b"{}");
    let m = server.manifest("m", &image_manifest(&config, &[]));
    let a = server.manifest("a", &index(vec![entry(&m, None)]));
    let b = server.manifest("b", &index(vec![entry(&m, None), entry(&a, None)]));
    let root = index(vec![entry(&a, None), entry(&b, None)]);
    assert_eq!(walk_all(&server, &root, None).unwrap(), [(m.digest, None)]);
}

const AMD64_CONFIG: &str = r#"{"os":"linux","architecture":"amd64","config":{},"rootfs":{"type":"layers","diff_ids":["sha256:1111111111111111111111111111111111111111111111111111111111111111"]}}"#;

/// Write a cached base record for `name` as `download` would.
fn cache_base(store: &Store, name: &str, platform: &Platform, config: &str) -> Base {
    let item = Base {
        platform: Some(platform.clone()),
        config: store.put(CONFIG, config.as_bytes()).unwrap(),
        layers: vec![store.put(LAYER, b"layer").unwrap()],
        digest: D2.into(),
        index_digest: None,
        docker_id: None,
    };
    let path = store
        .root
        .join("bases")
        .join(key((reference(name).unwrap().whole(), platform.cache_key())).unwrap());
    atomic(&path, &serde_json::to_vec(&item).unwrap()).unwrap();
    item
}

#[test]
fn scratch_is_an_empty_image_for_the_platform() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let image = base(
        &store,
        "scratch",
        &platform("linux/arm64"),
        true,
        true,
        true,
        None,
    )
    .unwrap();
    assert!(image.layers.is_empty());
    assert_eq!(image.config["os"], "linux");
    assert_eq!(image.config["architecture"], "arm64");
    assert_eq!(image.config["rootfs"]["diff_ids"], json!([]));
}

#[test]
fn unknown_local_image_id_is_an_error() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let err = base(
        &store,
        D1,
        &platform("linux/amd64"),
        false,
        true,
        false,
        None,
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "unknown local image ID");
}

#[test]
fn invalid_base_name_is_reported() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let err = base(
        &store,
        "Bad Name",
        &platform("linux/amd64"),
        false,
        true,
        false,
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().starts_with("invalid image Bad Name"),
        "{err}"
    );
}

#[test]
fn offline_base_without_a_cache_record_fails() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let err = base(
        &store,
        "registry.example/app:1",
        &platform("linux/amd64"),
        false,
        true,
        false,
        None,
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "base image registry.example/app:1 is missing from the offline cache for linux/amd64"
    );
}

#[test]
fn cached_base_record_is_used_without_network() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let amd64 = platform("linux/amd64");
    let item = cache_base(&store, "registry.example/app:1", &amd64, AMD64_CONFIG);
    let image = base(
        &store,
        "registry.example/app:1",
        &amd64,
        false,
        true,
        false,
        None,
    )
    .unwrap();
    assert_eq!(image.layers, item.layers);
    assert_eq!(image.evidence.source.as_deref(), Some(D2));
    assert_eq!(image.docker_layers, 0);
    assert_eq!(image.config["architecture"], "amd64");
    // The record is keyed by canonical name: the short form finds it too.
    cache_base(&store, "alpine", &amd64, AMD64_CONFIG);
    assert!(
        base(
            &store,
            "docker.io/library/alpine:latest",
            &amd64,
            false,
            true,
            false,
            None
        )
        .is_ok()
    );
}

#[test]
fn cached_base_record_with_a_missing_blob_is_ignored() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let amd64 = platform("linux/amd64");
    let item = cache_base(&store, "registry.example/app:1", &amd64, AMD64_CONFIG);
    fs::remove_file(store.root.join(item.layers[0].path().unwrap())).unwrap();
    let err = base(
        &store,
        "registry.example/app:1",
        &amd64,
        false,
        true,
        false,
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("missing from the offline cache"),
        "{err}"
    );
}

#[test]
fn pull_bypasses_the_cached_base_record() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let amd64 = platform("linux/amd64");
    cache_base(&store, "registry.example/app:1", &amd64, AMD64_CONFIG);
    let err = base(
        &store,
        "registry.example/app:1",
        &amd64,
        true,
        true,
        false,
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("missing from the offline cache"),
        "{err}"
    );
}

#[test]
fn cached_base_record_for_another_platform_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let arm64 = platform("linux/arm64");
    // A corrupted record: amd64 config stored under the arm64 key.
    cache_base(&store, "registry.example/app:1", &arm64, AMD64_CONFIG);
    assert!(
        base(
            &store,
            "registry.example/app:1",
            &arm64,
            false,
            true,
            false,
            None
        )
        .is_err()
    );
}

fn publish_local(store: &Store, name: &str) -> crate::store::Committed {
    let mut image = Image::empty(&platform("linux/amd64"));
    image.config["config"]["Env"] = json!(["LOCAL=1"]);
    let committed = image.commit(store).unwrap();
    Bundle::single(committed.clone())
        .publish(store, &[name.to_owned()])
        .unwrap();
    committed
}

#[test]
fn local_tag_wins_over_any_registry_without_pull() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    publish_local(&store, "docker.io/library/app:latest");
    let image = base(
        &store,
        "app",
        &platform("linux/amd64"),
        false,
        true,
        false,
        None,
    )
    .unwrap();
    assert_eq!(image.config["config"]["Env"], json!(["LOCAL=1"]));
}

#[test]
fn local_image_id_resolves_only_for_a_matching_platform() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let committed = publish_local(&store, "app:dev");
    let id = &committed.config.digest;
    let image = base(
        &store,
        id,
        &platform("linux/amd64"),
        false,
        true,
        false,
        None,
    )
    .unwrap();
    assert_eq!(image.config["config"]["Env"], json!(["LOCAL=1"]));
    let err = base(
        &store,
        id,
        &platform("linux/arm64"),
        false,
        true,
        false,
        None,
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "unknown local image ID");
}
