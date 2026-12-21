//! `RUN --mount` option parsing and `--secret`/`--ssh` input loading.
use super::*;
use crate::cli::{Action, Cli};
use clap::Parser;

fn parse(raw: &str) -> Mount {
    Mount::parse(raw, "/work", 0).unwrap_or_else(|e| panic!("{raw}: {e:#}"))
}

#[track_caller]
fn error(raw: &str) -> String {
    match Mount::parse(raw, "/work", 0) {
        Ok(m) => panic!("{raw} must fail, got {m:?}"),
        Err(e) => format!("{e:#}"),
    }
}

fn build(args: &[&str]) -> Build {
    let cli = Cli::try_parse_from(["flashbake", "build", "."].iter().chain(args)).unwrap();
    let Action::Build(build) = cli.command else {
        unreachable!()
    };
    *build
}

#[test]
fn defaults_follow_the_mount_type() {
    // (spec, kind, readonly, mode)
    for (raw, kind, readonly, mode) in [
        ("target=/x", Kind::Bind, true, 0o755),
        ("type=bind,target=/x", Kind::Bind, true, 0o755),
        ("type=cache,target=/x", Kind::Cache, false, 0o755),
        ("type=tmpfs,target=/x", Kind::Tmpfs, false, 0o1777),
        ("type=secret,id=s", Kind::Secret, true, 0o400),
        ("type=ssh", Kind::Ssh, true, 0o600),
    ] {
        let m = parse(raw);
        assert_eq!(m.kind, kind, "{raw}");
        assert_eq!(m.readonly, readonly, "{raw}");
        assert_eq!(m.mode, mode, "{raw}");
        assert_eq!((m.uid, m.gid), (0, 0), "{raw}");
        assert_eq!(m.sharing, Sharing::Shared, "{raw}");
        assert_eq!(m.source, "/", "{raw}");
        assert!(m.from.is_none() && m.size.is_none() && !m.required, "{raw}");
        assert!(m.seed.is_none() && m.seed_diff_ids.is_none(), "{raw}");
    }
}

#[test]
fn unknown_mount_type_is_rejected() {
    assert_eq!(
        error("type=volume,target=/x"),
        "unsupported mount type volume"
    );
    assert_eq!(error("type=,target=/x"), "unsupported mount type ");
}

#[test]
fn target_aliases_resolve_against_the_working_directory() {
    for key in ["target", "dst", "destination"] {
        assert_eq!(parse(&format!("{key}=out")).target, "/work/out", "{key}");
    }
    assert_eq!(parse("target=./a/./b/").target, "/work/a/b");
    assert_eq!(parse("target=/abs").target, "/abs");
    assert_eq!(
        Mount::parse("target=x", "/", 0).unwrap().target,
        "/x",
        "relative target under the root directory"
    );
}

#[test]
fn hostile_targets_are_rejected() {
    for raw in [
        "target=..",
        "target=../..",
        "target=../etc",
        "target=a/../../b",
        "target=/a/../b",
    ] {
        assert!(error(raw).starts_with("invalid path "), "{raw}");
    }
    assert_eq!(error("target="), "mount requires target");
    assert_eq!(error("target=/"), "invalid mount target ");
    assert_eq!(
        parse("target=.").target,
        "/work",
        "the working directory itself"
    );
    assert_eq!(
        Mount::parse("target=.", "/", 0).unwrap_err().to_string(),
        "invalid mount target "
    );
}

#[test]
fn reserved_runtime_paths_cannot_be_mount_targets() {
    for target in [
        "/proc",
        "/proc/self",
        "/sys/fs",
        "/dev",
        "/dev/shm",
        "/etc",
        "/etc/hosts",
        "/etc/resolv.conf",
        "/etc/hostname",
    ] {
        assert_eq!(
            error(&format!("type=cache,target={target}")),
            format!("invalid mount target {}", target.trim_start_matches('/')),
        );
    }
    // A relative target is checked after it is joined with the working directory.
    assert_eq!(
        Mount::parse("target=hosts", "/etc", 0)
            .unwrap_err()
            .to_string(),
        "invalid mount target hosts"
    );
}

