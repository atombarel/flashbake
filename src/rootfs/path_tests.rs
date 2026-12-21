//! Path normalization and symlink resolution. Every image path, COPY
//! destination and build context path goes through these functions, so each
//! test states one property a hostile Dockerfile, layer or context relies on
//! breaking.
use super::*;
use std::os::unix::fs::symlink;

fn catalog(links: &[(&str, &str)], dirs: &[&str]) -> Catalog {
    let info = FileInfo {
        uid: 0,
        gid: 0,
        mode: 0o755,
        mtime: 0,
    };
    let mut catalog = Catalog::default();
    for (name, target) in links {
        catalog.nodes.insert(
            PathBuf::from(name),
            (Node::Link(PathBuf::from(target)), info),
        );
    }
    for name in dirs {
        catalog.nodes.insert(PathBuf::from(name), (Node::Dir, info));
    }
    catalog
}

#[test]
fn clean_drops_root_and_dot_components() {
    for (input, expected) in [
        ("", ""),
        (".", ""),
        ("/", ""),
        ("//", ""),
        ("a", "a"),
        ("/a/b", "a/b"),
        ("./a/./b/", "a/b"),
        ("a//b", "a/b"),
        // A name that only looks special is a normal component.
        ("...", "..."),
        ("a/..b/c..", "a/..b/c.."),
        (".wh..wh..opq", ".wh..wh..opq"),
    ] {
        assert_eq!(
            clean(Path::new(input)).unwrap(),
            Path::new(expected),
            "{input:?}"
        );
    }
}

#[test]
fn clean_rejects_every_parent_component() {
    // Unlike `absolute`, `clean` never interprets `..`: an archive or a
    // descriptor that contains one is hostile or broken.
    for input in [
        "..",
        "../a",
        "a/..",
        "a/../b",
        "/../a",
        "a/b/../../..",
        "./..",
    ] {
        assert!(clean(Path::new(input)).is_err(), "{input:?}");
    }
}

#[test]
fn absolute_resolves_parents_lexically_and_never_above_root() {
    for (cwd, path, expected) in [
        ("/", "", "/"),
        ("/", ".", "/"),
        ("/", "a", "/a"),
        ("/app", "", "/app"),
        ("/app", "src", "/app/src"),
        ("/app", "/etc", "/etc"),
        ("/app", "..", "/"),
        ("/app", "../..", "/"),
        ("/app", "../../../etc/passwd", "/etc/passwd"),
        ("/a/b", "../c/./d/", "/a/c/d"),
        ("relative", "x", "/relative/x"),
    ] {
        assert_eq!(absolute(cwd, path).unwrap(), expected, "{cwd:?} {path:?}");
    }
}

#[test]
fn destination_follows_image_symlinks_inside_the_image() {
    let catalog = catalog(
        &[
            ("usr/local/bin", "/opt/bin"),
            ("etc/alternatives/java", "../../usr/lib/jvm/bin/java"),
            ("escape", "../../../../.."),
            ("abs", "/"),
            ("var/run", "../run"),
        ],
        &["usr", "usr/local", "etc", "etc/alternatives", "var"],
    );
    for (input, expected) in [
        // An absolute symlink resolves inside the image, not on the host.
        ("/usr/local/bin/tool", "opt/bin/tool"),
        ("usr/local/bin", "opt/bin"),
        ("/etc/alternatives/java", "usr/lib/jvm/bin/java"),
        // A relative symlink cannot climb above the image root.
        ("/escape/etc/passwd", "etc/passwd"),
        ("/abs/abs/abs/x", "x"),
        ("/var/run/docker.sock", "run/docker.sock"),
        // `..` after a symlink applies to the target, as in the kernel.
        ("/usr/local/bin/../lib", "opt/lib"),
        ("/missing/../x", "x"),
        ("/", ""),
    ] {
        assert_eq!(
            catalog.destination(input).unwrap(),
            Path::new(expected),
            "{input:?}"
        );
    }
}

