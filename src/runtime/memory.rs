//! Size a private tmpfs without reserving any memory up front.
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

const MIB: u64 = 1024 * 1024;

fn field(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        if words.next()? != key {
            return None;
        }
        words.next()?.parse().ok()
    })
}

fn cgroup_available(dir: &Path) -> Option<u64> {
    // A parent may set a tighter bound than this scope. Respect memory.high
    // too, since exceeding it can cause severe reclaim stalls.
    let ceiling = ["memory.high", "memory.max"]
        .iter()
        .filter_map(|file| {
            fs::read_to_string(dir.join(file))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()
        })
        .min()?;
    let current = fs::read_to_string(dir.join("memory.current"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    // Inactive file-backed pages can normally be reclaimed. Never count
    // anonymous memory or shmem as reclaimable page cache.
    let inactive = fs::read_to_string(dir.join("memory.stat"))
        .ok()
        .and_then(|s| field(&s, "inactive_file"))
        .unwrap_or(0);
    Some(ceiling.saturating_sub(current.map_or(0, |v| v.saturating_sub(inactive))))
}

fn available(meminfo: &str, cgroups: &str, root: &Path) -> Option<u64> {
    let host = field(meminfo, "MemAvailable:")
        .or_else(|| field(meminfo, "MemFree:"))
        .map(|n| n.saturating_mul(1024));
    let relative = cgroups
        .lines()
        .find_map(|l| l.strip_prefix("0::/"))
        .and_then(|s| crate::rootfs::clean(Path::new(s)).ok())
        .unwrap_or_default();
    relative
        .ancestors()
        .filter_map(|p| cgroup_available(&root.join(p)))
        .chain(host)
        .min()
}

pub(super) fn budget_mib() -> Result<u64> {
    if std::env::var("FLASHBAKE_SNAPSHOTTER").as_deref() == Ok("disk") {
        return Ok(0);
    }
    if let Some(value) = std::env::var_os("FLASHBAKE_TMPFS_MIB") {
        let mib = value
            .to_string_lossy()
            .parse::<u64>()
            .context("FLASHBAKE_TMPFS_MIB must be a non-negative integer")?;
        ensure!(mib <= u64::MAX / MIB, "FLASHBAKE_TMPFS_MIB is too large");
        return Ok(mib);
    }
    let bytes = available(
        &fs::read_to_string("/proc/meminfo").unwrap_or_default(),
        &fs::read_to_string("/proc/self/cgroup").unwrap_or_default(),
        Path::new("/sys/fs/cgroup"),
    );
    // Leave room for the processes in RUN and other concurrent builds.
    Ok(bytes.unwrap_or(0) / (2 * MIB))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn memory_follows_the_tightest_ancestor_and_available_pages() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let child = root.join("runner");
        fs::create_dir(&child).unwrap();
        let cgroup = "0::/runner/step";
        let info = "MemTotal: 10485760 kB\nMemAvailable: 8192000 kB";
        let free = || available(info, cgroup, root).unwrap() / MIB;
        assert_eq!(free(), 8000);
        fs::write(root.join("memory.max"), (4096 * MIB).to_string()).unwrap();
        fs::write(root.join("memory.current"), (1024 * MIB).to_string()).unwrap();
        fs::write(
            root.join("memory.stat"),
            format!("inactive_file {}\nshmem 12345", 512 * MIB),
        )
        .unwrap();
        fs::write(child.join("memory.max"), "max\n").unwrap();
        assert_eq!(free(), 3584);
        fs::write(child.join("memory.high"), (512 * MIB).to_string()).unwrap();
        fs::write(child.join("memory.current"), (256 * MIB).to_string()).unwrap();
        assert_eq!(free(), 256);
        fs::write(child.join("memory.current"), (600 * MIB).to_string()).unwrap();
        assert_eq!(free(), 0);
    }
}