#[test]
fn reserved_path_check_compares_whole_components() {
    for target in [
        "/process",
        "/system",
        "/devices",
        "/etc/hostsfile",
        "/etc/resolv.conf.d",
        "/etc/ssl",
        "/usr/proc",
    ] {
        assert_eq!(parse(&format!("type=cache,target={target}")).target, target);
    }
}

#[test]
fn missing_target_is_rejected() {
    for raw in ["type=bind", "type=cache", "type=tmpfs", "type=cache,id=x"] {
        assert_eq!(error(raw), "mount requires a target", "{raw}");
    }
}

#[test]
fn duplicate_keys_keep_the_last_value() {
    let m = parse("type=cache,target=/a,target=/b,sharing=locked,sharing=private");
    assert_eq!(m.target, "/b");
    assert_eq!(m.sharing, Sharing::Private);
    assert_eq!(m.id, "/b", "cache id defaults to the final target");
    let m = parse("type=cache,target=/a,ro,rw");
    assert!(!m.readonly);
}

#[test]
fn cache_id_defaults_to_the_target_and_can_be_set() {
    assert_eq!(parse("type=cache,target=c").id, "/work/c");
    assert_eq!(parse("type=cache,target=/c,id=shared").id, "shared");
}

#[test]
fn cache_sharing_modes() {
    for (value, sharing) in [
        ("shared", Sharing::Shared),
        ("locked", Sharing::Locked),
        ("private", Sharing::Private),
    ] {
        assert_eq!(
            parse(&format!("type=cache,target=/c,sharing={value}")).sharing,
            sharing
        );
    }
    assert_eq!(
        error("type=cache,target=/c,sharing=exclusive"),
        "unsupported cache sharing exclusive"
    );
    assert_eq!(
        error("type=cache,target=/c,sharing=LOCKED"),
        "unsupported cache sharing LOCKED"
    );
}

#[test]
fn sharing_is_a_cache_only_option() {
    assert_eq!(
        error("type=bind,target=/x,sharing=locked"),
        "unsupported Bind mount option sharing"
    );
    assert_eq!(
        error("type=tmpfs,target=/x,sharing=locked"),
        "unsupported Tmpfs mount option sharing"
    );
}

#[test]
fn readonly_flags_accept_bare_and_boolean_values() {
    for (raw, readonly) in [
        ("type=bind,target=/x,rw", false),
        ("type=bind,target=/x,readwrite", false),
        ("type=bind,target=/x,rw=true", false),
        ("type=bind,target=/x,rw=false", true),
        ("type=bind,target=/x,ro=false", false),
        ("type=cache,target=/x,ro", true),
        ("type=cache,target=/x,readonly=true", true),
        ("type=cache,target=/x,readonly=false", false),
    ] {
        assert_eq!(parse(raw).readonly, readonly, "{raw}");
    }
    assert!(Mount::parse("type=bind,target=/x,ro=maybe", "/", 0).is_err());
    assert_eq!(
        error("type=tmpfs,target=/x,ro"),
        "unsupported Tmpfs mount option ro"
    );
    assert_eq!(
        error("type=secret,id=s,rw"),
        "unsupported Secret mount option rw"
    );
}

#[test]
fn boolean_options_accept_go_parse_bool_spellings() {
    assert!(parse("type=bind,target=/x,ro=1").readonly);
    assert!(!parse("type=bind,target=/x,rw=1").readonly);
    assert!(parse("type=cache,target=/x,readonly=T").readonly);
    assert!(parse("type=secret,id=s,required=TRUE").required);
    assert!(!parse("type=secret,id=s,required=0").required);
    assert!(!parse("type=ssh,required=False").required);
    for bad in ["yes", "on", "tRUE", "2", ""] {
        assert_eq!(
            error(&format!("type=bind,target=/x,ro={bad}")),
            format!("invalid boolean {bad:?}")
        );
    }
}

