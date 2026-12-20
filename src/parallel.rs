//! Bounded, scoped parallel work. The caller participates in the pool.
use anyhow::{Result, anyhow};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

pub fn try_for_each<T: Send>(
    jobs: impl ExactSizeIterator<Item = T> + Send,
    limit: usize,
    work: impl Fn(T) -> Result<()> + Sync,
) -> Result<()> {
    let count = jobs.len().min(limit);
    if count <= 1 {
        return jobs.into_iter().try_for_each(work);
    }
    let pending = Mutex::new(Some(jobs));
    let consume = || -> Result<()> {
        loop {
            let Some(job) = pending.lock().unwrap().as_mut().and_then(Iterator::next) else {
                return Ok(());
            };
            work(job).inspect_err(|_| *pending.lock().unwrap() = None)?;
        }
    };
    std::thread::scope(|scope| {
        let mut threads = Vec::with_capacity(count - 1);
        for _ in 1..count {
            threads.push(std::thread::Builder::new().spawn_scoped(scope, consume)?);
        }
        let mut result = consume();
        for thread in threads {
            result = result.and(
                thread
                    .join()
                    .map_err(|_| anyhow!("parallel worker failed"))?,
            );
        }
        result
    })
}

/// Process a directory tree on up to `limit` threads. `work` handles one
/// directory and returns the subdirectories to process next, in any order.
pub fn for_each_dir(
    roots: Vec<PathBuf>,
    limit: usize,
    work: impl Fn(&Path) -> Result<Vec<PathBuf>> + Sync,
) -> Result<()> {
    struct Queue {
        pending: Vec<PathBuf>,
        active: usize,
        failed: bool,
    }
    let queue = Mutex::new(Queue {
        pending: roots,
        active: 0,
        failed: false,
    });
    let ready = Condvar::new();
    let consume = || -> Result<()> {
        loop {
            let dir = {
                let mut q = queue.lock().unwrap();
                loop {
                    if q.failed {
                        return Ok(());
                    }
                    if let Some(dir) = q.pending.pop() {
                        q.active += 1;
                        break dir;
                    }
                    if q.active == 0 {
                        return Ok(());
                    }
                    q = ready.wait(q).unwrap();
                }
            };
            let result = work(&dir);
            let mut q = queue.lock().unwrap();
            q.active -= 1;
            let outcome = match result {
                Ok(children) => {
                    q.pending.extend(children);
                    Ok(())
                }
                Err(e) => {
                    q.failed = true;
                    Err(e)
                }
            };
            ready.notify_all();
            drop(q);
            outcome?;
        }
    };
    if limit <= 1 {
        return consume();
    }
    std::thread::scope(|scope| {
        let mut threads = Vec::with_capacity(limit - 1);
        for _ in 1..limit {
            threads.push(std::thread::Builder::new().spawn_scoped(scope, consume)?);
        }
        let mut result = consume();
        for thread in threads {
            result = result.and(
                thread
                    .join()
                    .map_err(|_| anyhow!("parallel worker failed"))?,
            );
        }
        result
    })
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
type Listing = Vec<(OsString, fs::Metadata)>;

// Sorted, lstat-ed children of one directory. Wide directories split stat
// calls across threads.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn list(
    dir: &Path,
    root: &Path,
    limit: usize,
    skip: &(dyn Fn(&Path) -> bool + Sync),
) -> Result<Listing> {
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_cached_key(fs::DirEntry::file_name);
    let mut batch = entries
        .into_iter()
        .filter(|e| !skip(e.path().strip_prefix(root).unwrap_or(Path::new(""))))
        .map(|e| (e, None))
        .collect::<Vec<_>>();
    let wide = if batch.len() > 2048 { limit } else { 1 };
    try_for_each(batch.chunks_mut(1024), wide, |chunk| {
        for (entry, meta) in chunk {
            *meta = Some(entry.metadata()?);
        }
        Ok(())
    })?;
    Ok(batch
        .into_iter()
        .map(|(e, m)| (e.file_name(), m.unwrap()))
        .collect())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// Walk a tree without following symlinks. Directories are listed and
/// `lstat`ed on up to `limit` threads, while `visit` runs on the caller in
/// exactly the order of a sequential walk: all sorted children of a
/// directory, then subdirectories depth first, last name first. `skip`
/// receives paths relative to `root` and prunes whole subtrees.
pub fn walk(
    root: &Path,
    limit: usize,
    skip: impl Fn(&Path) -> bool + Sync,
    mut visit: impl FnMut(&Path, &Path, fs::Metadata) -> Result<()>,
) -> Result<()> {
    #[derive(Default)]
    struct Shared {
        listed: HashMap<PathBuf, Result<Listing>>,
        done: bool,
    }
    struct Done<'a>(&'a Mutex<Shared>, &'a Condvar);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            if let Ok(mut s) = self.0.lock() {
                s.done = true;
            }
            self.1.notify_all();
        }
    }
    let shared = Mutex::new(Shared::default());
    let ready = Condvar::new();
    let stop = AtomicBool::new(false);
    let skip = &skip as &(dyn Fn(&Path) -> bool + Sync);
    std::thread::scope(|scope| {
        std::thread::Builder::new().spawn_scoped(scope, || {
            let _done = Done(&shared, &ready);
            // Failures are reported to the caller when it reaches that
            // directory, so the walk itself always completes.
            let _ = for_each_dir(vec![root.to_path_buf()], limit, |dir| {
                if stop.load(Ordering::Relaxed) {
                    return Ok(Vec::new());
                }
                let listing = list(dir, root, limit, skip);
                let children = match &listing {
                    Ok(l) => l
                        .iter()
                        .filter(|(_, m)| m.is_dir())
                        .map(|(name, _)| dir.join(name))
                        .collect(),
                    Err(_) => Vec::new(),
                };
                shared
                    .lock()
                    .unwrap()
                    .listed
                    .insert(dir.to_owned(), listing);
                ready.notify_all();
                Ok(children)
            });
        })?;
        let result = (|| -> Result<()> {
            let mut pending = vec![root.to_path_buf()];
            while let Some(dir) = pending.pop() {
                let listing = {
                    let mut s = shared.lock().unwrap();
                    loop {
                        if let Some(l) = s.listed.remove(&dir) {
                            break l;
                        }
                        anyhow::ensure!(!s.done, "incomplete walk of {}", dir.display());
                        s = ready.wait(s).unwrap();
                    }
                }?;
                for (name, meta) in listing {
                    let path = dir.join(name);
                    let directory = meta.is_dir();
                    visit(&path, path.strip_prefix(root)?, meta)?;
                    if directory {
                        pending.push(path);
                    }
                }
            }
            Ok(())
        })();
        stop.store(true, Ordering::Relaxed);
        result
    })
}

