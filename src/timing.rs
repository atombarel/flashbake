//! Optional phase timings. Only stderr is used since stdout can be an archive.
use std::{sync::LazyLock, time::Instant};

static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("FLASHBAKE_TIMINGS").as_deref() == Ok("1"));

pub struct Timer(Option<Instant>, &'static str);

pub fn start(name: &'static str) -> Timer {
    Timer(ENABLED.then(Instant::now), name)
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(start) = self.0 {
            crate::cli::status(format_args!(
                "[flashbake] {:8.3} ms  {}",
                start.elapsed().as_secs_f64() * 1e3,
                self.1
            ));
        }
    }
}