#[test]
fn ownership_and_mode_options() {
    let m = parse("type=tmpfs,target=/t,uid=10,gid=20,mode=0700,size=64m");
    assert_eq!((m.uid, m.gid, m.mode), (10, 20, 0o700));
    assert_eq!(m.size, Some(64 << 20));
    assert_eq!(parse("type=secret,id=s,mode=4755").mode, 0o4755);
    assert_eq!(parse("type=ssh,mode=7777").mode, 0o7777);
    assert_eq!(error("type=ssh,mode=10000"), "invalid mount mode");
    assert!(
        Mount::parse("type=ssh,mode=0800", "/", 0).is_err(),
        "not octal"
    );
    assert!(Mount::parse("type=ssh,mode=", "/", 0).is_err());
    assert!(Mount::parse("type=cache,target=/c,uid=-1", "/", 0).is_err());
    assert!(Mount::parse("type=cache,target=/c,gid=4294967296", "/", 0).is_err());
    assert!(Mount::parse("type=cache,target=/c,uid=root", "/", 0).is_err());
}

#[test]
fn bind_mounts_take_no_ownership_options() {
    for key in ["uid=1", "gid=1", "mode=0644"] {
        let option = key.split('=').next().unwrap();
        assert_eq!(
            error(&format!("type=bind,target=/x,{key}")),
            format!("unsupported Bind mount option {option}")
        );
    }
}

#[test]
fn tmpfs_size_is_validated() {
    assert_eq!(parse("type=tmpfs,target=/t,size=1g").size, Some(1 << 30));
    assert_eq!(parse("type=tmpfs,target=/t,size=512").size, Some(512));
    assert_eq!(error("type=tmpfs,target=/t,size=0"), "size out of range 0");
    assert_eq!(
        error("type=cache,target=/t,size=1m"),
        "unsupported Cache mount option size"
    );
}

#[test]
fn bind_and_cache_sources() {
    let m = parse("type=bind,source=sub/dir,target=/x,from=builder");
    assert_eq!(m.source, "sub/dir");
    assert_eq!(m.from.as_deref(), Some("builder"));
    assert_eq!(parse("type=cache,src=/data,target=/x").source, "/data");
    for raw in [
        "type=bind,source=../outside,target=/x",
        "type=bind,src=a/../../b,target=/x",
        "type=cache,source=..,target=/x",
    ] {
        assert!(error(raw).starts_with("invalid path "), "{raw}");
    }
    assert_eq!(
        error("type=tmpfs,target=/x,source=a"),
        "unsupported Tmpfs mount option source"
    );
    assert_eq!(
        error("type=secret,id=s,from=stage"),
        "unsupported Secret mount option from"
    );
}

