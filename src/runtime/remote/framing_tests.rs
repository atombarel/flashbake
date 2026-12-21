//! The remote worker protocol: length-prefixed JSON frames and raw blobs.
//! A fake worker replays prepared frames and records what it receives.
use super::*;
use crate::store::LAYER;
use std::path::Path;

fn assert_err<T>(result: Result<T>, expected: &str) {
    match result {
        Ok(_) => panic!("expected an error containing {expected:?}"),
        Err(e) => assert!(format!("{e:#}").contains(expected), "{e:#}"),
    }
}

fn frame(value: &impl Serialize) -> Vec<u8> {
    let mut out = Vec::new();
    send(&mut out, value).unwrap();
    out
}

fn new_store(dir: &Path, name: &str) -> Store {
    Store::locked_in(&dir.join(name), false).unwrap()
}

fn run() -> Run {
    Run {
        argv: vec!["true".into()],
        script: None,
        env: Default::default(),
        proxy_env: Default::default(),
        cwd: "/".into(),
        user: String::new(),
        network: "default".into(),
        gzip_level: None,
        mounts: vec![],
        resources: crate::resources::Resources {
            hosts: String::new(),
            shm: 0,
            limits: vec![],
            cgroups: Default::default(),
            no_new_privileges: false,
            insecure: false,
            seccomp: None,
            devices: vec![],
        },
        inputs: Default::default(),
        log_vertex: None,
    }
}

#[test]
fn frames_are_a_big_endian_length_and_json() {
    assert_eq!(frame(&Vec::<String>::new()), b"\0\0\0\0\0\0\0\x02[]");
    let mut input = &[frame(&("v", 7)), frame(&["a"])].concat()[..];
    assert_eq!(
        receive::<(String, u8)>(&mut input).unwrap(),
        ("v".into(), 7)
    );
    assert_eq!(receive::<Vec<String>>(&mut input).unwrap(), ["a"]);
    assert!(input.is_empty());
}

#[test]
fn receive_refuses_oversized_and_truncated_frames() {
    let mut huge = (MAX_FRAME + 1).to_be_bytes().to_vec();
    huge.extend_from_slice(b"[]");
    assert_err(
        receive::<Vec<String>>(&mut &huge[..]),
        "invalid Flashbake worker metadata",
    );
    assert_err(
        receive::<Vec<String>>(&mut &[0, 0, 0][..]),
        "incomplete Flashbake worker reply",
    );
    let mut short = 10u64.to_be_bytes().to_vec();
    short.extend_from_slice(b"[]");
    assert!(receive::<Vec<String>>(&mut &short[..]).is_err());
}

#[test]
fn send_refuses_metadata_larger_than_a_frame() {
    let big = "x".repeat(MAX_FRAME as usize);
    let mut out = Vec::new();
    assert_err(send(&mut out, &big), "worker metadata is too large");
    assert!(out.is_empty());
}

#[test]
fn descriptors_cover_image_layers_and_mount_seeds_once() {
    let tmp = tempfile::tempdir().unwrap();
    let store = new_store(tmp.path(), "store");
    let a = store.put(LAYER, b"a").unwrap();
    let b = store.put(LAYER, b"b").unwrap();
    let mut image = Image::empty(&"linux/amd64".parse().unwrap());
    image.append(&Layer {
        blob: a.clone(),
        diff_id: a.digest.clone(),
    });
    let mut r = run();
    let mut m = crate::mounts::Mount::parse("type=bind,from=x,target=/x", "/", 0).unwrap();
    m.seed = Some(vec![b.clone(), a.clone()]);
    r.mounts.push(m);
    let found = descriptors(&image, &r);
    assert_eq!(found.keys().copied().collect::<Vec<_>>(), {
        let mut v = vec![a.digest.as_str(), b.digest.as_str()];
        v.sort();
        v
    });
}

#[test]
fn read_blob_takes_exactly_the_declared_bytes_and_verifies_them() {
    let tmp = tempfile::tempdir().unwrap();
    let source = new_store(tmp.path(), "source");
    let store = new_store(tmp.path(), "store");
    let d = source.put(LAYER, b"blob bytes").unwrap();
    let mut input = &b"blob bytesNEXT"[..];
    read_blob(&store, &d, &mut input).unwrap();
    assert_eq!(input, b"NEXT");
    assert_eq!(store.read(&d).unwrap(), b"blob bytes");

    let other = new_store(tmp.path(), "other");
    assert_err(
        read_blob(&other, &d, &mut &b"blob BYTES"[..]),
        "invalid blob",
    );
    assert!(!other.has(&d).unwrap());
    assert_err(read_blob(&other, &d, &mut &b"blob"[..]), "invalid blob");
}

#[test]
fn read_blob_refuses_an_invalid_digest_before_reading() {
    let tmp = tempfile::tempdir().unwrap();
    let store = new_store(tmp.path(), "store");
    let d = Descriptor {
        media_type: LAYER.into(),
        digest: "sha256:../../../etc/passwd".into(),
        size: 4,
        extra: Default::default(),
    };
    let mut input = &b"data"[..];
    assert_err(read_blob(&store, &d, &mut input), "invalid SHA-256 digest");
    assert_eq!(input, b"data");
}

#[test]
fn write_blob_sends_exactly_the_declared_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let store = new_store(tmp.path(), "store");
    let d = store.put(LAYER, b"0123456789").unwrap();
    let mut out = Vec::new();
    write_blob(&store, &d, &mut out).unwrap();
    assert_eq!(out, b"0123456789");
    // A blob file that shrank is never padded with the next frame.
    std::fs::write(store.root.join(d.path().unwrap()), b"01234").unwrap();
    let mut out = Vec::new();
    assert_err(write_blob(&store, &d, &mut out), "truncated worker input");
}

