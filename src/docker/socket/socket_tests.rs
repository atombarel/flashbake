//! HTTP/1.1 framing against a local Docker daemon. A response decides how
//! much of the stream belongs to it and whether the connection can carry the
//! next request. A hostile or confused peer must never make the client read
//! past a response, reuse a connection with unread bytes, or replay a write.
use super::*;
use crate::docker::fake_daemon::{Conn, Daemon, json, ping, reply};
use std::{cell::RefCell, io::Cursor, rc::Rc};

struct Parsed {
    status: u16,
    version: Option<String>,
    body: Vec<u8>,
    /// Bytes still unread in the stream when it was offered for reuse.
    recycled: Option<Vec<u8>>,
}

fn parse(raw: &[u8], head: bool) -> Result<Parsed> {
    let recycled = Rc::new(RefCell::new(None));
    let slot = recycled.clone();
    let response = response(Cursor::new(raw.to_vec()), head, move |r| {
        let rest = r.get_ref()[r.position() as usize..].to_vec();
        *slot.borrow_mut() = Some(rest);
    })?;
    let mut body = Vec::new();
    let (status, version) = (response.status, response.version.clone());
    response.body.take(1 << 20).read_to_end(&mut body)?;
    let recycled = recycled.borrow_mut().take();
    Ok(Parsed {
        status,
        version,
        body,
        recycled,
    })
}

fn error(raw: &[u8]) -> String {
    match parse(raw, false) {
        Ok(p) => panic!("accepted with status {}", p.status),
        Err(e) => format!("{e:#}"),
    }
}

#[test]
fn head_response_is_recycled_without_reading_a_body() {
    // Docker answers HEAD /_ping with a Content-Length but no body.
    let p = parse(
        b"HTTP/1.1 200 OK\r\nApi-Version: 1.47\r\nContent-Length: 2\r\n\r\nNEXT",
        true,
    )
    .unwrap();
    assert_eq!(p.status, 200);
    assert_eq!(p.version.as_deref(), Some("1.47"));
    assert_eq!(p.body, b"");
    assert_eq!(p.recycled.as_deref(), Some(&b"NEXT"[..]));
}

#[test]
fn only_http11_keep_alive_responses_are_recycled() {
    let recycled = |raw: &str| parse(raw.as_bytes(), true).unwrap().recycled.is_some();
    assert!(recycled("HTTP/1.1 200 OK\r\n\r\n"));
    assert!(recycled(
        "HTTP/1.1 200 OK\r\nConnection: Keep-Alive\r\n\r\n"
    ));
    assert!(!recycled("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n"));
    assert!(!recycled("HTTP/1.1 200 OK\r\nCONNECTION: CLOSE\r\n\r\n"));
    assert!(!recycled("HTTP/1.1 200 OK\r\nConnection: upgrade\r\n\r\n"));
    assert!(!recycled("HTTP/1.0 200 OK\r\n\r\n"));
    assert!(!recycled(
        "HTTP/1.0 200 OK\r\nConnection: keep-alive\r\n\r\n"
    ));
    // Any non keep-alive value wins over an earlier keep-alive.
    assert!(!recycled(
        "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nConnection: close\r\n\r\n"
    ));
}

#[test]
fn small_length_delimited_body_is_buffered_and_stops_at_its_length() {
    let p = parse(
        b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhelloHTTP/1.1 200 OK",
        false,
    )
    .unwrap();
    assert_eq!(p.body, b"hello");
    assert_eq!(p.recycled.as_deref(), Some(&b"HTTP/1.1 200 OK"[..]));
}

#[test]
fn bodies_above_64_kib_are_streamed_and_never_recycled() {
    for (size, recycled) in [(64 * 1024, true), (64 * 1024 + 1, false)] {
        let mut raw = format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n").into_bytes();
        raw.extend(std::iter::repeat_n(b'x', size));
        raw.extend_from_slice(b"TRAILER");
        let p = parse(&raw, false).unwrap();
        assert_eq!(p.body.len(), size);
        assert!(p.body.iter().all(|&b| b == b'x'));
        assert_eq!(p.recycled.is_some(), recycled, "{size}");
    }
}

#[test]
fn connection_close_body_is_limited_to_its_length_and_not_recycled() {
    let p = parse(
        b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 3\r\n\r\nabcdef",
        false,
    )
    .unwrap();
    assert_eq!(p.body, b"abc");
    assert!(p.recycled.is_none());
}