/// Remove files, symlinks and whole directory trees, like `remove_file` or
/// `remove_dir_all`, unlinking on up to `limit` threads. Missing paths are
/// ignored. Symlinks are removed, never followed.
pub fn remove_trees(paths: Vec<PathBuf>, limit: usize) -> Result<()> {
    let mut roots = Vec::new();
    for path in paths {
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => roots.push(path),
            Ok(_) => fs::remove_file(&path)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    if roots.is_empty() {
        return Ok(());
    }
    let dirs = Mutex::new(Vec::new());
    for_each_dir(roots, limit, |dir| {
        let mut children = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                children.push(entry.path());
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        dirs.lock().unwrap().push(dir.to_owned());
        Ok(children)
    })?;
    // Children are always deeper than their parent.
    let mut dirs = dirs.into_inner().unwrap();
    dirs.sort_unstable_by_key(|d| std::cmp::Reverse(d.components().count()));
    for dir in dirs {
        fs::remove_dir(dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    // The walk that callers relied on before listing became parallel.
    fn sequential(root: &Path, skip: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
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
                if skip(&rel) {
                    continue;
                }
                if entry.metadata().unwrap().is_dir() {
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
        for a in 0..6 {
            for b in 0..5 {
                let dir = root.join(format!("d{a}/s{b}"));
                fs::create_dir_all(&dir).unwrap();
                for f in 0..(a * b) {
                    fs::write(dir.join(format!("f{f}")), [a as u8]).unwrap();
                }
            }
            fs::write(root.join(format!("top{a}")), "x").unwrap();
        }
        // Wide enough to split stat calls across threads.
        fs::create_dir(root.join("wide")).unwrap();
        for f in 0..2500 {
            fs::write(root.join(format!("wide/{f:05}")), "").unwrap();
        }
        fs::create_dir_all(root.join("mnt/volume/deep")).unwrap();
        fs::write(root.join("mnt/volume/deep/secret"), "").unwrap();
        symlink("d1", root.join("link-to-dir")).unwrap();
        symlink("/", root.join("link-to-root")).unwrap();
        temp
    }

    #[test]
    fn walk_visits_in_sequential_order_without_following_symlinks() {
        let temp = tree();
        let root = temp.path().canonicalize().unwrap();
        let skip = |rel: &Path| rel == Path::new("mnt/volume");
        for threads in [1, 2, 8] {
            let mut order = Vec::new();
            walk(&root, threads, skip, |path, rel, meta| {
                assert_eq!(path, root.join(rel));
                assert_eq!(meta.is_dir(), fs::symlink_metadata(path).unwrap().is_dir());
                order.push(rel.to_owned());
                Ok(())
            })
            .unwrap();
            assert_eq!(order, sequential(&root, skip));
            assert!(order.contains(&PathBuf::from("mnt")));
            assert!(!order.iter().any(|p| p.starts_with("mnt/volume")));
            assert!(
                !order
                    .iter()
                    .any(|p| p.parent() == Some(Path::new("link-to-dir")))
            );
            assert_eq!(
                order.len(),
                6 + 6 * 5
                    + (0..6)
                        .map(|a| (0..5).map(|b| a * b).sum::<usize>())
                        .sum::<usize>()
                    + 6
                    + 1
                    + 2500
                    + 1
                    + 2
            );
        }
    }

    #[test]
    fn walk_stops_on_visit_and_listing_errors() {
        let temp = tree();
        let root = temp.path();
        let mut seen = 0;
        let error = walk(
            root,
            4,
            |_| false,
            |_, _, _| {
                seen += 1;
                anyhow::ensure!(seen < 10, "stop");
                Ok(())
            },
        );
        assert_eq!(error.unwrap_err().to_string(), "stop");
        assert_eq!(seen, 10);
        assert!(walk(&root.join("missing"), 4, |_| false, |_, _, _| Ok(())).is_err());
    }

    #[test]
    fn remove_trees_unlinks_symlinks_and_ignores_missing_paths() {
        let temp = tree();
        let root = temp.path();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("kept"), "").unwrap();
        symlink(outside.path(), root.join("d2/s3/outside")).unwrap();
        remove_trees(
            vec![
                root.join("d2"),
                root.join("wide"),
                root.join("top1"),
                root.join("link-to-root"),
                root.join("missing"),
            ],
            8,
        )
        .unwrap();
        for gone in ["d2", "wide", "top1", "link-to-root"] {
            assert!(fs::symlink_metadata(root.join(gone)).is_err(), "{gone}");
        }
        assert!(root.join("d3/s4/f11").is_file());
        assert!(outside.path().join("kept").is_file());
        assert!(fs::read_link(root.join("link-to-dir")).is_ok());
    }

    #[test]
    fn for_each_dir_reports_the_first_failure() {
        let temp = tree();
        let count = std::sync::atomic::AtomicUsize::new(0);
        let result = for_each_dir(vec![temp.path().to_owned()], 4, |dir| {
            count.fetch_add(1, Ordering::Relaxed);
            anyhow::ensure!(!dir.ends_with("s2"), "failed at {}", dir.display());
            Ok(fs::read_dir(dir)?
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect())
        });
        assert!(result.unwrap_err().to_string().contains("s2"));
        assert!(count.load(Ordering::Relaxed) > 1);
    }
}
