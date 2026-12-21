//! COPY and ADD source selection in a hostile build context. A context can
//! come from an untrusted Git repository or archive: its symlinks must never
//! reach host files, and `.dockerignore` must hold whatever path the source
//! takes to a file (direct name, glob, symlink or parent directory).
use super::*;
use crate::testing::Sandbox;
use std::os::unix::fs::symlink;

struct Context {
    sandbox: Sandbox,
    store: Store,
    ignore: Ignore,
}

impl Context {
    fn new(rules: &str) -> Self {
        let sandbox = Sandbox::new();
        let store = Store::locked_in(&sandbox.scratch("store"), false).unwrap();
        let root = &sandbox.root;
        fs::create_dir_all(root.join("app/sub")).unwrap();
        fs::create_dir_all(root.join("private")).unwrap();
        fs::write(root.join("file"), "file").unwrap();
        fs::write(root.join("app/main"), "main").unwrap();
        fs::write(root.join("app/sub/lib"), "lib").unwrap();
        fs::write(root.join("private/key"), "key").unwrap();
        fs::write(root.join("secret.env"), "env").unwrap();
        // Links a hostile repository can contain.
        symlink(&sandbox.outside, root.join("absolute")).unwrap();
        symlink(sandbox.outside.join("secret"), root.join("absolute-file")).unwrap();
        symlink("../outside", root.join("sibling")).unwrap();
        symlink("../../../../../../..", root.join("climb")).unwrap();
        symlink(&sandbox.outside, root.join("app/escape")).unwrap();
        symlink("../../outside/secret", root.join("app/sub/escape-file")).unwrap();
        // Links to ignored files.
        symlink("secret.env", root.join("alias")).unwrap();
        symlink("private", root.join("private-alias")).unwrap();
        symlink("private/key", root.join("key-alias")).unwrap();
        Self {
            sandbox,
            store,
            ignore: Ignore::parse(rules).unwrap(),
        }
    }

    fn files(&self) -> ContextFiles<'_> {
        ContextFiles {
            root: &self.sandbox.root,
            ignore: &self.ignore,
            source_catalog: None,
            store: &self.store,
        }
    }

    fn expand(&self, source: &str) -> Result<Vec<PathBuf>> {
        let matches = self.files().expand(source)?;
        for (original, resolved) in &matches {
            assert!(original.starts_with(&self.sandbox.root), "{source}");
            assert!(resolved.starts_with(&self.sandbox.root), "{source}");
        }
        Ok(matches
            .into_iter()
            .map(|(_, resolved)| {
                resolved
                    .strip_prefix(&self.sandbox.root)
                    .unwrap()
                    .to_owned()
            })
            .collect())
    }

    fn collect(&self, sources: &[&str], dest: &str) -> Result<BTreeMap<PathBuf, Item>> {
        let image = Image::empty(&crate::platform::Platform::host().unwrap());
        let spec = Copy {
            sources: sources.iter().map(|s| s.to_string()).collect(),
            dest: dest.into(),
            ..Default::default()
        };
        let items = self
            .files()
            .collect(&image, &mut Catalog::default(), &spec)?;
        // Whatever was selected, file contents only come from the context.
        for item in items.values() {
            if let Source::File(path) = &item.source {
                assert!(path.starts_with(&self.sandbox.root), "{}", path.display());
            }
        }
        self.sandbox.check();
        Ok(items)
    }
}

fn names(items: &BTreeMap<PathBuf, Item>) -> Vec<String> {
    items.keys().map(|p| p.display().to_string()).collect()
}

#[test]
fn sources_cannot_climb_out_of_the_context() {
    let context = Context::new("");
    for source in [
        "../outside/secret",
        "app/../../outside/secret",
        "..",
        "app/..",
    ] {
        let error = context.expand(source).unwrap_err();
        assert!(
            error.to_string().contains("invalid path"),
            "{source}: {error}"
        );
    }
    assert_eq!(context.expand("/file").unwrap(), [PathBuf::from("file")]);
    assert_eq!(
        context.expand("./app/./main").unwrap(),
        [PathBuf::from("app/main")]
    );
}

#[test]
fn symlinked_sources_resolve_inside_the_context() {
    let context = Context::new("");
    assert_eq!(
        context.expand("climb/file").unwrap(),
        [PathBuf::from("file")]
    );
    assert_eq!(
        context.expand("climb/climb/app").unwrap(),
        [PathBuf::from("app")]
    );
    // These would read host files if a symlink were followed out of the
    // context. Re-rooted inside it, they do not exist.
    for source in [
        "absolute/secret",
        "absolute",
        "absolute-file",
        "sibling/secret",
        "app/escape/secret",
        "app/sub/escape-file",
    ] {
        let error = context.expand(source).unwrap_err();
        assert!(error.to_string().contains("missing"), "{source}: {error}");
    }
    context.sandbox.check();
}

#[test]
fn symlinks_inside_a_copied_directory_are_copied_as_symlinks() {
    let context = Context::new("");
    let items = context.collect(&["app"], "/dst").unwrap();
    assert!(matches!(
        &items[Path::new("dst/escape")].source,
        Source::Link(target) if target == &context.sandbox.outside
    ));
    assert!(matches!(
        &items[Path::new("dst/sub/escape-file")].source,
        Source::Link(target) if target == Path::new("../../outside/secret")
    ));
    // Nothing below the link target was walked.
    assert!(
        !items
            .keys()
            .any(|p| p.parent() == Some(Path::new("dst/escape")))
    );
    assert!(matches!(
        &items[Path::new("dst/main")].source,
        Source::File(path) if path == &context.sandbox.root.join("app/main")
    ));
}