#[test]
fn destination_rejects_symlink_loops_and_deep_chains() {
    let looped = catalog(&[("a", "b"), ("b", "a")], &[]);
    let error = looped.destination("/a/file").unwrap_err().to_string();
    assert!(error.contains("too many symlinks"), "{error}");
    let itself = catalog(&[("self", "./self")], &[]);
    assert!(itself.destination("self").is_err());

    // Linux follows at most 40 symlinks. Accept a chain of exactly 40.
    let chain = |n: usize| {
        let names: Vec<_> = (0..=n).map(|i| format!("l{i}")).collect();
        let links: Vec<_> = (0..n)
            .map(|i| (names[i].clone(), names[i + 1].clone()))
            .collect();
        let links: Vec<_> = links
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        catalog(&links, &[]).destination("l0")
    };
    assert_eq!(chain(40).unwrap(), Path::new("l40"));
    assert!(chain(41).is_err());
}

/// A context or rootfs on disk with symlinks that try to leave it.
fn hostile_tree() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("root");
    let outside = base.join("outside");
    fs::create_dir_all(root.join("dir/sub")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret"), "host").unwrap();
    fs::write(root.join("dir/file"), "inside").unwrap();
    symlink(&outside, root.join("absolute")).unwrap();
    symlink("../../../../../../..", root.join("climb")).unwrap();
    symlink("../outside", root.join("sibling")).unwrap();
    symlink("..", root.join("dir/up")).unwrap();
    symlink("sub", root.join("dir/down")).unwrap();
    symlink("/dir/file", root.join("rooted")).unwrap();
    symlink("loop", root.join("loop")).unwrap();
    symlink("missing/target", root.join("dangling")).unwrap();
    (temp, root, outside)
}

#[test]
fn resolve_keeps_every_symlink_inside_the_root() {
    let (_temp, root, outside) = hostile_tree();
    for (input, expected) in [
        ("dir/file", "dir/file"),
        ("/dir/file", "dir/file"),
        ("rooted", "dir/file"),
        ("dir/up/dir/up/dir/file", "dir/file"),
        ("dir/down/../file", "dir/file"),
        ("climb/dir/file", "dir/file"),
        ("climb/etc/passwd", "etc/passwd"),
        ("sibling/secret", "outside/secret"),
        ("dangling", "missing/target"),
        ("../../dir/file", "dir/file"),
    ] {
        assert_eq!(
            resolve(&root, Path::new(input)).unwrap(),
            root.join(expected),
            "{input:?}"
        );
    }
    // An absolute symlink to a real host directory resolves to the same
    // path below the root, which does not exist.
    let resolved = resolve(&root, Path::new("absolute/secret")).unwrap();
    assert!(resolved.starts_with(&root), "{}", resolved.display());
    assert_eq!(
        resolved,
        root.join(outside.strip_prefix("/").unwrap()).join("secret")
    );
    assert!(!resolved.exists());
}

#[test]
fn resolve_returns_a_path_without_symlinked_ancestors() {
    let (_temp, root, _) = hostile_tree();
    for input in [
        "dir/down/x",
        "dir/up/dir/down",
        "climb/dir/up/dir",
        "rooted",
        "absolute/secret",
    ] {
        let resolved = resolve(&root, Path::new(input)).unwrap();
        let mut path = root.clone();
        for component in resolved.strip_prefix(&root).unwrap().components() {
            path.push(component);
            assert!(
                !path.is_symlink(),
                "{input:?}: {} is a symlink",
                path.display()
            );
        }
    }
}

#[test]
fn resolve_rejects_loops() {
    let (_temp, root, _) = hostile_tree();
    assert!(resolve(&root, Path::new("loop")).is_err());
    assert!(resolve(&root, Path::new("loop/x")).is_err());
}

#[test]
fn checked_path_refuses_to_write_through_a_symlinked_ancestor() {
    let (_temp, root, outside) = hostile_tree();
    assert_eq!(
        checked_path(&root, Path::new("dir/new")).unwrap(),
        root.join("dir/new")
    );
    // The last component may be a symlink: the caller replaces it.
    assert_eq!(
        checked_path(&root, Path::new("absolute")).unwrap(),
        root.join("absolute")
    );
    for input in [
        "absolute/secret",
        "sibling/secret",
        "dir/up/x",
        "climb/x",
        "dangling/x",
    ] {
        let error = checked_path(&root, Path::new(input)).unwrap_err();
        assert!(error.to_string().contains("symlink"), "{input:?}: {error}");
    }
    for input in ["../outside/secret", "dir/../../x"] {
        assert!(checked_path(&root, Path::new(input)).is_err(), "{input:?}");
    }
    assert_eq!(fs::read_to_string(outside.join("secret")).unwrap(), "host");
}
