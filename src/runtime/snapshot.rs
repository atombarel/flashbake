use crate::context::{Hardlinks, Item};
use anyhow::{Result, ensure};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::{self, Metadata},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
};
// A file may be rewritten with identical length and mtime. Compare its
// inode and ctime as well. A directory's timestamps also change whenever
// children are added or removed, which should not change its OCI mode.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    mode: u32,
    ids: (u32, u32),
    times: Option<(u64, i64, i64, i64, i64)>,
}

impl Stamp {
    fn new(m: &Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            mode: m.mode(),
            ids: (m.uid(), m.gid()),
            times: (!m.is_dir()).then(|| {
                (
                    m.len(),
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime(),
                    m.ctime_nsec(),
                )
            }),
        }
    }
}

// Directories are listed and stat-ed in parallel, but visited in the order
// of the original sequential walk. That order fixes tar ordering and which
// path of a hardlinked inode is stored as the file. A skipped directory is
// never listed, so exact lookups also prune all descendants of mounts, even
// on pods with many projected volumes.
fn walk(
    root: &Path,
    excluded: &[PathBuf],
    mut visit: impl FnMut(&Path, &Path, Metadata) -> Result<()>,
) -> Result<()> {
    let protected: HashSet<_> = excluded.iter().map(PathBuf::as_path).collect();
    crate::parallel::walk(
        root,
        crate::parallel::cores(),
        |rel| protected.contains(rel),
        |path, rel, meta| {
            if meta.file_type().is_socket() {
                return Ok(());
            }
            visit(path, rel, meta)
        },
    )
}

#[derive(Default)]
#[cfg_attr(test, derive(PartialEq))]
pub(crate) struct Snapshot {
    paths: HashMap<PathBuf, Stamp>,
}
impl Snapshot {
    #[cfg(test)]
    pub(crate) fn paths(&self) -> Vec<&Path> {
        let mut paths: Vec<_> = self.paths.keys().map(PathBuf::as_path).collect();
        paths.sort_unstable();
        paths
    }
    pub(crate) fn record(&mut self, path: &Path, meta: &Metadata) {
        self.paths.insert(path.to_owned(), Stamp::new(meta));
    }
    pub(crate) fn restored(&mut self, path: &Path) -> Result<()> {
        self.restored_at(Path::new("/"), path)
    }
    pub(crate) fn restored_at(&mut self, root: &Path, path: &Path) -> Result<()> {
        // Moving an existing mount target back changes its ctime.
        self.paths.insert(
            path.to_owned(),
            Stamp::new(&fs::symlink_metadata(root.join(path))?),
        );
        Ok(())
    }
    pub(crate) fn baseline(root: &Path, excluded: &[PathBuf]) -> Result<Self> {
        let mut state = Self::default();
        walk(root, excluded, |_, rel, meta| {
            state.paths.insert(rel.to_owned(), Stamp::new(&meta));
            Ok(())
        })?;
        Ok(state)
    }

