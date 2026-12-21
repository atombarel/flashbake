//! Both ends of the extraction streams in one process: `Transfer::fetch` on
//! the controller side and `receive` on the worker side, over real sockets.
use super::*;
use crate::store::LAYER;
use crate::testing::RawTar;
use std::{net::Shutdown, os::unix::net::UnixListener, path::Path};

struct Ends {
    _tmp: tempfile::TempDir,
    dir: std::path::PathBuf,
    store: Store,
    layer: Descriptor,
}

fn ends() -> Ends {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::locked_in(&tmp.path().join("store"), false).unwrap();
    let dir = tmp.path().join("worker");
    std::fs::create_dir(&dir).unwrap();
    let bytes = RawTar::build(|t| {
        t.file("hello", b"world");
    });
    // Describe the layer without storing it: the transfer brings it.
    let layer = Descriptor {
        media_type: LAYER.into(),
        digest: format!("sha256:{}", crate::store::hash(&bytes)),
        size: bytes.len() as u64,
        extra: Default::default(),
    };
    std::fs::write(dir.join("layer.tar"), bytes).unwrap();
    Ends {
        _tmp: tmp,
        dir,
        store,
        layer,
    }
}

impl Ends {
    fn bytes(&self) -> Vec<u8> {
        std::fs::read(self.dir.join("layer.tar")).unwrap()
    }

    fn snapshot(&self, root: &Path) -> std::path::PathBuf {
        root.join(self.layer.snapshot_id().unwrap())
    }

    /// Run a worker for `count` streams while `client` drives them. Returns
    /// the worker result and its control output.
    fn serve(
        &self,
        count: usize,
        docker: bool,
        memory: Option<&Path>,
        client: impl FnOnce(Vec<Transfer>),
    ) -> (Result<()>, Vec<u8>) {
        let listener = UnixListener::bind(self.dir.join("extract.sock")).unwrap();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut out = Vec::new();
                let result = receive(&self.store, &self.dir, count, docker, memory, &mut out);
                (result, out)
            });
            let transfers = (0..count)
                .map(|_| Transfer(BufReader::new(listener.accept().unwrap().0)))
                .collect();
            client(transfers);
            worker.join().unwrap()
        })
    }
}

fn assert_err<T>(result: Result<T>, expected: &str) {
    match result {
        Ok(_) => panic!("expected an error containing {expected:?}"),
        Err(e) => assert!(format!("{e:#}").contains(expected), "{e:#}"),
    }
}

#[test]
fn receive_refuses_invalid_concurrency_before_connecting() {
    let e = ends();
    for count in [0, 5] {
        let mut out = Vec::new();
        assert_err(
            receive(&e.store, &e.dir, count, false, None, &mut out),
            "invalid extraction concurrency",
        );
        assert!(out.is_empty());
    }
}

#[test]
fn a_streamed_download_is_stored_and_unpacked_by_the_worker() {
    let e = ends();
    let (result, out) = e.serve(2, false, None, |mut transfers| {
        let bytes = e.bytes();
        transfers[1]
            .fetch(&e.store, &e.layer, true, |w| Ok(w.write_all(&bytes)?))
            .unwrap();
    });
    result.unwrap();
    assert_eq!(out, b"null\n");
    assert_eq!(e.store.read(&e.layer).unwrap(), e.bytes());
    let snapshot = e.snapshot(&e.store.root.join("snapshots"));
    assert_eq!(std::fs::read(snapshot.join("hello")).unwrap(), b"world");
}

#[test]
fn a_streamed_download_unpacks_into_worker_memory_when_given() {
    let e = ends();
    let memory = tempfile::tempdir_in("/dev/shm").unwrap();
    let (result, _) = e.serve(1, false, Some(memory.path()), |mut transfers| {
        let bytes = e.bytes();
        transfers[0]
            .fetch(&e.store, &e.layer, true, |w| Ok(w.write_all(&bytes)?))
            .unwrap();
    });
    result.unwrap();
    assert!(e.snapshot(memory.path()).join("hello").is_file());
    assert!(!e.snapshot(&e.store.root.join("snapshots")).exists());
}