struct Worker {
    tmp: tempfile::TempDir,
    client: Store,
    image: Image,
    base: Descriptor,
    layer: Layer,
    blob: Vec<u8>,
}

/// A base layer known to the client and a RUN layer made by the "worker".
fn worker() -> Worker {
    let tmp = tempfile::tempdir().unwrap();
    let client = new_store(tmp.path(), "client");
    let remote = new_store(tmp.path(), "remote");
    let base = client.put(LAYER, b"base layer bytes").unwrap();
    let mut image = Image::empty(&"linux/amd64".parse().unwrap());
    image.append(&Layer {
        blob: base.clone(),
        diff_id: base.digest.clone(),
    });
    let layer = remote
        .make_layer(Some(1), 0, |tar| {
            let mut h = tar::Header::new_gnu();
            h.set_size(2);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, "out", &b"ok"[..])?;
            Ok(())
        })
        .unwrap();
    let blob = remote.read(&layer.blob).unwrap();
    Worker {
        tmp,
        client,
        image,
        base,
        layer,
        blob,
    }
}

impl Worker {
    /// Replay `reply`, then record everything the client sends until EOF.
    fn connect(&self, reply: &[u8]) -> Connection {
        let replies = self.tmp.path().join("replies");
        std::fs::write(&replies, reply).unwrap();
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(r#"cat "$0"; exec cat > "$1""#)
            .arg(&replies)
            .arg(self.tmp.path().join("received"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Connection {
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            platform: Platform::host().unwrap(),
            between_frames: true,
        }
    }

    fn received(&self) -> Vec<u8> {
        std::fs::read(self.tmp.path().join("received")).unwrap()
    }
}

#[test]
fn execute_uploads_requested_inputs_and_stores_the_verified_layer() {
    let w = worker();
    let reply = [frame(&[&w.base.digest]), frame(&w.layer), w.blob.clone()].concat();
    let mut c = w.connect(&reply);
    let layer = c.execute(&w.client, &w.image, &run(), 1).unwrap();
    assert_eq!(layer.blob, w.layer.blob);
    assert_eq!(layer.diff_id, w.layer.diff_id);
    assert_eq!(w.client.read(&layer.blob).unwrap(), w.blob);
    assert!(c.between_frames);
    drop(c);
    // The request frame, then exactly the requested blob.
    let received = w.received();
    let mut input = &received[..];
    let (image, r, base_layers): (Image, Run, usize) = receive(&mut input).unwrap();
    assert_eq!(image.layers, std::slice::from_ref(&w.base));
    assert_eq!(r.argv, ["true"]);
    assert_eq!(base_layers, 1);
    assert_eq!(input, b"base layer bytes");
}

#[test]
fn execute_refuses_requests_for_unrelated_layers() {
    let w = worker();
    let unrelated = format!("sha256:{}", "e".repeat(64));
    let mut c = w.connect(&frame(&[&unrelated]));
    assert_err(
        c.execute(&w.client, &w.image, &run(), 0),
        "worker requested an unrelated layer",
    );
    assert!(!c.between_frames);
}

#[test]
fn execute_refuses_more_requests_than_inputs() {
    let w = worker();
    let mut c = w.connect(&frame(&[&w.base.digest, &w.base.digest]));
    assert_err(
        c.execute(&w.client, &w.image, &run(), 0),
        "invalid worker request",
    );
}

#[test]
fn execute_refuses_a_layer_whose_diff_id_does_not_match() {
    let w = worker();
    let mut forged = w.layer.clone();
    forged.diff_id = format!("sha256:{}", "f".repeat(64));
    let reply = [frame(&Vec::<String>::new()), frame(&forged), w.blob.clone()].concat();
    let mut c = w.connect(&reply);
    assert_err(
        c.execute(&w.client, &w.image, &run(), 0),
        "worker diff ID mismatch",
    );
}

#[test]
fn execute_refuses_a_truncated_layer_blob() {
    let w = worker();
    let reply = [
        frame(&Vec::<String>::new()),
        frame(&w.layer),
        w.blob[..w.blob.len() / 2].to_vec(),
    ]
    .concat();
    let mut c = w.connect(&reply);
    assert_err(c.execute(&w.client, &w.image, &run(), 0), "invalid blob");
    assert!(!w.client.has(&w.layer.blob).unwrap());
}

#[test]
fn a_connection_dropped_mid_exchange_kills_a_blocked_worker() {
    let w = worker();
    let replies = w.tmp.path().join("replies");
    std::fs::write(&replies, frame(&["sha256:unrelated"])).unwrap();
    // Without the kill, dropping the connection would wait for this sleep.
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(r#"cat "$0"; exec sleep 600"#)
        .arg(&replies)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut c = Connection {
        output: BufReader::new(child.stdout.take().unwrap()),
        child,
        platform: Platform::host().unwrap(),
        between_frames: true,
    };
    assert!(c.execute(&w.client, &w.image, &run(), 0).is_err());
    drop(c);
}

#[test]
fn executor_runs_on_its_open_connection() {
    let w = worker();
    let reply = [
        frame(&Vec::<String>::new()),
        frame(&w.layer),
        w.blob.clone(),
    ]
    .concat();
    let executor = crate::runtime::Executor::default();
    *executor.remote.borrow_mut() = Some(w.connect(&reply));
    let layer = executor.remote_run(&w.client, &w.image, &run(), 0).unwrap();
    assert_eq!(layer.blob, w.layer.blob);
    assert!(w.client.has(&layer.blob).unwrap());
}
