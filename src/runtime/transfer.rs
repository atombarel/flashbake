//! Independent byte streams to the same worker namespace. Commands on the
//! control pipe remain serialized. EOF on all streams ends a transfer batch.
use crate::store::{Descriptor, Store};
use anyhow::{Result, ensure};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

pub(crate) struct Transfer(BufReader<UnixStream>);

#[cfg(all(test, target_os = "linux"))]
mod protocol_tests;

#[cfg(target_os = "linux")]
fn socket_path(dir: &std::fs::File) -> String {
    use std::os::fd::AsRawFd;
    // Keep the address short even when the user's cache path exceeds sun_path.
    format!("/proc/self/fd/{}/extract.sock", dir.as_raw_fd())
}

#[cfg(target_os = "linux")]
impl super::Executor {
    pub fn transfers(&self, store: &Store, count: usize, docker: bool) -> Result<Vec<Transfer>> {
        use std::{fs, os::unix::net::UnixListener};
        let mut session = self.session(store)?;
        let dir = fs::File::open(session.temp.path())?;
        let path = socket_path(&dir);
        let listener = UnixListener::bind(&path)?;
        let transient = docker || self.transient_bases;
        session.send(
            &serde_json::json!({"transfers": count, "docker": docker, "transient": transient}),
        )?;
        session.reply::<()>()?;
        fs::remove_file(path)?;
        listener.set_nonblocking(true)?;
        (0..count)
            .map(|_| Ok(Transfer(BufReader::new(listener.accept()?.0))))
            .collect()
    }
}

// Send at most the declared payload. In particular, untrusted bytes beyond
// the descriptor must never be interpreted as the verification flag.
struct Tee<'a> {
    blob: &'a mut crate::store::BlobWriter,
    stream: &'a mut UnixStream,
    remaining: u64,
}

impl Write for Tee<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() as u64 > self.remaining {
            return Err(io::Error::other("layer exceeds declared size"));
        }
        self.blob.write_all(data)?;
        self.stream.write_all(data)?;
        self.remaining -= data.len() as u64;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.blob.flush()
    }
}

impl Transfer {
    pub fn fetch(
        &mut self,
        store: &Store,
        d: &Descriptor,
        missing: bool,
        download: impl FnOnce(&mut dyn Write) -> Result<()>,
    ) -> Result<()> {
        let stream = self.0.get_mut();
        writeln!(stream, "{}", serde_json::to_string(&(d, missing))?)?;
        if missing {
            let mut blob = store.temp()?;
            download(&mut Tee {
                blob: &mut blob,
                stream,
                remaining: d.size,
            })?;
            store.finish(blob, &d.media_type, Some(d))?;
            stream.write_all(&[1])?;
        }
        self.complete()
    }

