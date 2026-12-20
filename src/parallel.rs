//! Bounded, scoped parallel work. The caller participates in the pool.
use anyhow::{Result, anyhow};
use std::sync::Mutex;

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
