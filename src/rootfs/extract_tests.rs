//! Hostile archives against the two host-side extractors:
//!
//! - `unpack_files` and `merge_files` unpack ADD archives, context archives
//!   and local exports into a directory on the user's machine;
//! - `extract` in portable mode flattens image layers for cross-stage COPY
//!   and local or tar output.
//!
//! Each archive tries to write, link or delete outside the root, or to leave
//! a privileged file behind. `Sandbox::check` compares a canary directory
//! beside the root before and after, including link counts.
use super::*;
use crate::testing::{Kind, RawTar, Sandbox};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink};

/// Builds a hostile archive, possibly after preparing the sandbox.
type Attack = Box<dyn Fn(&Sandbox) -> Vec<u8>>;

fn unpack(sandbox: &Sandbox, archive: Vec<u8>) -> Result<Catalog> {
    unpack_files(&archive[..], &sandbox.root)
}

fn merge(sandbox: &Sandbox, archive: Vec<u8>) -> Result<()> {
    merge_files(&archive[..], &sandbox.root)
}

fn assert_err<T>(result: Result<T>, expected: &str) {
    match result {
        Ok(_) => panic!("expected an error containing {expected:?}"),
        Err(e) => assert!(format!("{e:#}").contains(expected), "{e:#}"),
    }
}

/// Every way to spell "the outside directory" in a link target.
fn escapes(sandbox: &Sandbox) -> Vec<PathBuf> {
    vec![
        sandbox.outside.clone(),
        PathBuf::from("../outside"),
        PathBuf::from("../../../../../../../..").join(sandbox.outside.strip_prefix("/").unwrap()),
    ]
}

#[test]
fn archive_rejects_parent_components() {
    for name in [
        "../outside/pwned",
        "a/../../outside/pwned",
        "./../pwned",
        "..",
    ] {
        let sandbox = Sandbox::new();
        let archive = RawTar::build(|t| {
            t.file(name, b"x");
        });
        assert_err(unpack(&sandbox, archive), "invalid path");
        sandbox.check();
    }
}

#[test]
fn archive_rejects_parent_components_in_gnu_long_names() {
    let sandbox = Sandbox::new();
    let name = format!("{}{}outside/pwned", "a/".repeat(60), "../".repeat(61));
    assert!(name.len() > 100);
    let archive = RawTar::build(|t| {
        t.file(&name, b"x");
    });
    assert_err(unpack(&sandbox, archive), "invalid path");
    sandbox.check();
}

#[test]
fn archive_absolute_names_land_inside_the_root() {
    let sandbox = Sandbox::new();
    let host = sandbox.outside.join("pwned");
    let archive = RawTar::build(|t| {
        t.file("/etc/passwd", b"root")
            .file(host.to_str().unwrap(), b"x");
    });
    let catalog = unpack(&sandbox, archive).unwrap();
    assert_eq!(fs::read(sandbox.root.join("etc/passwd")).unwrap(), b"root");
    let inside = sandbox.root.join(host.strip_prefix("/").unwrap());
    assert_eq!(fs::read(inside).unwrap(), b"x");
    assert!(catalog.exists(Path::new("etc/passwd")));
    sandbox.check();
}

#[test]
fn archive_cannot_write_through_its_own_symlink() {
    for target in escapes(&Sandbox::new()) {
        for name in ["link/pwned", "link/dir/pwned", "link/dir/file"] {
            let sandbox = Sandbox::new();
            let target = if target.is_absolute() {
                sandbox.outside.clone()
            } else {
                target.clone()
            };
            let archive = RawTar::build(|t| {
                t.symlink("link", &target).file(name, b"pwned");
            });
            assert_err(unpack(&sandbox, archive), "symlink");
            sandbox.check();
        }
    }
}

#[test]
fn archive_cannot_write_through_a_symlink_that_replaced_a_directory() {
    let sandbox = Sandbox::new();
    let archive = RawTar::build(|t| {
        t.dir("d/")
            .symlink("d", &sandbox.outside)
            .file("d/pwned", b"x");
    });
    assert_err(unpack(&sandbox, archive), "symlink");
    sandbox.check();
}