#[test]
fn globs_never_descend_through_symlinks() {
    let context = Context::new("");
    for source in [
        "absolute/*",
        "*/secret",
        "app/escape/*",
        "*/*/secret",
        "sibling/*",
    ] {
        let matches = context.expand(source).unwrap();
        assert!(matches.is_empty(), "{source}: {matches:?}");
        assert!(context.collect(&[source], "/dst").is_err(), "{source}");
    }
    assert_eq!(
        context.expand("app/m*").unwrap(),
        [PathBuf::from("app/main")]
    );
    assert_eq!(context.expand("c?imb").unwrap(), [PathBuf::from("")]);
}

#[test]
fn ignored_files_cannot_be_selected_directly() {
    let context = Context::new("secret.env\nprivate/\n");
    for source in [
        "secret.env",
        "/secret.env",
        "private",
        "private/key",
        "./private/key",
    ] {
        let error = context.expand(source).unwrap_err();
        assert!(error.to_string().contains("excluded"), "{source}: {error}");
    }
}

#[test]
fn ignored_files_cannot_be_selected_through_a_symlink() {
    let context = Context::new("secret.env\nprivate/\n");
    for source in ["alias", "private-alias", "key-alias", "private-alias/key"] {
        assert!(context.expand(source).is_err(), "{source}");
        assert!(context.collect(&[source], "/dst").is_err(), "{source}");
    }
    // A glob that matches a symlink to an ignored file fails loudly instead
    // of copying the file or silently dropping the match.
    for glob in ["ali*", "key-*", "priv*"] {
        assert!(context.expand(glob).is_err(), "{glob}");
    }
}

#[test]
fn ignored_files_are_left_out_of_globs_and_directories() {
    let context = Context::new("secret.env\nprivate/\n");
    assert!(context.expand("*.env").unwrap().is_empty());
    assert!(context.expand("privat?").unwrap().is_empty());
    let items = context.collect(&["."], "/").unwrap();
    let names = names(&items);
    for ignored in ["secret.env", "private", "private/key"] {
        assert!(
            !names.iter().any(|n| n == ignored),
            "{ignored} in {names:?}"
        );
    }
    // The symlinks themselves are part of the context, not their targets.
    for link in ["alias", "key-alias", "private-alias"] {
        assert!(
            matches!(items[Path::new(link)].source, Source::Link(_)),
            "{link}"
        );
    }
}

#[test]
fn an_exception_reincludes_one_file_of_an_ignored_directory() {
    let context = Context::new("private/\n!private/key\n*.env\n");
    assert_eq!(
        context.expand("private/key").unwrap(),
        [PathBuf::from("private/key")]
    );
    fs::write(context.sandbox.root.join("private/other"), "other").unwrap();
    let items = context.collect(&["private"], "/dst").unwrap();
    assert_eq!(names(&items), ["dst", "dst/key"]);
}

#[test]
fn copy_excludes_apply_to_every_source() {
    let context = Context::new("");
    let image = Image::empty(&crate::platform::Platform::host().unwrap());
    let spec = Copy {
        sources: vec!["app".into(), "file".into()],
        dest: "/dst/".into(),
        exclude: vec!["sub".into(), "file".into()],
        ..Default::default()
    };
    let items = context
        .files()
        .collect(&image, &mut Catalog::default(), &spec)
        .unwrap();
    let names = names(&items);
    assert!(names.iter().any(|n| n == "dst/main"), "{names:?}");
    for excluded in ["dst/sub", "dst/sub/lib", "dst/file"] {
        assert!(
            !names.iter().any(|n| n == excluded),
            "{excluded} in {names:?}"
        );
    }
}

#[test]
fn ignored_literal_only_reports_plain_ignored_paths() {
    let context = Context::new("secret.env\nprivate/\n");
    let files = context.files();
    assert!(files.ignored_literal("secret.env").unwrap());
    assert!(files.ignored_literal("/private/key").unwrap());
    for raw in [
        "file",
        "app",
        "$SECRET",
        "*.env",
        "https://example.com/x",
        "../x",
    ] {
        assert!(!files.ignored_literal(raw).unwrap(), "{raw}");
    }
}

#[test]
fn dockerignore_is_read_only_from_a_regular_file_in_the_context() {
    let context = Context::new("");
    let root = &context.sandbox.root;
    let dockerfile = root.join("Dockerfile");

    // A symlink out of the context does not read the host file.
    symlink(
        context.sandbox.outside.join("secret"),
        root.join(".dockerignore"),
    )
    .unwrap();
    assert!(Ignore::load(root, &dockerfile).is_err());

    // A symlink to a file in the context works.
    fs::remove_file(root.join(".dockerignore")).unwrap();
    fs::write(root.join("rules"), "file\n").unwrap();
    symlink("rules", root.join(".dockerignore")).unwrap();
    assert!(
        Ignore::load(root, &dockerfile)
            .unwrap()
            .excluded(Path::new("file"))
    );

    // A FIFO fails instead of blocking the build forever.
    fs::remove_file(root.join(".dockerignore")).unwrap();
    nix::unistd::mkfifo(&root.join(".dockerignore"), nix::sys::stat::Mode::S_IRWXU).unwrap();
    assert!(Ignore::load(root, &dockerfile).is_err());

    // The Dockerfile-specific file takes precedence.
    fs::remove_file(root.join(".dockerignore")).unwrap();
    fs::write(root.join("Dockerfile.dockerignore"), "app\n").unwrap();
    let ignore = Ignore::load(root, &dockerfile).unwrap();
    assert!(ignore.excluded(Path::new("app")));
    context.sandbox.check();
}
