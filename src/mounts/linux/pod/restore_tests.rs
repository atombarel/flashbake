//! Undoing pod mount substitutions. `attach` works on the real `/`, so
//! these tests build the recorded state by hand in a temporary directory.
use super::*;
use crate::testing::Sandbox;

fn entry(target: &Path, backup: Option<&Path>, cache: Option<&Path>) -> Entry {
    Entry {
        target: target.to_owned(),
        backup: backup.map(Path::to_owned),
        cache: cache.map(Path::to_owned),
    }
}

fn mounts(entries: Vec<Entry>, parents: Vec<PathBuf>) -> Mounts {
    Mounts {
        state: Attached::default(),
        entries,
        parents,
        work: None,
    }
}

fn base() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    (tmp, base)
}

#[test]
fn attach_without_mounts_changes_nothing() {
    let (_tmp, base) = base();
    let store = Store::locked_in(&base.join("store"), false).unwrap();
    let run: Run = serde_json::from_value(serde_json::json!({
        "argv":["true"],"script":null,"env":{},"cwd":"/","user":"","network":"default",
        "gzip_level":null,"mounts":[],"inputs":{"secrets":{},"ssh":{}},"log_vertex":null,
        "resources":{"hosts":"","shm":0,"limits":[],"cgroups":{},"no_new_privileges":false,
            "insecure":false,"seccomp":null,"devices":[]}
    }))
    .unwrap();
    let mut m = Mounts::default();
    let mut cmd = Command::new("true");
    m.attach(&store, &run, &[], &mut cmd).unwrap();
    assert!(m.work.is_none() && m.entries.is_empty());
    assert_eq!(cmd.get_envs().count(), 0);
}

#[test]
fn restore_returns_caches_and_puts_backups_back() {
    let (_tmp, base) = base();
    let (dst, cache, backup) = (base.join("dst"), base.join("cache"), base.join("backup"));
    fs::create_dir(&dst).unwrap();
    fs::write(dst.join("written"), "by the run").unwrap();
    fs::create_dir(&backup).unwrap();
    fs::write(backup.join("original"), "image").unwrap();
    let mut m = mounts(vec![entry(&dst, Some(&backup), Some(&cache))], vec![]);
    assert_eq!(
        m.restore().unwrap(),
        [dst.strip_prefix("/").unwrap().to_owned()]
    );
    assert_eq!(fs::read(cache.join("written")).unwrap(), b"by the run");
    assert_eq!(fs::read(dst.join("original")).unwrap(), b"image");
    assert!(!backup.exists());
    assert!(m.entries.is_empty());
}

#[test]
fn restore_removes_substitutes_and_reports_only_restored_paths() {
    let (_tmp, base) = base();
    let secret = base.join("secret");
    fs::write(&secret, "token").unwrap();
    let tmpfs = base.join("tmpfs");
    fs::create_dir_all(tmpfs.join("deep/tree")).unwrap();
    let backup = base.join("backup");
    fs::write(&backup, "original").unwrap();
    let mut m = mounts(
        vec![
            entry(&secret, None, None),
            entry(&tmpfs, Some(&backup), None),
        ],
        vec![],
    );
    assert_eq!(
        m.restore().unwrap(),
        [tmpfs.strip_prefix("/").unwrap().to_owned()]
    );
    assert!(!secret.exists());
    assert_eq!(fs::read(&tmpfs).unwrap(), b"original");
}

#[test]
fn restore_tolerates_a_substitute_the_run_already_removed() {
    let (_tmp, base) = base();
    let mut m = mounts(vec![entry(&base.join("gone"), None, None)], vec![]);
    assert!(m.restore().unwrap().is_empty());
}

#[test]
fn restore_removes_only_empty_created_parents_innermost_first() {
    let (_tmp, base) = base();
    let (a, ab, abc) = (base.join("a"), base.join("a/b"), base.join("a/b/c"));
    fs::create_dir_all(&abc).unwrap();
    let kept = base.join("kept");
    fs::create_dir_all(kept.join("x")).unwrap();
    fs::write(kept.join("x/file"), "").unwrap();
    let mut m = mounts(
        vec![],
        vec![
            kept.clone(),
            kept.join("x"),
            a.clone(),
            ab,
            abc,
            base.join("never-created"),
        ],
    );
    m.restore().unwrap();
    assert!(!a.exists());
    assert!(kept.join("x/file").exists());
    assert!(m.parents.is_empty());
}

#[test]
fn restore_refuses_a_parent_the_run_replaced_with_a_symlink() {
    let sandbox = Sandbox::new();
    let parent = sandbox.root.join("parent");
    // The run replaced the mount's parent directory with a link to the host.
    symlink(&sandbox.outside, &parent).unwrap();
    let target = parent.join("secret");
    let mut m = mounts(vec![entry(&target, None, None)], vec![]);
    let e = m.restore().unwrap_err();
    assert!(
        format!("{e:#}").contains("layer traverses symlink"),
        "{e:#}"
    );
    drop(m);
    sandbox.check();
}

#[test]
fn restore_never_moves_a_cache_through_a_replaced_parent() {
    let sandbox = Sandbox::new();
    let cache = sandbox.scratch("cache");
    fs::remove_dir(&cache).unwrap();
    let parent = sandbox.root.join("parent");
    symlink(&sandbox.outside, &parent).unwrap();
    let mut m = mounts(vec![entry(&parent.join("dir"), None, Some(&cache))], vec![]);
    assert!(m.restore().is_err());
    assert!(!cache.exists());
    drop(m);
    sandbox.check();
}

#[test]
fn dropping_restores_what_is_left() {
    let (_tmp, base) = base();
    let dst = base.join("dst");
    fs::write(&dst, "substitute").unwrap();
    let backup = base.join("backup");
    fs::write(&backup, "original").unwrap();
    drop(mounts(vec![entry(&dst, Some(&backup), None)], vec![]));
    assert_eq!(fs::read(&dst).unwrap(), b"original");
}