#[test]
fn merge_cannot_write_through_a_symlink_already_in_the_output() {
    let sandbox = Sandbox::new();
    symlink(&sandbox.outside, sandbox.root.join("out")).unwrap();
    let archive = RawTar::build(|t| {
        t.file("out/pwned", b"x");
    });
    assert_err(merge(&sandbox, archive), "symlink");
    sandbox.check();
}

#[test]
fn archive_replaces_a_symlink_instead_of_writing_through_it() {
    let sandbox = Sandbox::new();
    let secret = sandbox.outside.join("secret");
    let archive = RawTar::build(|t| {
        t.symlink("f", &secret).file("f", b"new");
    });
    let catalog = unpack(&sandbox, archive).unwrap();
    assert_eq!(fs::read(sandbox.root.join("f")).unwrap(), b"new");
    assert!(!sandbox.root.join("f").is_symlink());
    assert!(matches!(catalog.nodes[Path::new("f")].0, Node::File));
    sandbox.check();

    // The same when the symlink was already in the output directory.
    let sandbox = Sandbox::new();
    symlink(sandbox.outside.join("secret"), sandbox.root.join("f")).unwrap();
    merge(
        &sandbox,
        RawTar::build(|t| {
            t.file("f", b"new");
        }),
    )
    .unwrap();
    assert_eq!(fs::read(sandbox.root.join("f")).unwrap(), b"new");
    sandbox.check();
}

#[test]
fn archive_hard_links_must_target_an_earlier_regular_file() {
    let cases: Vec<(&str, Attack)> = vec![
        (
            "absolute target",
            Box::new(|s| {
                RawTar::build(|t| {
                    t.hardlink("h", s.outside.join("secret"));
                })
            }),
        ),
        (
            "parent target",
            Box::new(|_| {
                RawTar::build(|t| {
                    t.hardlink("h", "../outside/secret");
                })
            }),
        ),
        (
            "target is a symlink",
            Box::new(|s| {
                RawTar::build(|t| {
                    t.symlink("l", s.outside.join("secret")).hardlink("h", "l");
                })
            }),
        ),
        (
            "target below a symlink",
            Box::new(|s| {
                RawTar::build(|t| {
                    t.symlink("l", &s.outside).hardlink("h", "l/secret");
                })
            }),
        ),
        (
            "target not in the archive",
            Box::new(|s| {
                fs::write(s.root.join("existing"), "user data").unwrap();
                RawTar::build(|t| {
                    t.hardlink("h", "existing");
                })
            }),
        ),
        (
            "target is a directory",
            Box::new(|_| {
                RawTar::build(|t| {
                    t.dir("d/").hardlink("h", "d");
                })
            }),
        ),
        (
            "empty target",
            Box::new(|_| {
                RawTar::build(|t| {
                    t.hardlink("h", "");
                })
            }),
        ),
    ];
    for (case, archive) in cases {
        let sandbox = Sandbox::new();
        let archive = archive(&sandbox);
        assert!(unpack(&sandbox, archive).is_err(), "{case}");
        assert!(!sandbox.root.join("h").exists(), "{case}");
        sandbox.check();
    }

    let sandbox = Sandbox::new();
    let archive = RawTar::build(|t| {
        t.file("a", b"data").hardlink("b", "a").hardlink("/c", "/a");
    });
    unpack(&sandbox, archive).unwrap();
    let ino = |p: &str| fs::metadata(sandbox.root.join(p)).unwrap().ino();
    assert_eq!(ino("a"), ino("b"));
    assert_eq!(ino("a"), ino("c"));
    sandbox.check();
}

