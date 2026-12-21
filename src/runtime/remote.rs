//! Optional Linux worker over an operator-provided, trusted full-duplex pipe.
//! Each response requests only missing blobs from the inputs of this RUN.
//! No listening port, shared filesystem, Docker socket or host shell is needed.
use super::{Image, Layer, Run, Store};
use crate::{
    platform::Platform,
    store::{Descriptor, DigestWriter},
};
use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    env,
    fs::File,
    io::{self, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdout, Command, Stdio},
};
const PROTOCOL: &str = "flashbake-worker-v2";
const MAX_FRAME: u64 = 64 << 20;
#[cfg(test)]
mod framing_tests;

pub fn enabled() -> bool {
    env::var_os("FLASHBAKE_WORKER").is_some_and(|p| !p.is_empty())
}

fn send(out: &mut impl Write, payload: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(payload)?;
    ensure!(
        bytes.len() as u64 <= MAX_FRAME,
        "worker metadata is too large"
    );
    out.write_all(&(bytes.len() as u64).to_be_bytes())?;
    out.write_all(&bytes)?;
    out.flush()?;
    Ok(())
}
fn receive<T: DeserializeOwned>(input: &mut impl Read) -> Result<T> {
    let mut length = [0; 8];
    input
        .read_exact(&mut length)
        .context("incomplete Flashbake worker reply")?;
    let size = u64::from_be_bytes(length);
    ensure!(size <= MAX_FRAME, "invalid Flashbake worker metadata");
    let mut data = vec![0; size as usize];
    input.read_exact(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}
fn descriptors<'a>(image: &'a Image, run: &'a Run) -> BTreeMap<&'a str, &'a Descriptor> {
    image
        .layers
        .iter()
        .chain(run.mounts.iter().filter_map(|m| m.seed.as_ref()).flatten())
        .map(|d| (d.digest.as_str(), d))
        .collect()
}
fn read_blob(store: &Store, d: &Descriptor, info: &mut impl Read) -> Result<()> {
    d.path()?;
    let mut temp = store.temp()?;
    io::copy(&mut info.take(d.size), &mut temp)?;
    store.finish(temp, &d.media_type, Some(d))?;
    Ok(())
}
fn write_blob(store: &Store, d: &Descriptor, out: &mut impl Write) -> Result<()> {
    let file = File::open(store.path(d)?)?;
    ensure!(
        io::copy(&mut file.take(d.size), out)? == d.size,
        "truncated worker input"
    );
    Ok(())
}

pub struct Connection {
    child: Child,
    output: BufReader<ChildStdout>,
    pub platform: Platform,
    between_frames: bool,
}
impl Connection {
    fn start() -> Result<Self> {
        let path =
            PathBuf::from(env::var_os("FLASHBAKE_WORKER").context("missing worker executable")?);
        ensure!(
            path.is_absolute(),
            "FLASHBAKE_WORKER must specify an absolute executable path"
        );
        let mut child = Command::new(path)
            .arg("worker")
            .env_remove("FLASHBAKE_WORKER")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("starting the Flashbake worker")?;
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self {
            child,
            output,
            platform: Platform::host()?,
            between_frames: false,
        };
        let (version, platform): (String, Platform) = receive(&mut client.output)?;
        ensure!(
            version == PROTOCOL && platform.os == "linux",
            "incompatible Flashbake worker"
        );
        client.platform = platform;
        client.between_frames = true;
        Ok(client)
    }
    fn execute(
        &mut self,
        store: &Store,
        image: &Image,
        run: &Run,
        base_layers: usize,
    ) -> Result<Layer> {
        self.between_frames = false;
        let input = self.child.stdin.as_mut().unwrap();
        send(input, &(image, run, base_layers))?;
        let sources = descriptors(image, run);
        let missing: Vec<String> = receive(&mut self.output)?;
        ensure!(missing.len() <= sources.len(), "invalid worker request");
        for digest in missing {
            let d = sources
                .get(digest.as_str())
                .context("worker requested an unrelated layer")?;
            write_blob(store, d, input)?;
        }
        input.flush()?;
        let layer: Layer = receive(&mut self.output)?;
        read_blob(store, &layer.blob, &mut self.output)?;
        let mut writer = DigestWriter::new(io::sink());
        io::copy(&mut store.reader(&layer.blob)?, &mut writer)?;
        ensure!(writer.digest() == layer.diff_id, "worker diff ID mismatch");
        self.between_frames = true;
        Ok(layer)
    }
}
impl Drop for Connection {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        // A failed exchange can leave the peer blocked writing a frame.
        // On normal completion, let the worker clean up and exit on EOF.
        if !self.between_frames {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

impl super::Executor {
    fn connection(&self) -> Result<std::cell::RefMut<'_, Connection>> {
        let mut slot = self.remote.borrow_mut();
        if slot.is_none() {
            *slot = Some(Connection::start()?);
        }
        Ok(std::cell::RefMut::map(slot, |s| s.as_mut().unwrap()))
    }
    pub fn platform(&self) -> Result<Platform> {
        if enabled() {
            Ok(self.connection()?.platform.clone())
        } else {
            Platform::host()
        }
    }
    pub(super) fn remote_run(
        &self,
        store: &Store,
        image: &Image,
        run: &Run,
        base_layers: usize,
    ) -> Result<Layer> {
        self.connection()?.execute(store, image, run, base_layers)
    }
}

#[cfg(target_os = "linux")]
pub fn serve() -> Result<()> {
    use std::io::BufRead;
    let store = Store::open()?;
    let executor = super::Executor::default();
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    send(&mut output, &(PROTOCOL, Platform::host()?))?;
    while !input.fill_buf()?.is_empty() {
        let (image, mut run, base_layers): (Image, Run, usize) = receive(&mut input)?;
        crate::cli::set_raw_json(run.log_vertex.is_some());
        let platform = Platform::from_config(&image.config, None)?;
        ensure!(platform.os == "linux", "worker needs a Linux image");
        image.validate(&platform)?;
        run.inputs.forward_agent()?;
        let sources = descriptors(&image, &run);
        let mut missing = Vec::new();
        for d in sources.values() {
            if !store.has(d)? {
                missing.push(&d.digest);
            }
        }
        send(&mut output, &missing)?;
        for digest in missing {
            read_blob(&store, sources[digest.as_str()], &mut input)?;
        }
        let mut result = None;
        let mut img = image;
        executor.launch(
            &store,
            &mut img,
            std::slice::from_ref(&run),
            base_layers,
            false,
            |_, _, layer| {
                result = Some(layer);
                Ok(())
            },
        )?;
        let layer = result.context("missing RUN layer")?;
        send(&mut output, &layer)?;
        write_blob(&store, &layer.blob, &mut output)?;
        output.flush()?;
    }
    Ok(())
}
