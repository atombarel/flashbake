//! Translation of Kaniko executor flags into `flashbake build` arguments.
use super::*;

fn args(flags: &[&str]) -> Result<Vec<String>> {
    Executor::try_parse_from(std::iter::once("executor").chain(flags.iter().copied()))
        .unwrap()
        .build_args()
}

#[track_caller]
fn error(flags: &[&str]) -> String {
    format!("{:#}", args(flags).unwrap_err())
}

#[test]
fn a_destination_or_no_push_is_required() {
    assert_eq!(error(&[]), "provide --destination or --no-push");
    assert_eq!(
        error(&["--no-push=false"]),
        "provide --destination or --no-push"
    );
}

#[test]
fn defaults_disable_the_cache_and_use_the_workspace() {
    assert_eq!(
        args(&["-d", "example.org/app:v1"]).unwrap(),
        [
            "flashbake",
            "build",
            "--tag=example.org/app:v1",
            "--push",
            "--no-cache",
            "--",
            "/workspace"
        ]
    );
}

#[test]
fn invalid_destination_is_rejected() {
    assert!(error(&["-d", "Example.org/UPPER:tag"]).starts_with("invalid tag"));
    assert_eq!(
        error(&["-d", &format!("example.org/app@sha256:{}", "a".repeat(64))]),
        "cannot tag with a digest"
    );
}

#[test]
fn cache_repository_defaults_next_to_the_first_destination() {
    let out = args(&["-d", "example.org/team/app:v1", "--cache"]).unwrap();
    assert!(
        out.contains(&"--cache-from=type=registry,ref=example.org/team/app/cache:latest".into())
    );
    assert!(out.contains(
        &"--cache-to=type=registry,ref=example.org/team/app/cache:latest,mode=max".into()
    ));
    assert!(!out.contains(&"--no-cache".into()));
}

#[test]
fn cache_errors() {
    assert_eq!(
        error(&["--no-push", "--cache"]),
        "--cache requires --cache-repo or a destination"
    );
    assert_eq!(
        error(&["--no-push", "--cache-repo=example.org/c"]),
        "--cache-repo requires --cache=true"
    );
    assert_eq!(
        error(&["--no-push", "--cache=false", "--cache-repo=example.org/c"]),
        "--cache-repo requires --cache=true"
    );
    assert!(
        error(&["--no-push", "--cache", "--cache-repo=Bad Repo"])
            .starts_with("invalid --cache-repo")
    );
}

#[test]
fn cache_repository_must_differ_from_a_pushed_destination() {
    assert_eq!(
        error(&[
            "-d",
            "example.org/app:v1",
            "--cache",
            "--cache-repo=example.org/app:v1"
        ]),
        "--cache-repo must differ from the published image destination"
    );
    // Equal after normalization of the implicit latest tag.
    assert_eq!(
        error(&[
            "-d",
            "example.org/app",
            "--cache",
            "--cache-repo=example.org/app:latest"
        ]),
        "--cache-repo must differ from the published image destination"
    );
    // Allowed when nothing is pushed or the cache is only read.
    for extra in ["--no-push", "--no-push-cache"] {
        args(&[
            "-d",
            "example.org/app:v1",
            "--cache",
            "--cache-repo=example.org/app:v1",
            extra,
        ])
        .unwrap();
    }
}

#[test]
fn repeated_and_optional_flags_are_forwarded_in_order() {
    let out = args(&[
        "--no-push",
        "--build-arg=A=1",
        "--build-arg",
        "B=2",
        "--label=k=v",
        "--target=final",
        "--custom-platform=linux/arm64",
        "-c",
        "dir:///src",
    ])
    .unwrap();
    assert_eq!(
        out,
        [
            "flashbake",
            "build",
            "--no-cache",
            "--build-arg=A=1",
            "--build-arg=B=2",
            "--label=k=v",
            "--target=final",
            "--platform=linux/arm64",
            "--",
            "/src"
        ]
    );
}

#[test]
fn context_forms() {
    let context = |raw: &str| args(&["--no-push", "-c", raw]).map(|a| a.last().unwrap().clone());
    for (raw, expected) in [
        ("/workspace/app", "/workspace/app"),
        ("dir://relative", "relative"),
        ("tar://stdin", "-"),
        ("-", "-"),
        (
            "https://example.org/ctx.tar.gz",
            "https://example.org/ctx.tar.gz",
        ),
        (
            "git://example.org/repo.git#main",
            "git://example.org/repo.git#main",
        ),
        (
            "https://example.org/repo.git",
            "https://example.org/repo.git",
        ),
    ] {
        assert_eq!(context(raw).unwrap(), expected, "{raw}");
    }
    for raw in [
        "dir://",
        "s3://bucket/ctx.tar.gz",
        "gs://b/c",
        "dir://-",
        "",
    ] {
        assert_eq!(
            context(raw).unwrap_err().to_string(),
            "unsupported Kaniko context",
            "{raw:?}"
        );
    }
}

#[test]
fn dockerfile_paths_are_relative_to_a_local_context() {
    let file = |flags: &[&str]| {
        args(flags)
            .unwrap()
            .into_iter()
            .find(|a| a.starts_with("--file="))
    };
    let missing = "flashbake-kaniko-test-missing.Dockerfile";
    assert_eq!(
        file(&["--no-push", "-c", "/src", "-f", missing]).unwrap(),
        format!("--file=/src/{missing}")
    );
    assert_eq!(
        file(&["--no-push", "-c", "/src", "-f", "/abs/Dockerfile"]).unwrap(),
        "--file=/abs/Dockerfile"
    );
    assert_eq!(
        file(&["--no-push", "-c", "/src", "-f", "-"]).unwrap(),
        "--file=-"
    );
    assert_eq!(
        file(&[
            "--no-push",
            "-c",
            "https://example.org/c.tar",
            "-f",
            missing
        ])
        .unwrap(),
        format!("--file={missing}"),
        "remote contexts resolve the file themselves"
    );
    assert_eq!(file(&["--no-push"]), None);
}

#[test]
fn file_option_precedes_the_context_separator() {
    let out = args(&["--no-push", "-f", "/d/Dockerfile", "-c", "/ctx"]).unwrap();
    let n = out.len();
    assert_eq!(out[n - 3..], ["--file=/d/Dockerfile", "--", "/ctx"]);
}