#[test]
fn body_without_framing_runs_to_end_of_stream() {
    let p = parse(b"HTTP/1.1 200 OK\r\n\r\nuntil EOF", false).unwrap();
    assert_eq!(p.body, b"until EOF");
    assert!(p.recycled.is_none());
}

#[test]
fn chunked_body_is_decoded_and_never_recycled() {
    let p = parse(
        b"HTTP/1.1 200 OK\r\nTRANSFER-ENCODING: Chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        false,
    )
    .unwrap();
    assert_eq!(p.body, b"abc");
    assert!(p.recycled.is_none());
}

#[test]
fn api_version_header_is_matched_case_insensitively() {
    let p = parse(b"HTTP/1.1 200 OK\r\napi-VERSION: 1.52\r\n\r\n", true).unwrap();
    assert_eq!(p.version.as_deref(), Some("1.52"));
    let p = parse(b"HTTP/1.1 200 OK\r\n\r\n", true).unwrap();
    assert_eq!(p.version, None);
}

#[test]
fn conflicting_or_unsupported_framing_is_refused() {
    let cases: &[(&str, &str)] = &[
        (
            "Content-Length: 3\r\nContent-Length: 3\r\n",
            "multiple Docker content lengths",
        ),
        (
            "Transfer-Encoding: gzip\r\n",
            "unsupported Docker transfer encoding",
        ),
        (
            "Transfer-Encoding: gzip, chunked\r\n",
            "unsupported Docker transfer encoding",
        ),
        (
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
            "unsupported Docker transfer encoding",
        ),
        (
            "Transfer-Encoding: chunked\r\nContent-Length: 3\r\n",
            "ambiguous Docker response length",
        ),
        ("Content-Length: -1\r\n", "invalid digit"),
        ("Content-Length: 1 2\r\n", "invalid digit"),
        ("Content-Length: 18446744073709551616\r\n", "too large"),
    ];
    for (headers, expected) in cases {
        let raw = format!("HTTP/1.1 200 OK\r\n{headers}\r\nabc");
        let message = error(raw.as_bytes());
        assert!(message.contains(expected), "{headers:?}: {message}");
    }
}

