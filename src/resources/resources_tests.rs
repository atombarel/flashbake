//! RUN policy comes from command-line flags and Dockerfile options. Every
//! relaxation (insecure mode, devices, seccomp) must need an explicit
//! entitlement, and malformed values must fail instead of being ignored.
use super::*;
use crate::cli::{Action, Cli};
use clap::Parser;

fn build(args: &[&str]) -> Build {
    let cli = Cli::try_parse_from(["flashbake", "build", "."].iter().chain(args)).unwrap();
    let Action::Build(build) = cli.command else {
        unreachable!()
    };
    *build
}

fn parse(args: &[&str], security: &str, devices: &[&str]) -> Result<Resources> {
    Resources::parse(&build(args), security, devices)
}

fn message(result: Result<Resources>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(e) => format!("{e:#}"),
    }
}

#[test]
fn sizes_accept_binary_suffixes_in_any_case() {
    for (input, expected) in [
        ("1", 1),
        ("1b", 1),
        ("2k", 2 << 10),
        ("2KB", 2 << 10),
        ("2KiB", 2 << 10),
        ("3m", 3 << 20),
        ("3Mb", 3 << 20),
        ("1g", 1 << 30),
        ("1GiB", 1 << 30),
        ("1t", 1 << 40),
        ("9223372036854775807", i64::MAX as u64),
        ("8388607t", 8388607 << 40),
    ] {
        assert_eq!(bytes(input).unwrap(), expected, "{input}");
    }
    for input in [
        "",
        "k",
        "1.5g",
        "1 g",
        " 1",
        "1e3",
        "+1",
        "1kk",
        "1p",
        // 2^63 bytes no longer fits an i64 cgroup value.
        "8388608t",
        "9223372036854775808",
        "18446744073709551615",
        "99999999999999999999",
    ] {
        assert!(bytes(input).is_err(), "{input:?}");
    }
}

#[test]
fn ulimits_map_to_rlimit_names_and_accept_unlimited() {
    assert_eq!(
        ulimit("nofile=1024").unwrap(),
        json!({"type": "RLIMIT_NOFILE", "soft": 1024, "hard": 1024})
    );
    assert_eq!(
        ulimit("core=-1").unwrap(),
        json!({"type": "RLIMIT_CORE", "soft": u64::MAX, "hard": u64::MAX})
    );
    assert_eq!(
        ulimit("nproc=10:unlimited").unwrap(),
        json!({"type": "RLIMIT_NPROC", "soft": 10, "hard": u64::MAX})
    );
    for text in [
        "nofile",
        "NOFILE=1",
        "bogus=1",
        "nofile=x",
        "nofile=-2",
        "nofile=1:2:3",
        "nofile=",
        "stack=unlimited:10",
    ] {
        assert!(ulimit(text).is_err(), "{text}");
    }
}

#[test]
fn host_entries_accept_names_lists_and_ipv6() {
    let base = "127.0.0.1 localhost buildkitsandbox\n::1 localhost ip6-localhost ip6-loopback\n";
    assert_eq!(hosts(&[]).unwrap(), base);
    let list = [
        "a,b=10.0.0.1",
        "db:192.168.1.2",
        "v6=fe80::1",
        "gw=host-gateway",
        "x.y-z_1=[::2]",
    ]
    .map(String::from);
    assert_eq!(
        hosts(&list).unwrap(),
        format!(
            "{base}10.0.0.1 a\n10.0.0.1 b\n192.168.1.2 db\nfe80::1 v6\nhost-gateway gw\n::2 x.y-z_1\n"
        )
    );
}

