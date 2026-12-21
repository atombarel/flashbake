//! An in-process stand-in for the Engine API on a Unix socket.
//!
//! Each accepted connection takes the next `Conn` of the script, in accept
//! order, and runs on its own thread: a client that keeps an idle connection
//! cannot stall the next one. The log records every request per connection,
//! so tests can assert exactly which requests reused which connection.
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};
use tempfile::TempDir;

/// The raw replies for one connection, one per request, in order.
pub struct Conn {
    replies: Vec<Vec<u8>>,
    close: bool,
}

impl Conn {
    /// After its replies, wait until the client hangs up. Requests that
    /// arrive after the script are logged and answered with a 500.
    pub fn keep(replies: Vec<Vec<u8>>) -> Self {
        Self {
            replies,
            close: false,
        }
    }

    /// Hang up right after the last reply, whatever the reply headers say.
    pub fn close(replies: Vec<Vec<u8>>) -> Self {
        Self {
            replies,
            close: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Request {
    /// The request line, such as `GET /_ping HTTP/1.1`.
    pub line: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub struct Daemon {
    _dir: TempDir,
    pub path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Vec<Vec<Request>>>>,
}

impl Daemon {
    pub fn start(script: Vec<Conn>) -> Self {
        // macOS limits socket paths to 104 bytes. Stay out of a long TMPDIR.
        let dir = tempfile::Builder::new()
            .prefix("fb-dock")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("d.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut script = script.into_iter();
            let mut handlers = Vec::new();
            for stream in listener.incoming() {
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                let stream = stream.unwrap();
                // An unexpected connection gets no replies but is logged.
                let conn = script.next().unwrap_or(Conn::close(vec![]));
                handlers.push(std::thread::spawn(move || serve(stream, conn)));
            }
            handlers
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        Self {
            _dir: dir,
            path,
            stop,
            thread: Some(thread),
        }
    }

    pub fn socket(&self) -> &str {
        self.path.to_str().unwrap()
    }

    /// Stop accepting and return the requests of every connection. Drop all
    /// clients first: a kept connection ends when its client hangs up.
    pub fn finish(mut self) -> Vec<Vec<Request>> {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.path);
        self.thread.take().unwrap().join().unwrap()
    }

    /// The request lines of every connection, for compact assertions.
    pub fn finish_lines(self) -> Vec<Vec<String>> {
        self.finish()
            .into_iter()
            .map(|c| c.into_iter().map(|r| r.line).collect())
            .collect()
    }
}

fn serve(stream: UnixStream, conn: Conn) -> Vec<Request> {
    // A safety net against a hung test, never a synchronization point.
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut reader = BufReader::new(&stream);
    let mut log = Vec::new();
    for reply in &conn.replies {
        let Some(request) = read_request(&mut reader) else {
            return log;
        };
        log.push(request);
        if (&stream).write_all(reply).is_err() {
            return log;
        }
    }
    if conn.close {
        // An unscripted connection still logs what the client sent.
        if conn.replies.is_empty()
            && let Some(request) = read_request(&mut reader)
        {
            log.push(request);
        }
        return log;
    }
    while let Some(request) = read_request(&mut reader) {
        log.push(request);
        let _ = (&stream).write_all(
            b"HTTP/1.1 500 Unexpected\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
    }
    log
}

fn read_request(reader: &mut impl BufRead) -> Option<Request> {
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut headers = Vec::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim_end_matches("\r\n");
        if header.is_empty() {
            break;
        }
        let (k, v) = header.split_once(':')?;
        headers.push((k.to_owned(), v.trim().to_owned()));
    }
    let length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, v)| v.parse::<usize>().unwrap());
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        line: line.trim_end_matches("\r\n").to_owned(),
        headers,
        body,
    })
}

/// A complete response with a Content-Length.
pub fn reply(status: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\n");
    for header in headers {
        out.push_str(header);
        out.push_str("\r\n");
    }
    out.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut out = out.into_bytes();
    out.extend_from_slice(body);
    out
}

/// A chunked response that splits the body into `size`-byte chunks.
pub fn chunked(status: &str, body: &[u8], size: usize) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\nTransfer-Encoding: chunked\r\n\r\n").into_bytes();
    for chunk in body.chunks(size) {
        out.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

/// The answer to `HEAD /_ping`: headers only, as for any HEAD request.
pub fn ping(version: Option<&str>) -> Vec<u8> {
    let mut out = String::from("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n");
    if let Some(v) = version {
        out.push_str(&format!("Api-Version: {v}\r\n"));
    }
    out.push_str("\r\n");
    out.into_bytes()
}

pub fn json(body: &str) -> Vec<u8> {
    reply(
        "200 OK",
        &["Content-Type: application/json"],
        body.as_bytes(),
    )
}

pub fn not_found() -> Vec<u8> {
    reply(
        "404 Not Found",
        &["Content-Type: application/json"],
        br#"{"message":"No such image"}"#,
    )
}