#[test]
fn headers_must_end_within_64_kib() {
    let mut raw = b"HTTP/1.1 200 OK\r\nX-Filler: ".to_vec();
    raw.extend(std::iter::repeat_n(b'a', 64 * 1024));
    raw.extend_from_slice(b"\r\n\r\n");
    assert_eq!(error(&raw), "missing or oversized Docker response headers");
    // A peer that never sends the blank line is treated the same way.
    assert_eq!(
        error(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n"),
        "missing or oversized Docker response headers"
    );
    assert_eq!(
        error(b"HTTP/1.1 200 OK\nContent-Length: 0\n\n"),
        "missing or oversized Docker response headers"
    );
}

#[test]
fn empty_response_is_an_unexpected_eof_for_the_retry_logic() {
    let Err(e) = parse(b"", false) else {
        panic!("empty response accepted")
    };
    assert_eq!(
        e.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(io::ErrorKind::UnexpectedEof)
    );
}

#[test]
fn malformed_status_lines_and_headers_are_refused() {
    for raw in [
        &b"SSH-2.0-OpenSSH_9.6\r\n\r\n"[..],
        b"HTTP/1.1 OK\r\n\r\n",
        b"HTTP/1.1 2000 OK\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nBad Header\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nApi-Version: \xff\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nContent-Length: \xff\r\n\r\n",
    ] {
        assert!(
            parse(raw, false).is_err(),
            "{:?}",
            String::from_utf8_lossy(raw)
        );
    }
}

#[test]
fn at_most_96_headers_are_accepted() {
    let raw = |count: usize| {
        let mut raw = String::from("HTTP/1.1 204 No Content\r\n");
        for i in 0..count {
            raw.push_str(&format!("X-{i}: v\r\n"));
        }
        raw.push_str("\r\n");
        raw
    };
    assert_eq!(parse(raw(96).as_bytes(), true).unwrap().status, 204);
    assert!(error(raw(97).as_bytes()).contains("too many headers"));
}

#[test]
fn truncated_streamed_bodies_fail_instead_of_ending_early() {
    let mut raw = b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n".to_vec();
    raw.extend_from_slice(&[b'x'; 10]);
    let Err(e) = parse(&raw, false) else {
        panic!("truncated body accepted")
    };
    assert_eq!(
        e.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(io::ErrorKind::UnexpectedEof)
    );
    assert!(
        parse(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
            false
        )
        .is_err()
    );
    // A final chunk without its terminating CRLF is still truncated.
    assert!(
        parse(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\n",
            false
        )
        .is_err()
    );
}

#[test]
fn success_accepts_only_2xx_statuses() {
    let status = |code: u16| -> Result<Vec<u8>> {
        let raw = format!("HTTP/1.1 {code} X\r\nContent-Length: 2\r\n\r\nok");
        let mut body = Vec::new();
        response(Cursor::new(raw.into_bytes()), false, |_| {})?
            .success()?
            .read_to_end(&mut body)?;
        Ok(body)
    };
    for code in [200, 204, 299] {
        assert_eq!(status(code).unwrap(), b"ok", "{code}");
    }
    for code in [101, 199, 300, 304, 404, 500] {
        assert_eq!(
            status(code).unwrap_err().to_string(),
            format!("Docker API returned HTTP {code}")
        );
    }
}

fn get(client: &Client, path: &str) -> Result<(u16, String)> {
    let mut response = request(client, "GET", path, None)?;
    let status = response.status;
    let mut body = String::new();
    response.body.read_to_string(&mut body)?;
    Ok((status, body))
}

#[test]
fn hostile_paths_are_refused_before_any_connection() {
    // Nothing listens there: a refused path must not even try to connect.
    let client = Client::new("/nonexistent/flashbake/docker.sock");
    for path in [
        "/images/a b/json",
        "/images/a\r\nX-Injected: 1/json",
        "/images/a\n/json",
        "/images/\u{e9}/json",
        "/images/a\0/json",
        "/images/a\t/json",
    ] {
        for method in ["GET", "HEAD", "POST"] {
            let Err(e) = request(&client, method, path, None) else {
                panic!("{path:?} accepted");
            };
            assert_eq!(e.to_string(), "invalid Docker API path", "{path:?}");
        }
    }
    let Err(e) = request(&client, "GET", "/_ping", None) else {
        panic!("connected to a missing socket");
    };
    assert_eq!(
        e.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(io::ErrorKind::NotFound)
    );
}

#[test]
fn requests_are_framed_with_host_and_no_body() {
    let daemon = Daemon::start(vec![Conn::keep(vec![ping(Some("1.48")), json("{}")])]);
    let client = Client::new(daemon.socket());
    let ping = request(&client, "HEAD", "/_ping", None).unwrap();
    assert_eq!((ping.status, ping.version.as_deref()), (200, Some("1.48")));
    drop(ping);
    assert_eq!(get(&client, "/v1.48/info").unwrap(), (200, "{}".into()));
    drop(client);
    let log = daemon.finish();
    assert_eq!(log.len(), 1, "the GET reuses the ping connection");
    let lines: Vec<_> = log[0].iter().map(|r| r.line.as_str()).collect();
    assert_eq!(lines, ["HEAD /_ping HTTP/1.1", "GET /v1.48/info HTTP/1.1"]);
    for r in &log[0] {
        assert_eq!(r.headers, [("Host".to_owned(), "localhost".to_owned())]);
        assert!(r.body.is_empty());
    }
}

#[test]
fn get_reuses_a_kept_connection() {
    let daemon = Daemon::start(vec![Conn::keep(vec![json("a"), json("b"), json("c")])]);
    let client = Client::new(daemon.socket());
    for expected in ["a", "b", "c"] {
        assert_eq!(get(&client, "/x").unwrap(), (200, expected.into()));
    }
    drop(client);
    assert_eq!(daemon.finish_lines(), [["GET /x HTTP/1.1"; 3]]);
}

// On macOS, setsockopt on a socket whose peer hung up fails with EINVAL.
// On Linux, the write or the read fails instead. Both must retry.
#[test]
fn get_retries_once_on_a_fresh_connection_when_the_idle_one_is_stale() {
    // The daemon hangs up after advertising keep-alive.
    let daemon = Daemon::start(vec![
        Conn::close(vec![json("a")]),
        Conn::keep(vec![json("b"), json("c")]),
    ]);
    let client = Client::new(daemon.socket());
    assert_eq!(get(&client, "/a").unwrap(), (200, "a".into()));
    assert_eq!(get(&client, "/b").unwrap(), (200, "b".into()));
    assert_eq!(get(&client, "/c").unwrap(), (200, "c".into()));
    drop(client);
    assert_eq!(
        daemon.finish_lines(),
        [
            vec!["GET /a HTTP/1.1"],
            vec!["GET /b HTTP/1.1", "GET /c HTTP/1.1"]
        ]
    );
}

#[test]
fn head_never_uses_an_idle_connection() {
    // Both connections stay open: a reused one would get a 500 and show
    // two requests in its log.
    let daemon = Daemon::start(vec![
        Conn::keep(vec![ping(Some("1.48"))]),
        Conn::keep(vec![ping(Some("1.49"))]),
    ]);
    let client = Client::new(daemon.socket());
    let first = request(&client, "HEAD", "/_ping", None).unwrap();
    assert_eq!(first.version.as_deref(), Some("1.48"));
    let second = request(&client, "HEAD", "/_ping", None).unwrap();
    assert_eq!(second.version.as_deref(), Some("1.49"));
    drop(client);
    assert_eq!(
        daemon.finish_lines(),
        [["HEAD /_ping HTTP/1.1"], ["HEAD /_ping HTTP/1.1"]]
    );
}

#[test]
fn protocol_errors_on_a_reused_connection_are_not_retried() {
    let daemon = Daemon::start(vec![Conn::keep(vec![
        json("a"),
        b"HTTP/1.1 200 OK\r\nContent-Length: zz\r\n\r\n".to_vec(),
    ])]);
    let client = Client::new(daemon.socket());
    assert_eq!(get(&client, "/a").unwrap(), (200, "a".into()));
    let message = format!("{:#}", get(&client, "/b").unwrap_err());
    assert!(message.contains("invalid digit"), "{message}");
    drop(client);
    assert_eq!(
        daemon.finish_lines(),
        [["GET /a HTTP/1.1", "GET /b HTTP/1.1"]]
    );
}

#[test]
fn a_connection_the_daemon_will_close_is_not_reused() {
    // If the client reused the first connection, the daemon would answer 500.
    let daemon = Daemon::start(vec![
        Conn::keep(vec![reply("200 OK", &["Connection: close"], b"a")]),
        Conn::keep(vec![json("b")]),
    ]);
    let client = Client::new(daemon.socket());
    assert_eq!(get(&client, "/a").unwrap(), (200, "a".into()));
    assert_eq!(get(&client, "/b").unwrap(), (200, "b".into()));
    drop(client);
    assert_eq!(
        daemon.finish_lines(),
        [["GET /a HTTP/1.1"], ["GET /b HTTP/1.1"]]
    );
}

#[test]
fn unread_bytes_after_a_response_prevent_reuse() {
    let mut first = json("a");
    first.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nforged");
    let daemon = Daemon::start(vec![Conn::keep(vec![first]), Conn::keep(vec![json("b")])]);
    let client = Client::new(daemon.socket());
    assert_eq!(get(&client, "/a").unwrap(), (200, "a".into()));
    assert_eq!(get(&client, "/b").unwrap(), (200, "b".into()));
    drop(client);
    assert_eq!(
        daemon.finish_lines(),
        [["GET /a HTTP/1.1"], ["GET /b HTTP/1.1"]]
    );
}

#[test]
fn large_bodies_release_their_connection_instead_of_recycling_it() {
    let big = vec![b'z'; 64 * 1024 + 1];
    let daemon = Daemon::start(vec![
        Conn::keep(vec![reply("200 OK", &[], &big)]),
        Conn::keep(vec![json("b")]),
    ]);
    let client = Client::new(daemon.socket());
    let (status, body) = get(&client, "/big").unwrap();
    assert_eq!((status, body.len()), (200, big.len()));
    assert_eq!(get(&client, "/b").unwrap(), (200, "b".into()));
    drop(client);
    assert_eq!(
        daemon.finish_lines(),
        [["GET /big HTTP/1.1"], ["GET /b HTTP/1.1"]]
    );
}
