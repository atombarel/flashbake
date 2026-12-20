//! Optional, local memoization for trusted filesystems with reliable nanosecond
//! timestamps. Step identity still uses exactly the same content digests.
use super::{ContextFiles, CopyInput, Item};
use crate::store::{atomic, hex_digest, key};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub(crate) struct Stamp(u64, u64, u64, i64, i64, i64, i64);

impl Stamp {
    pub fn of(m: &fs::Metadata) -> Self {
        Self(
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    }
}

pub(super) struct StatCache {
    path: PathBuf,
    values: HashMap<Stamp, String>,
}

impl StatCache {
    pub fn open(files: &ContextFiles<'_>, sources: &[String]) -> Option<Self> {
        if files.root.starts_with(&files.store.root)
            || std::env::var("FLASHBAKE_STAT_CACHE").as_deref() != Ok("1")
        {
            return None;
        }
        let path = files
            .store
            .root
            .join("context")
            .join(key(("stat-v1", files.root, sources)).ok()?);
        let values = fs::read(&path)
            .ok()
            .and_then(|b| rmp_serde::from_slice(&b).ok())
            .unwrap_or_default();
        Some(Self { path, values })
    }

    pub fn lookup(&self, item: &Item) -> Option<String> {
        let digest = self.values.get(item.stamp.as_deref()?)?;
        hex_digest(digest).ok()?;
        Some(digest.clone())
    }

    pub fn save(&self, items: &[Item], inputs: &[CopyInput]) -> Result<()> {
        let values: HashMap<_, _> = items
            .iter()
            .zip(inputs)
            .filter_map(|(item, input)| Some((item.stamp.as_deref()?, &input.digest)))
            .collect();
        fs::create_dir_all(self.path.parent().unwrap())?;
        atomic(&self.path, &rmp_serde::to_vec(&values)?)
    }
}

/// Digests of context files already hashed by this process, shared by all
/// COPY instructions of a build. `COPY node_modules` followed by `COPY . .`
/// reads each dependency once. Nothing is persisted, so no flag is needed.
///
/// A file changed within the same timestamp tick as its last change keeps
/// its stamp on coarse filesystems. As in Git's "racy" index rule, only
/// remember files whose last change is safely older than the hash itself.
#[derive(Default)]
pub struct Memo(Mutex<HashMap<Stamp, String>>);

const RACY_SECONDS: i64 = 2;

impl Memo {
    pub(super) fn lookup(&self, item: &Item) -> Option<String> {
        self.0.lock().unwrap().get(item.stamp.as_deref()?).cloned()
    }

    pub(super) fn remember(&self, stamp: &Stamp, digest: &str) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        if stamp.5.saturating_add(RACY_SECONDS) < now && hex_digest(digest).is_ok() {
            self.0
                .lock()
                .unwrap()
                .insert(stamp.clone(), digest.to_owned());
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recently_changed_files_are_not_remembered() {
        let memo = Memo::default();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let digest = format!("sha256:{}", "0".repeat(64));
        memo.remember(&Stamp(1, 1, 1, now, 0, now, 0), &digest);
        memo.remember(&Stamp(1, 2, 1, now, 0, now - 1, 0), &digest);
        assert_eq!(memo.len(), 0);
        memo.remember(&Stamp(1, 3, 1, now - 60, 0, now - 60, 0), &digest);
        memo.remember(&Stamp(1, 4, 1, now - 60, 0, now - 60, 0), "invalid");
        assert_eq!(memo.len(), 1);
    }
}