#[test]
fn host_entries_reject_malformed_names_and_addresses() {
    for spec in [
        "noaddr",
        "x=not-an-ip",
        "x=1.2.3",
        "=1.2.3.4",
        "a,,b=1.2.3.4",
        "a b=1.2.3.4",
        "bad/name=1.2.3.4",
        "tab\tname=1.2.3.4",
        "x=1.2.3.4\n5.6.7.8 evil",
    ] {
        assert!(hosts(&[spec.to_owned()]).is_err(), "{spec:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn hosts_file_without_host_gateway_is_unchanged() {
    let resources = parse(&["--add-host", "a=1.2.3.4"], "sandbox", &[]).unwrap();
    assert_eq!(resources.hosts_file().unwrap(), resources.hosts.as_bytes());
}

#[test]
fn sandbox_defaults_match_buildkit_and_filter_dangerous_syscalls() {
    let resources = parse(&[], "sandbox", &[]).unwrap();
    assert_eq!(resources.shm, 64 << 20);
    assert!(resources.cgroups.is_empty());
    assert!(resources.limits.is_empty());
    assert!(resources.devices.is_empty());
    assert!(
        !resources.no_new_privileges,
        "BuildKit allows setuid programs"
    );
    assert!(!resources.insecure);
    let seccomp = resources.seccomp.unwrap();
    assert_eq!(seccomp["defaultAction"], "SCMP_ACT_ALLOW");
    let rule = &seccomp["syscalls"][0];
    assert_eq!(rule["action"], "SCMP_ACT_ERRNO");
    let names: Vec<_> = rule["names"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for name in [
        "mount",
        "bpf",
        "keyctl",
        "setns",
        "kexec_load",
        "userfaultfd",
    ] {
        assert!(names.contains(&name), "{name}");
    }
    assert!(!names.contains(&"read"));
}

#[test]
fn insecure_mode_requires_the_entitlement() {
    assert_eq!(
        message(parse(&[], "insecure", &[])),
        "RUN --security=insecure requires --allow security.insecure"
    );
    assert_eq!(
        message(parse(&["--allow", "network.host"], "insecure", &[])),
        "RUN --security=insecure requires --allow security.insecure"
    );
    let resources = parse(&["--allow", "security.insecure"], "insecure", &[]).unwrap();
    assert!(resources.insecure);
    assert!(!resources.no_new_privileges);
    assert!(resources.seccomp.is_none());
    // The entitlement alone does not relax a sandboxed step.
    let sandboxed = parse(&["--allow", "security.insecure"], "sandbox", &[]).unwrap();
    assert!(!sandboxed.insecure && !sandboxed.no_new_privileges);
    assert!(sandboxed.seccomp.is_some());
    assert_eq!(
        message(parse(&[], "privileged", &[])),
        "unknown RUN security mode privileged"
    );
}

#[test]
fn unknown_entitlements_are_rejected() {
    assert_eq!(
        message(parse(&["--allow", "network.host,root"], "sandbox", &[])),
        "unknown entitlement root"
    );
    assert!(
        parse(
            &["--allow", "network.host,device,device=/dev/kvm"],
            "sandbox",
            &[]
        )
        .is_ok()
    );
}

#[test]
fn cgroup_limits_are_converted_and_bounded() {
    let resources = parse(
        &[
            "--memory",
            "512m",
            "--cpus",
            "1.5",
            "--pids-limit",
            "100",
            "--shm-size",
            "1g",
            "--ulimit",
            "nofile=10:20",
        ],
        "sandbox",
        &[],
    )
    .unwrap();
    assert_eq!(resources.cgroups["memory"], json!({"limit": 512u64 << 20}));
    assert_eq!(
        resources.cgroups["cpu"],
        json!({"period": 100000, "quota": 150000})
    );
    assert_eq!(resources.cgroups["pids"], json!({"limit": 100}));
    assert_eq!(resources.shm, 1 << 30);
    assert_eq!(resources.limits[0]["soft"], 10);
    let unlimited = parse(&["--pids-limit=-1"], "sandbox", &[]).unwrap();
    assert_eq!(unlimited.cgroups["pids"], json!({"limit": -1}));
    for args in [
        &["--cpus", "0.001"][..],
        &["--cpus", "NaN"],
        &["--cpus", "inf"],
        &["--cpus=-1"],
        &["--cpus", "two"],
        &["--pids-limit", "0"],
        &["--pids-limit=-2"],
        &["--memory", "0"],
        &["--shm-size", "lots"],
        &["--ulimit", "nofile=2:1"],
    ] {
        assert!(parse(args, "sandbox", &[]).is_err(), "{args:?}");
    }
}

#[test]
fn security_options_toggle_privileges_and_seccomp() {
    for (option, expected) in [
        ("no-new-privileges", true),
        ("no-new-privileges=false", false),
        ("no-new-privileges:false", false),
        ("no-new-privileges=true", true),
    ] {
        let resources = parse(&["--security-opt", option], "sandbox", &[]).unwrap();
        assert_eq!(resources.no_new_privileges, expected, "{option}");
    }
    assert!(
        parse(
            &["--security-opt", "no-new-privileges=maybe"],
            "sandbox",
            &[]
        )
        .is_err()
    );
    let unconfined = parse(&["--security-opt", "seccomp=unconfined"], "sandbox", &[]).unwrap();
    assert!(unconfined.seccomp.is_none());
    assert_eq!(
        message(parse(
            &["--security-opt", "apparmor=unconfined"],
            "sandbox",
            &[]
        )),
        "unsupported --security-opt apparmor"
    );
}

#[test]
fn seccomp_profiles_must_be_readable_oci_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.json");
    let profile = json!({"defaultAction": "SCMP_ACT_ERRNO", "syscalls": []});
    std::fs::write(&good, profile.to_string()).unwrap();
    let option = format!("seccomp={}", good.display());
    let resources = parse(&["--security-opt", &option], "sandbox", &[]).unwrap();
    assert_eq!(resources.seccomp, Some(profile));

    for (name, body) in [
        ("no-syscalls.json", r#"{"defaultAction":"SCMP_ACT_ALLOW"}"#),
        ("bad-action.json", r#"{"defaultAction":1,"syscalls":[]}"#),
        ("list.json", "[]"),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, body).unwrap();
        let option = format!("seccomp={}", path.display());
        assert_eq!(
            message(parse(&["--security-opt", &option], "sandbox", &[])),
            "invalid OCI seccomp profile",
            "{name}"
        );
    }
    let path = dir.path().join("broken.json");
    std::fs::write(&path, "{").unwrap();
    assert!(
        parse(
            &["--security-opt", &format!("seccomp={}", path.display())],
            "sandbox",
            &[]
        )
        .is_err()
    );
    let missing = format!("seccomp={}", dir.path().join("missing").display());
    assert!(
        message(parse(&["--security-opt", &missing], "sandbox", &[]))
            .starts_with("reading OCI seccomp profile")
    );
}

#[test]
fn devices_need_a_matching_entitlement() {
    let allow = ["--allow", "device=/dev/fuse"];
    let resources = parse(
        &allow,
        "sandbox",
        &[
            "/dev/fuse",
            "/dev/fuse,required",
            "/dev/fuse,required=false",
        ],
    )
    .unwrap();
    let selected: Vec<_> = resources
        .devices
        .iter()
        .map(|d| (d.name.as_str(), d.required))
        .collect();
    assert_eq!(
        selected,
        [
            ("/dev/fuse", false),
            ("/dev/fuse", true),
            ("/dev/fuse", false)
        ]
    );
    assert_eq!(
        message(parse(&allow, "sandbox", &["/dev/kvm"])),
        "RUN --device=/dev/kvm requires --allow device=/dev/kvm"
    );
    assert_eq!(
        message(parse(&[], "sandbox", &["/dev/fuse"])),
        "RUN --device=/dev/fuse requires --allow device=/dev/fuse"
    );
    assert_eq!(
        message(parse(&allow, "sandbox", &["/dev/fuse,optional"])),
        "unknown --device option"
    );
    assert!(parse(&allow, "sandbox", &["/dev/fuse,required=yes"]).is_err());
}

#[test]
fn device_selectors_cannot_name_host_files() {
    let allow = ["--allow", "device"];
    for name in [
        "/dev/null",
        "/dev/dri/card0",
        "vendor.com/gpu=all",
        "nvidia.com/gpu=*",
    ] {
        assert!(parse(&allow, "sandbox", &[name]).is_ok(), "{name}");
    }
    for name in ["/dev/../etc/shadow", "", "a b", "/dev/null;rm", "gpu\n"] {
        assert_eq!(
            message(parse(&allow, "sandbox", &[name])),
            "invalid device selector",
            "{name:?}"
        );
    }
    for name in ["/etc/shadow", "/dev", "/dev/", "/devices/x", "/"] {
        assert_eq!(
            message(parse(&allow, "sandbox", &[name])),
            "device paths must be under /dev",
            "{name}"
        );
    }
}