#[test]
fn archive_never_leaves_privileged_files_on_the_host() {
    let archive = || {
        RawTar::build(|t| {
            t.file_mode("suid", 0o4755, b"x")
                .file_mode("sgid", 0o2755, b"x")
                .dir_mode("sgid-dir", 0o2775)
                .dir_mode("sticky", 0o1777)
                .special(Kind::CharDevice, "null")
                .special(Kind::BlockDevice, "sda");
        })
    };
    let sandbox = Sandbox::new();
    let catalog = unpack(&sandbox, archive()).unwrap();
    sandbox.check_host_safe();
    // The catalog keeps the image's metadata for the layer it produces.
    assert_eq!(catalog.nodes[Path::new("suid")].1.mode & 0o7777, 0o4755);
    assert_eq!(catalog.nodes[Path::new("sgid")].1.mode & 0o7777, 0o2755);
    assert!(matches!(
        catalog.nodes[Path::new("null")].0,
        Node::Device(crate::metadata::Device {
            block: false,
            major: 1,
            minor: 3
        })
    ));
    // A device becomes a placeholder FIFO, never a device node.
    let null = fs::symlink_metadata(sandbox.root.join("null")).unwrap();
    assert!(null.file_type().is_fifo());
    sandbox.check();
}

#[test]
fn merge_strips_setuid_and_setgid_bits() {
    let sandbox = Sandbox::new();
    merge(
        &sandbox,
        RawTar::build(|t| {
            t.file_mode("suid", 0o4755, b"x")
                .file_mode("sgid", 0o2711, b"x")
                .dir_mode("dir", 0o2775);
        }),
    )
    .unwrap();
    sandbox.check_host_safe();
    let mode = |p: &str| fs::metadata(sandbox.root.join(p)).unwrap().mode() & 0o7777;
    assert_eq!(mode("suid"), 0o755);
    assert_eq!(mode("sgid"), 0o711);
    assert_eq!(mode("dir"), 0o775);
}

#[test]
fn archive_never_restores_privileged_or_overlay_xattrs_on_the_host() {
    let sandbox = Sandbox::new();
    let mut tar = RawTar::default();
    tar.xattrs(&[
        ("security.capability", b"\x01\x00\x00\x02"),
        ("user.overlay.opaque", b"y"),
        ("trusted.overlay.redirect", b"/etc"),
    ]);
    tar.file("f", b"x");
    let catalog = unpack(&sandbox, tar.finish()).unwrap();
    let path = sandbox.root.join("f");
    for name in [
        "security.capability",
        "user.overlay.opaque",
        "trusted.overlay.redirect",
    ] {
        assert_eq!(xattr::get(&path, name).unwrap_or_default(), None, "{name}");
    }
    // The image metadata keeps the capability, not the overlay attributes.
    let attrs = catalog.attrs(Path::new("f")).unwrap();
    assert!(attrs.contains_key("security.capability"));
    assert!(!attrs.keys().any(|k| k.contains("overlay")));
}

