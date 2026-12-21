//! Synchronous HTTP/1.1 for the local Engine API. Only reuse connections
//! after a complete, length-delimited response. A partial archive is dropped.
use anyhow::{Context, Result, ensure};
use std::{
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::Mutex,
    time::Duration,
};

pub struct Client {
    socket: PathBuf,
    idle: Mutex<Option<UnixStream>>,
}

impl Client {
    pub fn new(path: &str) -> Self {
        Self {
            socket: path.into(),
            idle: Mutex::default(),
        }
    }
}

pub(super) struct Response {
    pub status: u16,
    pub version: Option<String>,
    body: Box<dyn Read>,
}

impl Response {
    pub fn success(self) -> Result<Box<dyn Read>> {
        ensure!(
            (200..300).contains(&self.status),
            "Docker API returned HTTP {}",
            self.status
        );
        Ok(self.body)
    }
}

pub(super) fn request(
    client: &Client,
    method: &str,
    path: &str,
    upload: Option<(&crate::store::Store, &crate::output::Archive<'_>)>,
) -> Result<Response> {
    ensure!(
        path.bytes().all(|b| b.is_ascii_graphic()),
        "invalid Docker API path"
    );
    // A daemon can close an idle connection at any time. Only retry
    // idempotent reads. Never replay a load on a stale connection.
    if method == "GET" {
        // macOS refuses socket options once the daemon has hung up: that
        // connection is stale too, and nothing was sent on it yet.
        let idle = client.idle.lock().unwrap().take();
        if let Some(stream) = idle.filter(|s| timeouts(s, method).is_ok()) {
            match send(client, stream, method, path, None) {
                Err(e)
                    if e.downcast_ref::<io::Error>().is_some_and(|e| {
                        matches!(
                            e.kind(),
                            io::ErrorKind::BrokenPipe
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::UnexpectedEof
                        )
                    }) => {}
                result => return result,
            }
        }
    }
    let stream = UnixStream::connect(&client.socket)?;
    timeouts(&stream, method)?;
    send(client, stream, method, path, upload)
}

fn timeouts(stream: &UnixStream, method: &str) -> io::Result<()> {
    let timeout = Duration::from_secs(if method == "HEAD" { 2 } else { 600 });
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))
}

fn send(
    client: &Client,
    stream: UnixStream,
    method: &str,
    path: &str,
    upload: Option<(&crate::store::Store, &crate::output::Archive<'_>)>,
) -> Result<Response> {
    let mut out =
        BufWriter::with_capacity(if upload.is_some() { 256 * 1024 } else { 1024 }, &stream);
    write!(out, "{method} {path} HTTP/1.1\r\nHost: localhost\r\n")?;
    if let Some((store, archive)) = upload {
        write!(
            out,
            "Content-Type: application/x-tar\r\nContent-Length: {}\r\n\r\n",
            archive.len()
        )?;
        archive.write(store, &mut out)?;
    } else {
        out.write_all(b"\r\n")?;
    }
    out.flush()?;
    drop(out);
    response(
        BufReader::with_capacity(128 * 1024, stream),
        method == "HEAD",
        |reader| {
            if reader.buffer().is_empty() {
                *client.idle.lock().unwrap() = Some(reader.into_inner());
            }
        },
    )
}

// A short socket read is not a successful end of a framed response.
struct Required<R>(R);
impl<R: Read> Read for Required<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.read(buf)? {
            0 if !buf.is_empty() => Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            n => Ok(n),
        }
    }
}

fn response<R: BufRead + 'static>(
    mut reader: R,
    head: bool,
    recycle: impl FnOnce(R),
) -> Result<Response> {
    let mut bytes = Vec::new();
    let mut headers = [httparse::EMPTY_HEADER; 96];
    let mut parsed = httparse::Response::new(&mut headers);
    let mut limited = reader.by_ref().take(64 * 1024);
    while !bytes.ends_with(b"\r\n\r\n") {
        if limited.read_until(b'\n', &mut bytes)? == 0 {
            ensure!(
                !bytes.is_empty(),
                io::Error::from(io::ErrorKind::UnexpectedEof)
            );
            anyhow::bail!("missing or oversized Docker response headers");
        }
    }
    ensure!(
        parsed.parse(&bytes)?.is_complete(),
        "incomplete Docker response"
    );
    let status = parsed.code.context("missing Docker status")?;
    let mut version = None;
    let mut size = None;
    let mut chunked = false;
    let mut keep_alive = parsed.version == Some(1);
    for header in parsed.headers {
        if header.name.eq_ignore_ascii_case("connection") {
            keep_alive &= header.value.eq_ignore_ascii_case(b"keep-alive");
        } else if header.name.eq_ignore_ascii_case("api-version") {
            version = Some(std::str::from_utf8(header.value)?.to_owned());
        } else if header.name.eq_ignore_ascii_case("content-length") {
            ensure!(size.is_none(), "multiple Docker content lengths");
            size = Some(std::str::from_utf8(header.value)?.parse::<u64>()?);
        } else if header.name.eq_ignore_ascii_case("transfer-encoding") {
            ensure!(
                !chunked && header.value.eq_ignore_ascii_case(b"chunked"),
                "unsupported Docker transfer encoding"
            );
            chunked = true;
        }
    }
    ensure!(
        !chunked || size.is_none(),
        "ambiguous Docker response length"
    );
    let body: Box<dyn Read> = if head {
        if keep_alive {
            recycle(reader);
        }
        Box::new(io::empty())
    } else if chunked {
        Box::new(chunked_transfer::Decoder::new(Required(reader)))
    } else if let Some(size) = size {
        if keep_alive && size <= 64 * 1024 {
            let mut data = vec![0; size as usize];
            reader.read_exact(&mut data)?;
            recycle(reader);
            Box::new(io::Cursor::new(data))
        } else {
            Box::new(Required(reader).take(size))
        }
    } else {
        Box::new(reader)
    };
    Ok(Response {
        status,
        version,
        body,
    })
}

#[cfg(test)]
mod socket_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn framing_and_truncation() {
        let read = |s: &'static str| -> Result<_> {
            let mut data = String::new();
            response(Cursor::new(s), false, |_| {})?
                .success()?
                .read_to_string(&mut data)?;
            Ok(data)
        };
        assert_eq!(
            read("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc").unwrap(),
            "abc"
        );
        assert_eq!(
            read("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n2\r\nbc\r\n0\r\n\r\n")
                .unwrap(),
            "abc"
        );
        assert!(read("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\na").is_err());
        assert!(read("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\na").is_err());
        assert!(
            read("HTTP/1.1 200 OK\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\nabc")
                .is_err()
        );
    }
}
