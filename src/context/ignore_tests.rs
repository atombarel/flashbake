//! `.dockerignore` semantics, checked against Docker's documented behavior
//! (moby/patternmatcher and BuildKit). A rule that matches less than Docker
//! sends files to the build that the user meant to keep out: secrets, `.git`,
//! local credentials.
use super::*;

#[track_caller]
fn check(rules: &str, excluded: &[&str], included: &[&str]) {
    let ignore = Ignore::parse(rules).unwrap();
    for path in excluded {
        assert!(
            ignore.excluded(Path::new(path)),
            "{rules:?} must exclude {path:?}"
        );
    }
    for path in included {
        assert!(
            !ignore.excluded(Path::new(path)),
            "{rules:?} must include {path:?}"
        );
    }
}

#[test]
fn docker_documentation_example() {
    check(
        "# comment\n*/temp*\n*/*/temp*\ntemp?\n",
        &[
            "somedir/temporary.txt",
            "somedir/temp",
            "somedir/temp/inside",
            "somedir/subdir/temporary.txt",
            "tempa",
            "tempb",
        ],
        &["temp", "temporary.txt", "tempab", "a/b/c/temp", "# comment"],
    );
}

#[test]
fn a_matching_directory_excludes_everything_below_it() {
    check(
        ".git\nnode_modules/\n",
        &[
            ".git",
            ".git/config",
            ".git/objects/ab/cdef",
            "node_modules/x/y",
        ],
        &[".github/workflows/ci.yml", "src/.git", "a/node_modules/x"],
    );
}

#[test]
fn double_star_matches_any_number_of_directories() {
    check(
        "**/*.pem\na/**/b\n**.key\n",
        &[
            "server.pem",
            "deep/in/the/tree/server.pem",
            "a/b",
            "a/x/b",
            "a/x/y/b/c",
            "id.key",
            "home/user/id.key",
        ],
        &["server.pem.txt", "ab", "a/bx", "keys"],
    );
    check("**\n", &["anything", "a/b/c", ".hidden"], &[]);
}

#[test]
fn single_wildcards_never_cross_a_separator() {
    check(
        "*.env\na?b\n[abc].txt\n[^x]y\n",
        &[".env", "prod.env", "a-b", "a.txt", "zy"],
        &["config/prod.env", "a/b", "d.txt", "xy", "a/.txt"],
    );
}

#[test]
fn later_rules_win_and_exceptions_can_be_overridden() {
    check(
        "*.md\n!README*.md\nREADME-secret.md\n",
        &["CHANGELOG.md", "README-secret.md"],
        &["README.md", "README-public.md", "docs/guide.md"],
    );
    check(
        "*.md\nREADME-secret.md\n!README*.md\n",
        &["CHANGELOG.md"],
        &["README-secret.md", "README.md"],
    );
}

#[test]
fn exceptions_reinclude_a_directory_or_a_child_of_an_excluded_one() {
    check(
        "*\n!src\n!Dockerfile\n",
        &["README", "target", "target/debug/app", ".env"],
        &["src", "src/main.rs", "src/a/b.rs", "Dockerfile"],
    );
    check(
        "vendor\n!vendor/keep\nvendor/keep/secret\n",
        &[
            "vendor",
            "vendor/other",
            "vendor/keep/secret",
            "vendor/keep/secret/x",
        ],
        &["vendor/keep", "vendor/keep/file"],
    );
}

#[test]
fn rules_are_cleaned_like_go_filepath_clean() {
    check(
        "/logs/\n./build\ndist/../out\nsub//dir\n/../root-secret\n../outside\n",
        &[
            "logs",
            "logs/today",
            "build/a",
            "out",
            "sub/dir",
            // filepath.Clean("/../x") is "/x": `..` cannot climb above `/`.
            "root-secret",
        ],
        // A relative rule that still starts with `..` matches nothing.
        &["app/logs", "dist", "outside", "x/outside"],
    );
    check("/../../../a/../b\n", &["b", "b/c"], &["a"]);
}

#[test]
fn comments_whitespace_and_byte_order_mark() {
    check(
        "\u{feff}first\n#comment\n  # not a comment\n  spaced  \n!  spaced\n\t\n",
        &["first", "# not a comment"],
        &["#comment", "spaced", "  spaced  "],
    );
    // CRLF line endings, as written on Windows.
    check(
        "secret\r\n!secret/public\r\n",
        &["secret/x"],
        &["secret/public"],
    );
}

#[test]
fn escapes_match_literal_characters() {
    check(
        "\\!important\nfile\\*\nq\\?\n",
        &["!important", "file*", "q?"],
        &["important", "fileX", "qa"],
    );
}

#[test]
fn invalid_rules_are_errors() {
    for rules in ["!\n", "! \n", "[unclosed\n", "trailing\\\n", "[a\\\n"] {
        assert!(Ignore::parse(rules).is_err(), "{rules:?}");
    }
    // Empty files and comment-only files ignore nothing.
    for rules in ["", "\n\n", "# only a comment\n", ".\n", "/\n", "./\n"] {
        let ignore = Ignore::parse(rules).unwrap();
        assert!(!ignore.excluded(Path::new("Dockerfile")), "{rules:?}");
    }
}

#[test]
fn only_rules_without_exceptions_prune_a_directory() {
    // Pruning skips the walk below a directory. It is sound only if no
    // exception can re-include a descendant.
    let ignore = Ignore::parse("secrets/\n").unwrap();
    assert!(ignore.can_prune(Path::new("secrets")));
    assert!(!ignore.can_prune(Path::new("src")));
    let ignore = Ignore::parse("secrets/\n!secrets/public\n").unwrap();
    assert!(ignore.excluded(Path::new("secrets")));
    assert!(!ignore.can_prune(Path::new("secrets")));
}

#[test]
fn non_utf8_paths_are_matched_by_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let path = |bytes: &[u8]| Path::new(std::ffi::OsStr::from_bytes(bytes)).to_owned();
    let ignore = Ignore::parse("*.bin\n**/*.key\nx?y\ncaf\u{e9}\n").unwrap();
    for name in [
        &b"\xff\xfe.bin"[..],
        b"deep/\xff/id.key",
        b"\xc3(/id.key",
        b"x\xffy",
        b"x\xc3\xa9y",
        "café".as_bytes(),
    ] {
        assert!(ignore.excluded(&path(name)), "{name:?}");
    }
    for name in [&b"x\xff\xffy"[..], b"x/y", b"caf\xff", b"sub/\xff.bin"] {
        assert!(!ignore.excluded(&path(name)), "{name:?}");
    }
}
