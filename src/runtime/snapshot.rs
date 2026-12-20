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

fn walk(
    root: &Path,
    excluded: &[PathBuf],
    mut visit: impl FnMut(&Path, &Path, Metadata) -> Result<()>,
) -> Result<()> {
    let mut pending = vec![root.to_path_buf()];
    // A skipped directory is never enqueued, so exact lookups also prune
    // all descendants of mounts, even on pods with many projected volumes.
    let protected: HashSet<_> = excluded.iter().map(PathBuf::as_path).collect();
    let threads = crate::parallel::cores().min(4);
    while let Some(dir) = pending.pop() {
        let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_cached_key(|e| e.file_name());
        // Preserve tar ordering and hardlink selection while parallelizing
        // stat on wide directories. Small directories stay on the caller.
        let mut batch = entries
            .into_iter()
            .filter(|e| !protected.contains(e.path().strip_prefix(root).unwrap()))
            .map(|e| (e, None))
            .collect::<Vec<_>>();
        crate::parallel::try_for_each(batch.chunks_mut(1024), threads, |chunk| {
            for (entry, meta) in chunk {
                *meta = Some(entry.metadata()?);
            }
            Ok(())
        })?;
        for (entry, meta) in batch {
            let path = entry.path();
            let rel = path.strip_prefix(root)?;
            let meta = meta.unwrap();
            if !meta.file_type().is_socket() {
                let directory = meta.is_dir();
                visit(&path, rel, meta)?;
                if directory {
                    pending.push(path);
                }
            }
        }
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Snapshot {
    paths: HashMap<PathBuf, Stamp>,
}
impl Snapshot {
    pub(crate) fn record(&mut self, path: &Path, meta: &Metadata) {
        self.paths.insert(path.to_owned(), Stamp::new(meta));
    }
    pub(crate) fn restored(&mut self, path: &Path) -> Result<()> {
        // Moving an existing mount target back changes its ctime.
        self.paths.insert(
            path.to_owned(),
            Stamp::new(&fs::symlink_metadata(Path::new("/").join(path))?),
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
