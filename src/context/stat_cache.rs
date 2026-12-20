//! Optional, local memoization for trusted filesystems with reliable nanosecond
//! timestamps. Step identity still uses exactly the same content digests.
use super::{ContextFiles, CopyInput, Item};
use crate::store::{atomic, hex_digest, key};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs, os::unix::fs::MetadataExt, path::PathBuf};

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub(super) struct Stamp(u64, u64, u64, i64, i64, i64, i64);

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
