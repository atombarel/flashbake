//! Pruning deletes inside the store. A symlink planted in the store must
//! never make it list or delete files elsewhere. `prune` itself opens the
//! store from FLASHBAKE_CACHE or HOME, so only its helpers are tested here.
use super::*;
use crate::testing::Sandbox;
use std::os::unix::fs::symlink;

#[test]
fn children_of_a_missing_directory_are_empty() {
    let sandbox = Sandbox::new();
    assert!(children(&sandbox.root.join("missing")).unwrap().is_empty());
    fs::write(sandbox.root.join("a"), "a").unwrap();
    fs::create_dir(sandbox.root.join("b")).unwrap();
    let mut found = children(&sandbox.root).unwrap();
    found.sort();
    assert_eq!(found, [sandbox.root.join("a"), sandbox.root.join("b")]);
}

#[test]
fn children_refuses_a_symlinked_cache_directory() {
    let sandbox = Sandbox::new();
    let link = sandbox.root.join("steps");
    symlink(&sandbox.outside, &link).unwrap();
    assert_eq!(
        children(&link).unwrap_err().to_string(),
        format!("invalid cache path {}", link.display())
    );
    // A dangling link reports as missing, never as content to remove.
    let dangling = sandbox.root.join("dangling");
    symlink(sandbox.root.join("nowhere"), &dangling).unwrap();
    assert!(children(&dangling).unwrap().is_empty());
    sandbox.check();
}

#[test]
fn remove_deletes_links_without_following_them() {
    let sandbox = Sandbox::new();
    let dir_link = sandbox.root.join("dir-link");
    let file_link = sandbox.root.join("file-link");
    symlink(sandbox.outside.join("dir"), &dir_link).unwrap();
    symlink(sandbox.outside.join("secret"), &file_link).unwrap();
    remove(&dir_link).unwrap();
    remove(&file_link).unwrap();
    assert!(fs::symlink_metadata(&dir_link).is_err());
    assert!(fs::symlink_metadata(&file_link).is_err());
    sandbox.check();
}

#[test]
fn remove_deletes_files_and_whole_trees() {
    let sandbox = Sandbox::new();
    let tree = sandbox.root.join("snapshot");
    fs::create_dir_all(tree.join("a/b")).unwrap();
    fs::write(tree.join("a/b/f"), "x").unwrap();
    // A link inside a removed tree is unlinked, not followed.
    symlink(&sandbox.outside, tree.join("a/escape")).unwrap();
    let file = sandbox.root.join("blob");
    fs::write(&file, "x").unwrap();
    remove(&tree).unwrap();
    remove(&file).unwrap();
    assert_eq!(fs::read_dir(&sandbox.root).unwrap().count(), 0);
    assert!(remove(&sandbox.root.join("missing")).is_err());
    sandbox.check();
}
