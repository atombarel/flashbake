use crate::context::{Hardlinks, Item};
use anyhow::{Context, Result, ensure};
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
    // Files only: directory link counts follow their subdirectories.
    nlink: u64,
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
            nlink: if m.is_dir() { 0 } else { m.nlink() },
        }
    }

    /// Adding or removing a hard link changes only the link count and ctime
    /// of the inode. BuildKit's differ omits such a file, so a new name for a
    /// lower file becomes a copy in the layer, not a link.
    fn unchanged(&self, new: &Self) -> bool {
        self == new
            || (self.nlink != new.nlink
                && (self.dev, self.ino, self.mode, self.ids)
                    == (new.dev, new.ino, new.mode, new.ids)
                && matches!((self.times, new.times), (Some(a), Some(b)) if (a.0, a.1, a.2) == (b.0, b.1, b.2)))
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

    // Layer importers may create an implicit parent as root:root 0755,
    // shadowing the lower directory. Include non-default ancestors even
    // when only their children changed. Visit each directory once.
    fn retain_parents(
        &self,
        root: &Path,
        rel: &Path,
        seen: &mut HashSet<PathBuf>,
        parents: &mut Vec<Item>,
    ) -> Result<()> {
        for p in rel.ancestors().skip(1) {
            if p.as_os_str().is_empty() || seen.contains(p) {
                break;
            }
            seen.insert(p.to_owned());
            let stamp = self.paths.get(p).context("missing pod parent")?;
            if stamp.ids != (0, 0) || stamp.mode & 0o7777 != 0o755 {
                parents.push(Item::from_disk(&root.join(p), p.to_owned(), None, None)?);
            }
        }
        Ok(())
    }

    /// Give every name of a hard link group its own inode, so a write
    /// through one name leaves the others unchanged, like an OverlayFS
    /// copy-up. The first name keeps the inode. Copies stop at `budget`
    /// bytes; the groups left linked are returned.
    /// Regular files that share an inode under several names. OverlayFS
    /// copies up only the name a RUN writes, but pod mode has one inode, so a
    /// write through one name changes them all.
    pub(crate) fn hardlink_groups(&self) -> Vec<Vec<PathBuf>> {
        let mut groups: HashMap<(u64, u64), Vec<PathBuf>> = HashMap::new();
        for (path, stamp) in &self.paths {
            if stamp.nlink > 1 && stamp.mode & nix::libc::S_IFMT == nix::libc::S_IFREG {
                groups
                    .entry((stamp.dev, stamp.ino))
                    .or_default()
                    .push(path.clone());
            }
        }
        groups.into_values().filter(|g| g.len() > 1).collect()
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
        let mut seen = HashSet::new();
        let mut parents = Vec::new();
        let mut links = Hardlinks::new();
        walk(root, excluded, |path, rel, meta| {
            let stamp = Stamp::new(&meta);

            let old = self.paths.remove_entry(rel);
            if old
                .as_ref()
                .is_some_and(|(_, previous)| previous.unchanged(&stamp))
            {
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
            next.retain_parents(root, rel, &mut seen, &mut parents)?;
            if meta.is_dir() {
                seen.insert(rel.to_owned());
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
            next.retain_parents(root, path, &mut seen, &mut parents)?;
            let mut name = OsString::from(".wh.");
            name.push(path.file_name().unwrap());
            deleted.push(Item::whiteout(path.with_file_name(name)));
        }
        // The ascent collected children before parents.
        deleted.extend(parents.into_iter().rev());
        deleted.extend(items);
        Ok((deleted, next))
    }
}

/// Replace `path` with a copy of its file, keeping owner, mode, times and
/// attributes. chown comes before chmod: it clears setuid bits.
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
    fn pod_preserves_unchanged_private_parents_for_writes_and_whiteouts() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for dir in ["private", "cache"] {
            fs::create_dir(root.join(dir)).unwrap();
            fs::set_permissions(root.join(dir), fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(root.join("cache/old"), "old").unwrap();
        let before = Snapshot::baseline(root, &[]).unwrap();
        fs::remove_file(root.join("cache/old")).unwrap();
        fs::write(root.join("private/a"), "a").unwrap();
        fs::write(root.join("private/b"), "b").unwrap();
        let (items, after) = before.pod_changes(root, &[]).unwrap();
        let entries = serde_json::to_value(items).unwrap();
        for dir in ["private", "cache"] {
            let matching: Vec<_> = entries
                .as_array()
                .unwrap()
                .iter()
                .filter(|v| v["path"] == dir)
                .collect();
            assert_eq!(matching.len(), 1);
            assert_eq!(matching[0]["mode"], 0o700);
        }
        assert!(after.pod_changes(root, &[]).unwrap().0.is_empty());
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
            // Non-root workers also emit unchanged parent directories.
            .filter(|i| i["source"] != "Directory" || i["path"] == "opt")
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