#[test]
fn a_stored_layer_is_unpacked_without_streaming() {
    let e = ends();
    e.store.put(LAYER, &e.bytes()).unwrap();
    let (result, _) = e.serve(1, false, None, |mut transfers| {
        transfers[0]
            .fetch(&e.store, &e.layer, false, |_| panic!("no download"))
            .unwrap();
    });
    result.unwrap();
    assert!(
        e.snapshot(&e.store.root.join("snapshots"))
            .join("hello")
            .is_file()
    );
}

#[test]
fn worker_errors_are_reported_to_the_fetching_stream() {
    let e = ends();
    let (result, _) = e.serve(1, false, None, |mut transfers| {
        // Not in the store and not streamed: the worker cannot unpack it.
        assert_err(
            transfers[0].fetch(&e.store, &e.layer, false, |_| unreachable!()),
            &format!("unpacking {}", e.layer.digest),
        );
    });
    result.unwrap();
}

/// After a failed download, close the stream and read the worker's verdict.
fn verdict(transfer: &mut Transfer) -> Option<String> {
    transfer.0.get_ref().shutdown(Shutdown::Write).unwrap();
    let mut line = String::new();
    transfer.0.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn corrupt_download_is_never_verified_or_unpacked() {
    let e = ends();
    let (result, _) = e.serve(1, false, None, |mut transfers| {
        // Same length, different bytes: the worker could unpack this tar.
        let forged = RawTar::build(|t| {
            t.file("hello", b"WORLD");
        });
        assert_eq!(forged.len(), e.bytes().len());
        assert_err(
            transfers[0].fetch(&e.store, &e.layer, true, |w| Ok(w.write_all(&forged)?)),
            "invalid blob",
        );
        assert!(verdict(&mut transfers[0]).is_some());
    });
    result.unwrap();
    assert!(!e.store.has(&e.layer).unwrap());
    assert!(!e.snapshot(&e.store.root.join("snapshots")).exists());
}

#[test]
fn oversized_download_is_cut_before_reaching_the_worker() {
    let e = ends();
    let (result, _) = e.serve(1, false, None, |mut transfers| {
        let mut bytes = e.bytes();
        bytes.extend_from_slice(&[1; 512]);
        assert_err(
            transfers[0].fetch(&e.store, &e.layer, true, |w| Ok(w.write_all(&bytes)?)),
            "layer exceeds declared size",
        );
        assert!(verdict(&mut transfers[0]).is_some());
    });
    result.unwrap();
    assert!(!e.store.has(&e.layer).unwrap());
    assert!(!e.snapshot(&e.store.root.join("snapshots")).exists());
}

#[test]
fn docker_streams_ask_before_speculating() {
    let e = ends();
    let memory = tempfile::tempdir_in("/dev/shm").unwrap();
    let (result, _) = e.serve(1, true, Some(memory.path()), |mut transfers| {
        let t = &mut transfers[0];
        writeln!(
            t.0.get_mut(),
            "{}",
            serde_json::to_string(&e.layer).unwrap()
        )
        .unwrap();
        let mut reply = String::new();
        t.0.read_line(&mut reply).unwrap();
        assert_eq!(reply, "true\n");
        t.0.get_mut().write_all(&e.bytes()).unwrap();
        t.0.get_mut().write_all(&[1]).unwrap();
        t.complete().unwrap();
    });
    result.unwrap();
    assert!(e.snapshot(memory.path()).join("hello").is_file());
}

#[test]
fn docker_streams_without_memory_decline_and_stay_usable() {
    let e = ends();
    let (result, _) = e.serve(1, true, None, |mut transfers| {
        let t = &mut transfers[0];
        for _ in 0..2 {
            writeln!(
                t.0.get_mut(),
                "{}",
                serde_json::to_string(&e.layer).unwrap()
            )
            .unwrap();
            let mut reply = String::new();
            t.0.read_line(&mut reply).unwrap();
            assert_eq!(reply, "false\n");
        }
    });
    result.unwrap();
}

#[test]
fn complete_reports_a_vanished_worker() {
    let (a, b) = UnixStream::pair().unwrap();
    drop(b);
    assert_err(
        Transfer(BufReader::new(a)).complete(),
        "extraction worker exited",
    );
}