    pub(crate) fn pod_changes(
        mut self,
        root: &Path,
        excluded: &[PathBuf],
    ) -> Result<(Vec<Item>, Self)> {
        let mut next = Self {
            paths: HashMap::with_capacity(self.paths.len()),
        };
        let mut items = Vec::new();
        let mut links = Hardlinks::new();
        walk(root, excluded, |path, rel, meta| {
            let stamp = Stamp::new(&meta);

            let old = self.paths.remove_entry(rel);
            if old.as_ref().is_some_and(|(_, previous)| *previous == stamp) {
                next.paths.insert(old.unwrap().0, stamp);
                return Ok(());
            }
            ensure!(
                !rel.file_name()
                    .unwrap()
                    .as_encoded_bytes()
                    .starts_with(b".wh."),
                "reserved OCI whiteout name {}",
                rel.display()
            );
            next.paths.insert(rel.to_owned(), stamp);
            if let Some((_, old)) = old
                && old.times.is_none()
                && !meta.is_dir()
            {
                self.paths.insert(rel.to_owned(), old);
            }
            let mut item = Item::with_metadata(path, rel.to_path_buf(), None, None, &meta)?;
            item.deduplicate(&mut links);
            items.push(item);
            Ok(())
        })?;
        let mut deleted = Vec::new();
        let mut removed: Vec<_> = self.paths.keys().collect();
        removed.sort_unstable();
        for path in removed {
            if path.parent().is_some_and(|p| self.paths.contains_key(p)) {
                continue;
            }
            let mut name = OsString::from(".wh.");
            name.push(path.file_name().unwrap());
            deleted.push(Item::whiteout(path.with_file_name(name)));
        }
        deleted.extend(items);
        Ok((deleted, next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{fs::symlink, net::UnixListener};

    // The walk before listing became parallel. Its order is part of the
    // layer format: it fixes tar order and the stored path of hardlinks.
    fn sequential(root: &Path, excluded: &[PathBuf]) -> Vec<PathBuf> {
        let protected: HashSet<_> = excluded.iter().map(PathBuf::as_path).collect();
        let mut order = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            let mut entries = fs::read_dir(dir)
                .unwrap()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap();
            entries.sort_by_cached_key(|e| e.file_name());
            for entry in entries {
                let path = entry.path();
                let rel = path.strip_prefix(root).unwrap().to_owned();
                let meta = entry.metadata().unwrap();
                if protected.contains(rel.as_path()) || meta.file_type().is_socket() {
                    continue;
                }
                if meta.is_dir() {
                    pending.push(path);
                }
                order.push(rel);
            }
        }
        order
    }

    fn tree() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for dir in [
            "usr/lib/x",
            "usr/share/doc",
            "etc/apt",
            "job/src",
            "run/secrets",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for i in 0..1500 {
            fs::write(root.join(format!("usr/lib/x/f{i}")), "").unwrap();
        }
        fs::write(root.join("etc/apt/sources"), "a").unwrap();
        fs::write(root.join("run/secrets/token"), "t").unwrap();
        symlink("../usr", root.join("etc/usr")).unwrap();
        let _socket = UnixListener::bind(root.join("run/control.sock")).unwrap();
        temp
    }

    #[test]
    fn parallel_walk_keeps_the_sequential_order() {
        let temp = tree();
        let excluded = [PathBuf::from("job"), PathBuf::from("run/secrets")];
        let mut order = Vec::new();
        walk(temp.path(), &excluded, |_, rel, _| {
            order.push(rel.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(order, sequential(temp.path(), &excluded));
        assert!(order.contains(&PathBuf::from("run")));
        assert!(
            !order
                .iter()
                .any(|p| p.starts_with("job") || p.starts_with("run/secrets"))
        );
        assert!(!order.contains(&PathBuf::from("run/control.sock")));
    }

    #[test]
    fn pod_changes_are_deterministic_and_pick_the_first_visited_hardlink() {
        let temp = tree();
        let root = temp.path();
        let excluded = [PathBuf::from("job")];
        let before = Snapshot::baseline(root, &excluded).unwrap();
        fs::remove_dir_all(root.join("usr/share")).unwrap();
        fs::remove_file(root.join("usr/lib/x/f7")).unwrap();
        fs::write(root.join("etc/apt/sources"), "changed").unwrap();
        fs::create_dir(root.join("opt")).unwrap();
        fs::write(root.join("opt/tool"), "tool").unwrap();
        fs::hard_link(root.join("opt/tool"), root.join("etc/tool")).unwrap();
        fs::write(root.join("job/src/ignored"), "").unwrap();
        let (items, after) = before.pod_changes(root, &excluded).unwrap();
        let items: Vec<serde_json::Value> = items
            .iter()
            .map(|i| serde_json::to_value(i).unwrap())
            .collect();
        let paths: Vec<&str> = items.iter().map(|i| i["path"].as_str().unwrap()).collect();
        // Whiteouts first and sorted, collapsed to the deleted subtree.
        // Then changes in walk order. The directories that lost or gained
        // children are unchanged, because a directory stamp has no times.
        assert_eq!(
            paths,
            [
                "usr/lib/x/.wh.f7",
                "usr/.wh.share",
                "opt",
                "opt/tool",
                "etc/tool",
                "etc/apt/sources"
            ]
        );
        // Exactly the reference walk order, which visits /opt before /etc:
        // subdirectories are popped last name first.
        let order = sequential(root, &excluded);
        let changed = order
            .iter()
            .filter(|p| paths[2..].contains(&p.to_str().unwrap()))
            .map(|p| p.to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(changed, paths[2..]);
        // The first visited path stores the data. Later links refer to it.
        assert!(items[3]["source"].get("File").is_some(), "{}", items[3]);
        assert_eq!(items[4]["source"]["Hardlink"], "opt/tool");
        // A second scan without changes reports nothing.
        let (again, _) = after.pod_changes(root, &excluded).unwrap();
        assert!(again.is_empty());
    }
}