    fn complete(&mut self) -> Result<()> {
        let mut line = String::new();
        ensure!(self.0.read_line(&mut line)? > 0, "extraction worker exited");
        if let Some(message) = serde_json::from_str::<Option<String>>(&line)? {
            anyhow::bail!("{message}");
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(super) fn receive(
    store: &Store,
    dir: &std::path::Path,
    count: usize,
    docker: bool,
    memory: Option<&std::path::Path>,
    out: &mut impl Write,
) -> Result<()> {
    ensure!((1..=4).contains(&count), "invalid extraction concurrency");
    let dir = std::fs::File::open(dir)?;
    let pipes = (0..count)
        .map(|_| UnixStream::connect(socket_path(&dir)))
        .collect::<io::Result<Vec<_>>>()?;
    writeln!(out, "null")?;
    out.flush()?;
    crate::parallel::try_for_each(pipes.into_iter(), count, |pipe| {
        let mut input = BufReader::with_capacity(128 * 1024, &pipe);
        let mut line = Vec::new();
        loop {
            line.clear();
            if input.read_until(b'\n', &mut line)? == 0 {
                return Ok(());
            }
            if docker {
                let d: Descriptor = serde_json::from_slice(&line)?;
                super::linux::receive_layer(store, &d, memory, &mut input, &mut &pipe)?;
                continue;
            }
            let (d, stream): (Descriptor, bool) = serde_json::from_slice(&line)?;
            let result = if stream {
                receive_blob(store, &d, memory, &mut input)
            } else {
                super::linux::snapshot(store, &d, memory).map(|_| ())
            };
            let error = result.err().map(|e| format!("{e:#}"));
            writeln!(input.get_mut(), "{}", serde_json::to_string(&error)?)?;
            if error.is_some() {
                return Ok(());
            }
        }
    })
}

#[cfg(target_os = "linux")]
fn receive_blob(
    store: &Store,
    d: &Descriptor,
    memory: Option<&std::path::Path>,
    input: &mut impl io::Read,
) -> Result<()> {
    use std::{fs, os::unix::fs::PermissionsExt};
    let _elapsed = crate::timing::start("snapshot during registry transfer");
    let id = d.snapshot_id()?;
    let memory = memory.filter(|p| {
        nix::sys::statvfs::statvfs(*p).is_ok_and(|s| {
            s.files_free() >= 64 && d.size < s.blocks_available() * s.fragment_size()
        })
    });
    let (temp, target) =
        match memory.and_then(|m| tempfile::tempdir_in(m).ok().map(|t| (t, m.join(&id)))) {
            Some(pair) => pair,
            None => (
                tempfile::tempdir_in(store.root.join("work"))?,
                store.root.join("snapshots").join(&id),
            ),
        };
    if let Err(e) = crate::rootfs::stream_layer(store, d, temp.path(), input) {
        // A failed extraction still drains the frame and reads the parent's
        // verification byte, so a full tmpfs can retry from the published blob.
        if memory.is_some()
            && e.chain().any(|cause| {
                cause
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    == Some(nix::libc::ENOSPC)
            })
            && store.has(d)?
        {
            return super::linux::snapshot(store, d, None).map(|_| ());
        }
        return Err(e);
    }
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))?;
    if let Err(e) = fs::rename(temp.path(), &target)
        && !target.is_dir()
    {
        return Err(e.into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
impl super::Executor {
    /// Docker may send the manifest last. Speculate only on large, recognizable
    /// layer bodies, with at most two bounded queues draining in parallel.
    pub fn import_docker(
        &self,
        store: &Store,
        platform: &crate::platform::Platform,
        input: &mut dyn io::Read,
    ) -> Result<crate::store::Committed> {
        use std::{collections::VecDeque, io::Read, sync::mpsc::sync_channel, thread};
        let join = |job: thread::ScopedJoinHandle<'_, Result<Transfer>>| {
            job.join()
                .map_err(|_| anyhow::anyhow!("Docker stream writer failed"))?
        };
        thread::scope(|scope| {
            let mut free = Vec::new();
            let mut busy = VecDeque::new();
            let groups = store.import_with(input, Some(platform), |d, src, dest| {
                if d.size < 1024 * 1024 {
                    io::copy(src, dest)?;
                    return Ok(());
                }
                let mut header = [0; 512];
                src.read_exact(&mut header)?;
                let mut reader = header.as_slice().chain(src);
                let suffix = if header.starts_with(&[0x1f, 0x8b]) {
                    "+gzip"
                } else if header.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
                    "+zstd"
                } else if &header[257..262] == b"ustar" {
                    ""
                } else {
                    io::copy(&mut reader, dest)?;
                    return Ok(());
                };
                if free.is_empty() {
                    if let Some(job) = busy.pop_front() {
                        free.push(join(job)?);
                    } else {
                        free = self.transfers(store, crate::parallel::cores().min(2), true)?;
                    }
                }
                let mut pipe = free.pop().unwrap();
                let mut layer = d.clone();
                layer.media_type = format!("{}{suffix}", crate::store::LAYER);
                writeln!(pipe.0.get_mut(), "{}", serde_json::to_string(&layer)?)?;
                let mut reply = String::new();
                pipe.0.read_line(&mut reply)?;
                if !serde_json::from_str::<bool>(&reply)? {
                    free.push(pipe);
                    io::copy(&mut reader, dest)?;
                    return Ok(());
                }
                let (send, receive) = sync_channel::<Vec<u8>>(32);
                let (recycle, spare) = sync_channel(32);
                busy.push_back(scope.spawn(move || {
                    for block in receive {
                        if block.is_empty() {
                            pipe.0.get_mut().write_all(&[1])?;
                            pipe.complete()?;
                            return Ok(pipe);
                        }
                        pipe.0.get_mut().write_all(&block)?;
                        let _ = recycle.try_send(block);
                    }
                    anyhow::bail!("unverified Docker stream")
                }));
                let mut left = d.size;
                while left > 0 {
                    let mut buf = spare.try_recv().unwrap_or_else(|_| vec![0; 128 * 1024]);
                    buf.truncate(left.min(128 * 1024) as usize);
                    reader.read_exact(&mut buf)?;
                    dest.write_all(&buf)?;
                    left -= buf.len() as u64;
                    send.send(buf)
                        .map_err(|_| anyhow::anyhow!("Docker stream worker stopped"))?;
                }
                ensure!(
                    dest.digest() == d.digest,
                    "corrupt Docker layer {}",
                    d.digest
                );
                send.send(Vec::new())
                    .map_err(|_| anyhow::anyhow!("Docker stream worker stopped"))?;
                Ok(())
            })?;
            for job in busy {
                join(job)?;
            }
            crate::archive::selected(groups)
        })
    }
}
