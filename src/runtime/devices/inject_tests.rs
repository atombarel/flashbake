//! Device requests. CDI specs come from FLASHBAKE_CDI_DIR or the system
//! directories, which a test cannot provide, so named devices are only
//! tested where no vendor matches.
use super::*;

fn device(name: &str, required: bool) -> Device {
    Device {
        name: name.into(),
        required,
    }
}

fn config() -> Value {
    json!({"ociVersion":"1.0.2","process":{"args":["true"],"cwd":"/"},"mounts":[]})
}

fn assert_err<T>(result: Result<T>, expected: &str) {
    match result {
        Ok(_) => panic!("expected an error containing {expected:?}"),
        Err(e) => assert!(format!("{e:#}").contains(expected), "{e:#}"),
    }
}

#[test]
fn device_nodes_are_bound_without_exec_or_setuid() {
    let mut c = config();
    inject(
        &mut c,
        &[device("/dev/null", true), device("/dev/zero", false)],
    )
    .unwrap();
    assert_eq!(
        c["mounts"],
        json!([
            {"destination":"/dev/null","type":"bind","source":"/dev/null","options":["bind","nosuid","noexec"]},
            {"destination":"/dev/zero","type":"bind","source":"/dev/zero","options":["bind","nosuid","noexec"]}
        ])
    );
}

#[test]
fn only_device_nodes_can_be_bound() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("file");
    std::fs::write(&file, "").unwrap();
    // A symlink to a device is refused too: the bind would follow it.
    let link = tmp.path().join("null");
    std::os::unix::fs::symlink("/dev/null", &link).unwrap();
    for path in [&file, &link, &tmp.path().to_owned()] {
        let mut c = config();
        assert_err(
            inject(&mut c, &[device(path.to_str().unwrap(), false)]),
            "expected a device node",
        );
        assert_eq!(c, config());
    }
}

#[test]
fn missing_device_nodes_are_skipped_unless_required() {
    let mut c = config();
    inject(&mut c, &[device("/dev/flashbake-missing", false)]).unwrap();
    assert_eq!(c, config());
    assert_err(
        inject(&mut c, &[device("/dev/flashbake-missing", true)]),
        "missing required device /dev/flashbake-missing",
    );
}

#[test]
fn device_nodes_need_an_oci_mount_list() {
    let mut c = json!({"process":{}});
    assert_err(
        inject(&mut c, &[device("/dev/null", true)]),
        "missing OCI mounts",
    );
}

#[test]
fn no_requests_leave_the_spec_unchanged() {
    let mut c = config();
    inject(&mut c, &[]).unwrap();
    assert_eq!(c, config());
}

#[test]
fn unknown_cdi_devices_fail_only_when_required() {
    let name = "flashbake.invalid/none=missing";
    let mut c = config();
    inject(&mut c, &[device(name, false)]).unwrap();
    assert_eq!(c, config());
    assert_err(
        inject(&mut c, &[device(name, true)]),
        &format!("required CDI device {name} was not found"),
    );
}
