//! Buildx-compatible `--output` specifications and build argument merging.
//! These strings come straight from Docker command lines and CI scripts, so
//! quoting, unknown keys and impossible combinations must be refused, not
//! silently reinterpreted.
use super::*;

fn parse(raw: &str) -> Export {
    Export::parse(raw, false).unwrap()
}

fn error(raw: &str) -> String {
    format!("{:#}", Export::parse(raw, false).unwrap_err())
}

fn build(args: &[&str]) -> Build {
    let cli = Cli::try_parse_from(["flashbake", "build", "."].iter().chain(args)).unwrap();
    let Action::Build(build) = cli.command else {
        unreachable!()
    };
    *build
}

#[test]
fn options_split_on_unquoted_commas_and_unescape_doubled_quotes() {
    let split = |raw: &str| options(raw).unwrap();
    assert_eq!(split("a=1,b=2"), ["a=1", "b=2"]);
    assert_eq!(split(r#"name="a,b",c=d"#), ["name=a,b", "c=d"]);
    assert_eq!(split(r#""say ""hi"", ok",x"#), [r#"say "hi", ok"#, "x"]);
    // Outside quotes, two quotes open and close an empty quoted section.
    assert_eq!(split(r#"a""b"#), ["ab"]);
    assert_eq!(split(""), [""]);
    assert_eq!(split("a,"), ["a", ""]);
    assert_eq!(split(",,"), ["", "", ""]);
    for raw in [r#"a="b"#, r#"""""#, r#"name="a,b"#] {
        assert_eq!(
            options(raw).unwrap_err().to_string(),
            "unclosed quote in options",
            "{raw}"
        );
    }
}

#[test]
fn a_bare_output_is_a_local_directory_or_stdout() {
    let out = parse("-");
    assert_eq!((out.kind.as_str(), out.dest), ("tar", Some("-".into())));
    let out = parse("dist/out");
    assert_eq!(
        (out.kind.as_str(), out.dest),
        ("local", Some("dist/out".into()))
    );
}

#[test]
fn quoted_names_keep_their_commas_until_split_into_names() {
    let out = parse(r#"type=image,"name=a:1,b:2",push=true"#);
    assert_eq!(out.kind, "image");
    assert_eq!(out.names, ["a:1", "b:2"]);
    assert!(out.push);
    assert_eq!(out.dest, None);
}

#[test]
fn registry_outputs_always_push() {
    assert!(parse("type=registry,push=false").push);
    assert!(!parse("type=image").push);
    assert!(parse("type=image,push-by-digest=true").by_digest);
    for raw in ["type=image,push=yes", "type=image,push-by-digest=1"] {
        assert!(
            error(raw).contains("provided string was not `true` or `false`"),
            "{raw}"
        );
    }
}

#[test]
fn annotations_accept_plain_and_scoped_keys() {
    let out = parse(concat!(
        "type=oci,dest=o.tar,",
        "annotation.org.opencontainers.image.title=App=1,",
        "annotation-manifest.org.key=v,",
        "annotation-manifest-descriptor[linux/amd64].org.key=w,",
        r#""annotation-index.org.desc=a, b""#
    ));
    assert_eq!(
        out.annotations,
        [
            "org.opencontainers.image.title=App=1",
            "manifest:org.key=v",
            "manifest-descriptor[linux/amd64]:org.key=w",
            "index:org.desc=a, b",
        ]
    );
    assert_eq!(
        error("type=oci,annotation-index=v"),
        "expected annotation-SCOPE.KEY"
    );
}

#[test]
fn compression_levels_are_checked_per_algorithm() {
    let out = parse("type=oci,compression=zstd,compression-level=22");
    assert_eq!(
        (out.compression.as_str(), out.level, out.gzip_level),
        ("zstd", Some(22), None)
    );
    assert_eq!(
        parse("type=oci,compression=estargz,compression-level=0").gzip_level,
        Some(0)
    );
    assert_eq!(parse("type=oci,compression-level=9").gzip_level, Some(9));
    assert_eq!(parse("type=oci,compression=uncompressed").gzip_level, None);
    let cases = [
        (
            "compression=zstd,compression-level=23",
            "zstd compression level must be in 0..=22",
        ),
        (
            "compression=zstd,compression-level=-1",
            "zstd compression level must be in 0..=22",
        ),
        (
            "compression=zstd,oci-mediatypes=false",
            "zstd requires OCI media types",
        ),
        (
            "compression=gzip,compression-level=10",
            "gzip compression level must be in 0..=9",
        ),
        (
            "compression=estargz,compression-level=-1",
            "gzip compression level must be in 0..=9",
        ),
        (
            "compression=uncompressed,compression-level=1",
            "compression-level requires compression",
        ),
        ("compression=brotli", "unsupported compression brotli"),
        ("compression=GZIP", "unsupported compression GZIP"),
    ];
    for (options, expected) in cases {
        assert_eq!(error(&format!("type=oci,{options}")), expected, "{options}");
    }
    assert!(error("type=oci,compression-level=high").contains("invalid digit"));
}

#[test]
fn boolean_output_flags_are_parsed() {
    let out = parse("type=oci,force-compression=true,oci-mediatypes=false,rewrite-timestamp=true");
    assert!(out.force && !out.oci && out.rewrite);
    let out = parse("type=oci");
    assert!(!out.force && out.oci && !out.rewrite);
    assert!(error("type=oci,rewrite-timestamp=on").contains("`true` or `false`"));
}

#[test]
fn exporters_and_destinations_must_agree() {
    assert_eq!(error("type=foo"), "unsupported exporter foo");
    assert_eq!(error("type=local"), "type=local requires dest");
    assert_eq!(parse("type=oci").dest, Some("-".into()));
    assert_eq!(parse("type=tar").dest, Some("-".into()));
    assert_eq!(parse("type=docker").dest, None);
    assert_eq!(parse("type=docker,dest=i.tar").dest, Some("i.tar".into()));
    for kind in ["store", "image", "registry", "cacheonly"] {
        assert_eq!(
            error(&format!("type={kind},dest=x")),
            format!("output {kind} cannot have a destination")
        );
    }
}

#[test]
fn unknown_or_malformed_output_options_are_refused() {
    assert_eq!(error("type=oci,foo=bar"), "unsupported output option foo");
    assert_eq!(error("type=oci,flag"), "invalid output option");
    assert_eq!(error("type=oci,"), "invalid output option");
    assert_eq!(error(r#"type=oci,"dest=a"#), "unclosed quote in options");
}

#[test]
fn docker_outputs_stay_compressed_when_pushed() {
    assert_eq!(parse("type=docker").compression, "uncompressed");
    assert_eq!(
        Export::parse("type=docker", true).unwrap().compression,
        "gzip"
    );
    assert_eq!(parse("type=docker,push=true").compression, "gzip");
}

#[test]
fn the_push_flag_applies_only_to_the_first_output() {
    let exports = build(&[
        "--push",
        "-o",
        "type=docker",
        "-o",
        "type=oci,dest=x.tar",
        "-o",
        "type=docker",
    ])
    .exports()
    .unwrap();
    let compression: Vec<_> = exports.iter().map(|e| e.compression.as_str()).collect();
    assert_eq!(compression, ["gzip", "gzip", "uncompressed"]);
}

#[test]
fn outputs_cannot_share_a_destination() {
    for args in [
        &["-o", "type=oci,dest=a.tar", "-o", "type=tar,dest=a.tar"][..],
        &["-o", "-", "-o", "type=oci"],
    ] {
        let message = build(args).exports().unwrap_err().to_string();
        assert!(
            message.starts_with("duplicate output destination"),
            "{message}"
        );
    }
}

#[test]
fn a_single_store_output_loaded_into_docker_is_uncompressed() {
    let exports = build(&["--load", "-o", "type=store"]).exports().unwrap();
    assert_eq!(
        (exports[0].compression.as_str(), exports[0].gzip_level),
        ("uncompressed", None)
    );
    let exports = build(&["--load", "--push", "-o", "type=store"])
        .exports()
        .unwrap();
    assert_eq!(exports[0].gzip_level, Some(DEFAULT_GZIP_LEVEL));
}

#[test]
fn explicit_build_args_override_proxy_defaults() {
    let mut build = build(&[
        "--build-arg",
        "A=1",
        "--build-arg",
        "B=x=y",
        "--build-arg",
        "EMPTY=",
        "--build-arg",
        "HTTP_PROXY=http://explicit",
        // A bare name takes its value from the environment; this one is unset.
        "--build-arg",
        "FLASHBAKE_TEST_UNSET_3f9c1e7a",
    ]);
    build.proxies = [
        ("HTTP_PROXY", "http://config"),
        ("http_proxy", "http://config"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let expected: Vars = [
        ("A", "1"),
        ("B", "x=y"),
        ("EMPTY", ""),
        ("HTTP_PROXY", "http://explicit"),
        ("http_proxy", "http://config"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    assert_eq!(build.args(), expected);
}