#[test]
fn archive_keeps_unreadable_files_readable_until_they_are_published() {
    let sandbox = Sandbox::new();
    let catalog = unpack(
        &sandbox,
        RawTar::build(|t| {
            t.file_mode("private", 0o000, b"x");
        }),
    )
    .unwrap();
    // Later COPY steps read the staged file. The catalog keeps the real mode.
    assert_eq!(fs::read(sandbox.root.join("private")).unwrap(), b"x");
    assert_eq!(catalog.nodes[Path::new("private")].1.mode & 0o777, 0);

    // A local export applies a read-only directory mode after its children.
    let sandbox = Sandbox::new();
    merge(
        &sandbox,
        RawTar::build(|t| {
            t.dir_mode("locked/", 0o500).file("locked/inner", b"x");
        }),
    )
    .unwrap();
    let locked = sandbox.root.join("locked");
    assert_eq!(fs::metadata(&locked).unwrap().mode() & 0o777, 0o500);
    assert_eq!(fs::read(locked.join("inner")).unwrap(), b"x");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn merge_never_deletes_a_populated_directory_for_a_file() {
    let sandbox = Sandbox::new();
    fs::create_dir(sandbox.root.join("keep")).unwrap();
    fs::write(sandbox.root.join("keep/work"), "user data").unwrap();
    let error = merge(
        &sandbox,
        RawTar::build(|t| {
            t.file("keep", b"x");
        }),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("non-empty directory"),
        "{error:#}"
    );
    assert_eq!(
        fs::read_to_string(sandbox.root.join("keep/work")).unwrap(),
        "user data"
    );
}

#[test]
fn archive_skips_root_entries_and_rejects_unknown_types() {
    let sandbox = Sandbox::new();
    let catalog = unpack(
        &sandbox,
        RawTar::build(|t| {
            t.dir("./").dir("/").file("a", b"x");
        }),
    )
    .unwrap();
    assert_eq!(catalog.nodes.len(), 1);

    let mut tar = RawTar::default();
    tar.entry(Kind::File, b"sock", b"", 0o644, b"");
    let mut bytes = tar.finish();
    let mut header = tar::Header::from_byte_slice(&bytes[..512]).clone();
    header.set_entry_type(tar::EntryType::new(b'Z'));
    header.set_cksum();
    bytes[..512].copy_from_slice(header.as_bytes());
    let sandbox = Sandbox::new();
    assert_err(unpack(&sandbox, bytes), "invalid archive file");
}

// Portable layer extraction ------------------------------------------------

fn store(sandbox: &Sandbox) -> Store {
    Store::locked_in(&sandbox.scratch("store"), false).unwrap()
}

/// Apply the layers in order, like `flattened`, and stop at the first error.
fn layers(sandbox: &Sandbox, layers: &[Vec<u8>]) -> Result<()> {
    let store = store(sandbox);
    for bytes in layers {
        let d = store.put(crate::store::LAYER, bytes)?;
        extract(&store, &d, &sandbox.root, Extraction::Portable)?;
    }
    Ok(())
}

#[test]
fn layer_rejects_parent_components() {
    for name in [
        "../outside/pwned",
        "a/../../pwned",
        "../../../../../../tmp/pwned",
    ] {
        let sandbox = Sandbox::new();
        let layer = RawTar::build(|t| {
            t.file(name, b"x");
        });
        assert_err(layers(&sandbox, &[layer]), "invalid path");
        sandbox.check();
    }
}

#[test]
fn layer_cannot_write_through_a_symlink_from_an_earlier_layer() {
    for target in escapes(&Sandbox::new()) {
        for name in ["etc/pwned", "etc/dir/pwned", "etc/secret", "etc/link"] {
            let sandbox = Sandbox::new();
            let target = if target.is_absolute() {
                sandbox.outside.clone()
            } else {
                target.clone()
            };
            let base = RawTar::build(|t| {
                t.symlink("etc", &target);
            });
            let attack = RawTar::build(|t| {
                t.file(name, b"pwned");
            });
            assert!(
                layers(&sandbox, &[base, attack]).is_err(),
                "{target:?} {name}"
            );
            sandbox.check();
        }
    }
}

#[test]
fn layer_cannot_write_through_a_symlink_that_replaced_a_directory() {
    let sandbox = Sandbox::new();
    let layer = RawTar::build(|t| {
        t.dir("a/")
            .file("a/x", b"x")
            .symlink("a", &sandbox.outside)
            .file("a/dir/pwned", b"x");
    });
    assert_err(layers(&sandbox, &[layer]), "non-directory");
    assert!(sandbox.root.join("a").is_symlink());
    sandbox.check();
}

#[test]
fn layer_replaces_a_symlink_instead_of_writing_through_it() {
    let sandbox = Sandbox::new();
    let base = RawTar::build(|t| {
        t.symlink("f", sandbox.outside.join("secret"))
            .symlink("d", &sandbox.outside);
    });
    let update = RawTar::build(|t| {
        t.file("f", b"new").dir("d/");
    });
    layers(&sandbox, &[base, update]).unwrap();
    assert_eq!(fs::read(sandbox.root.join("f")).unwrap(), b"new");
    assert!(!sandbox.root.join("d").is_symlink());
    assert!(sandbox.root.join("d").is_dir());
    sandbox.check();
}

#[test]
fn layer_whiteouts_never_delete_through_a_symlink() {
    for (whiteout, expect_ok) in [
        ("link/.wh.secret", false),
        ("link/.wh.dir", false),
        ("link/.wh..wh..opq", true),
        // Removing the symlink itself is fine, its target stays.
        (".wh.link", true),
    ] {
        let sandbox = Sandbox::new();
        let base = RawTar::build(|t| {
            t.symlink("link", &sandbox.outside);
        });
        let attack = RawTar::build(|t| {
            t.file(whiteout, b"");
        });
        let result = layers(&sandbox, &[base, attack]);
        assert_eq!(result.is_ok(), expect_ok, "{whiteout}: {result:?}");
        sandbox.check();
    }
}

#[test]
fn layer_rejects_whiteouts_of_dot_and_dot_dot() {
    for whiteout in ["a/.wh..", "a/.wh...", "a/.wh."] {
        let sandbox = Sandbox::new();
        let base = RawTar::build(|t| {
            t.dir("a/").file("a/keep", b"x");
        });
        let attack = RawTar::build(|t| {
            t.file(whiteout, b"");
        });
        assert_err(layers(&sandbox, &[base, attack]), "invalid whiteout");
        assert!(sandbox.root.join("a/keep").exists(), "{whiteout}");
        sandbox.check();
    }
}

#[test]
fn layer_hard_links_stay_inside_the_root() {
    let cases: Vec<(&str, Attack)> = vec![
        (
            "absolute target",
            Box::new(|s| {
                RawTar::build(|t| {
                    t.hardlink("h", s.outside.join("secret"));
                })
            }),
        ),
        (
            "parent target",
            Box::new(|_| {
                RawTar::build(|t| {
                    t.hardlink("h", "../outside/secret");
                })
            }),
        ),
        (
            "target below a symlink",
            Box::new(|_| {
                RawTar::build(|t| {
                    t.hardlink("h", "link/secret");
                })
            }),
        ),
        (
            "target is a symlink",
            Box::new(|_| {
                RawTar::build(|t| {
                    t.hardlink("h", "file-link");
                })
            }),
        ),
    ];
    for (case, attack) in cases {
        let sandbox = Sandbox::new();
        let base = RawTar::build(|t| {
            t.symlink("link", &sandbox.outside)
                .symlink("file-link", sandbox.outside.join("secret"));
        });
        let attack = attack(&sandbox);
        assert!(layers(&sandbox, &[base, attack]).is_err(), "{case}");
        assert!(!sandbox.root.join("h").exists(), "{case}");
        sandbox.check();
    }
}

#[test]
fn layer_never_leaves_privileged_files_on_the_host() {
    let sandbox = Sandbox::new();
    let layer = RawTar::build(|t| {
        t.file_mode("bin/su", 0o4755, b"x")
            .file_mode("bin/wall", 0o2755, b"x")
            .special(Kind::CharDevice, "dev/null")
            .special(Kind::BlockDevice, "dev/sda")
            .special(Kind::Fifo, "run/fifo");
    });
    layers(&sandbox, &[layer]).unwrap();
    sandbox.check_host_safe();
    sandbox.check();
}

#[test]
fn layer_rejects_parent_components_in_a_later_layer_without_touching_the_root() {
    let sandbox = Sandbox::new();
    let base = RawTar::build(|t| {
        t.file("keep", b"x");
    });
    let attack = RawTar::build(|t| {
        t.file("../keep", b"pwned");
    });
    assert!(layers(&sandbox, &[base, attack]).is_err());
    assert_eq!(fs::read(sandbox.root.join("keep")).unwrap(), b"x");
    sandbox.check();
}

/// rmdir in a merged directory honors a 0:0 device below it, but returns
/// ENOTEMPTY for a user.overlay.whiteout file. Unprivileged mknod of 0:0
/// works since Linux 5.8.
#[cfg(target_os = "linux")]
#[test]
fn overlay_whiteouts_are_native_character_devices() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gone");
    whiteout(&path).unwrap();
    let meta = fs::symlink_metadata(&path).unwrap();
    assert!(meta.file_type().is_char_device(), "{meta:?}");
    assert_eq!(meta.rdev(), 0);
    assert_eq!(xattr::get(&path, "user.overlay.whiteout").unwrap(), None);
    assert_eq!(xattr::get(dir.path(), "user.overlay.opaque").unwrap(), None);
    assert!(
        whiteout(&path).is_err(),
        "an existing entry is never replaced"
    );
}