#[test]
fn quoted_option_values_may_contain_commas() {
    let m = parse(r#"type=bind,"source=a,b",target=/x"#);
    assert_eq!(m.source, "a,b");
    assert_eq!(
        error(r#"type=bind,target="/x"#),
        "unclosed quote in options"
    );
}

#[test]
fn unknown_or_valueless_options_are_rejected() {
    assert_eq!(
        error("type=cache,target=/x,foo"),
        "unsupported Cache mount option foo"
    );
    assert_eq!(
        error("type=cache,target=/x,"),
        "unsupported Cache mount option "
    );
    assert_eq!(
        error("type=bind,target=/x,id=a"),
        "unsupported Bind mount option id"
    );
    assert_eq!(
        error("type=tmpfs,target=/x,id=a"),
        "unsupported Tmpfs mount option id"
    );
}

#[test]
fn secret_id_target_and_env_defaults() {
    let m = parse("type=secret,id=token");
    assert_eq!(
        (m.id.as_str(), m.target.as_str()),
        ("token", "/run/secrets/token")
    );
    assert!(m.env.is_none());

    let m = parse("type=secret,target=/root/.npmrc");
    assert_eq!(m.id, ".npmrc", "id defaults to the target file name");
    assert_eq!(m.target, "/root/.npmrc");

    let m = parse("type=secret,id=aws,env=AWS_KEY");
    assert_eq!(m.id, "aws");
    assert!(m.target.is_empty(), "env-only secret has no file");
    assert_eq!(m.env.as_deref(), Some("AWS_KEY"));

    let m = parse("type=secret,env=TOKEN,target=/t");
    assert_eq!((m.id.as_str(), m.target.as_str()), ("TOKEN", "/t"));

    let m = parse("type=secret,id=a/b");
    assert_eq!(m.target, "/run/secrets/a/b");
}

#[test]
fn secret_without_id_target_or_env_is_rejected() {
    assert_eq!(error("type=secret"), "secret requires id, target or env");
    assert_eq!(
        error("type=secret,required"),
        "secret requires id, target or env"
    );
}

#[test]
fn secret_id_cannot_escape_the_secrets_directory() {
    for raw in ["type=secret,id=..", "type=secret,id=../../etc/passwd"] {
        assert!(error(raw).starts_with("invalid path "), "{raw}");
    }
}

#[test]
fn secret_env_names_are_validated() {
    assert_eq!(
        error("type=secret,id=s,env="),
        "invalid secret environment name"
    );
    assert_eq!(
        error("type=secret,id=s,env=A=B"),
        "invalid secret environment name"
    );
    assert_eq!(
        error("type=secret,id=s,env=A\0B"),
        "invalid secret environment name"
    );
    assert_eq!(
        error("type=cache,target=/x,env=A"),
        "unsupported Cache mount option env"
    );
}

#[test]
fn required_is_limited_to_secret_and_ssh() {
    assert!(parse("type=secret,id=s,required").required);
    assert!(parse("type=ssh,required=true").required);
    assert!(!parse("type=ssh,required=false").required);
    assert_eq!(
        error("type=cache,target=/x,required"),
        "unsupported Cache mount option required"
    );
}

#[test]
fn ssh_defaults_use_the_mount_index() {
    let m = Mount::parse("type=ssh", "/", 3).unwrap();
    assert_eq!(m.id, "default");
    assert_eq!(m.target, "/run/buildkit/ssh_agent.3");
    let m = Mount::parse("type=ssh,id=github,target=/agent.sock", "/", 0).unwrap();
    assert_eq!(
        (m.id.as_str(), m.target.as_str()),
        ("github", "/agent.sock")
    );
}

#[test]
fn cache_key_prefers_diff_ids_over_compressed_seeds() {
    let descriptor = |digest: &str| Descriptor {
        media_type: crate::store::LAYER.into(),
        digest: digest.into(),
        size: 1,
        extra: Default::default(),
    };
    let key = |m: &Mount| serde_json::to_string(&m.cache_key()).unwrap();
    let mut a = parse("type=bind,target=/x");
    let mut b = parse("type=bind,target=/x");
    a.seed = Some(vec![descriptor("sha256:aa")]);
    b.seed = Some(vec![descriptor("sha256:bb")]);
    assert_ne!(key(&a), key(&b), "without diff_ids the seed is the input");
    a.seed_diff_ids = Some(vec!["sha256:dd".into()]);
    b.seed_diff_ids = Some(vec!["sha256:dd".into()]);
    assert_eq!(key(&a), key(&b), "recompressed seed keeps the key");
    b.seed_diff_ids = Some(vec!["sha256:ee".into()]);
    assert_ne!(key(&a), key(&b));
    let c = parse("type=bind,target=/x,rw");
    let d = parse("type=bind,target=/x");
    assert_ne!(key(&c), key(&d), "readonly is part of the key");
}

#[test]
fn secret_file_is_loaded_only_when_a_mount_uses_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("token");
    std::fs::write(&file, b"s3cr3t").unwrap();
    let mounts = [parse("type=secret,id=token")];
    let spec = format!("id=token,src={}", file.display());
    let unused = format!("id=other,source={}", dir.path().join("missing").display());
    let opts = build(&["--secret", &spec, "--secret", &unused]);
    let inputs = Inputs::load(&opts, &mounts).unwrap();
    assert_eq!(
        inputs.secrets,
        BTreeMap::from([("token".to_owned(), b"s3cr3t".to_vec())])
    );
    assert!(inputs.ssh.is_empty());

    // type=file without src reads a file named after the id.
    let opts = build(&["--secret", "id=token,type=file"]);
    let err = Inputs::load(&opts, &mounts).err().unwrap();
    assert_eq!(err.to_string(), "missing file for secret token");
}

#[test]
fn secret_specification_errors() {
    let mounts = [parse("type=secret,id=a")];
    for (spec, message) in [
        ("src=/x", "--secret requires id"),
        ("id=,src=/x", "--secret requires id"),
        ("id=a,src=/x,env=X", "secret cannot use both env and src"),
        ("id=a,mode=0400", "invalid secret option mode"),
        ("id=a,type=pipe", "invalid secret option type"),
        ("id=a,src", "invalid --secret specification"),
        (
            "id=a,src=/nonexistent/flashbake",
            "missing file for secret a",
        ),
    ] {
        let err = Inputs::load(&build(&["--secret", spec]), &mounts)
            .err()
            .unwrap_or_else(|| panic!("{spec} must fail"));
        assert_eq!(err.to_string(), message, "{spec}");
    }
}

#[test]
fn secret_from_missing_environment_variable_is_reported() {
    let mounts = [parse("type=secret,id=a")];
    let opts = build(&[
        "--secret",
        "id=a,env=FLASHBAKE_TEST_VARIABLE_THAT_IS_NEVER_SET_7f3a",
    ]);
    assert_eq!(
        Inputs::load(&opts, &mounts).err().unwrap().to_string(),
        "missing environment for secret a"
    );
}

#[test]
fn oversized_and_duplicate_secrets_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big");
    std::fs::write(&big, vec![b'x'; 512 * 1024 + 1]).unwrap();
    let limit = dir.path().join("limit");
    std::fs::write(&limit, vec![b'x'; 512 * 1024]).unwrap();
    let mounts = [parse("type=secret,id=a")];
    let spec = |path: &std::path::Path| format!("id=a,src={}", path.display());

    let err = Inputs::load(&build(&["--secret", &spec(&big)]), &mounts)
        .err()
        .unwrap();
    assert_eq!(err.to_string(), "secret a exceeds 512 KiB");
    let inputs = Inputs::load(&build(&["--secret", &spec(&limit)]), &mounts).unwrap();
    assert_eq!(inputs.secrets["a"].len(), 512 * 1024);

    let err = Inputs::load(
        &build(&["--secret", &spec(&limit), "--secret", &spec(&limit)]),
        &mounts,
    )
    .err()
    .unwrap();
    assert_eq!(err.to_string(), "duplicate secret a");
}

#[test]
fn required_mounts_must_be_supplied() {
    let opts = build(&[]);
    let err = Inputs::load(&opts, &[parse("type=secret,id=key,required")])
        .err()
        .unwrap();
    assert_eq!(err.to_string(), "missing required Secret mount key");
    let err = Inputs::load(&opts, &[parse("type=ssh,id=git,required")])
        .err()
        .unwrap();
    assert_eq!(err.to_string(), "missing required Ssh mount git");
    // Optional mounts are allowed to stay empty.
    let inputs = Inputs::load(&opts, &[parse("type=secret,id=key"), parse("type=ssh")]).unwrap();
    assert!(inputs.secrets.is_empty() && inputs.ssh.is_empty());
}

#[test]
fn ssh_specification_errors_and_unused_ids() {
    let mounts = [parse("type=ssh,id=git")];
    let err = Inputs::load(&build(&["--ssh", "=/tmp/key"]), &mounts)
        .err()
        .unwrap();
    assert_eq!(err.to_string(), "missing SSH id");
    // An id no mount uses is skipped before any socket or key path is read.
    let inputs = Inputs::load(&build(&["--ssh", "other=/nonexistent/key"]), &mounts).unwrap();
    assert!(inputs.ssh.is_empty());
}
