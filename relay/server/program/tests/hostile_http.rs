//! Hostile HTTP input to the relay program: bad paths, tokens and ranges, a WebSocket text
//! message, and a client that never sends its headers.

mod common;

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use tungstenite::Message;
use tungstenite::stream::MaybeTlsStream;

use common::*;

#[test]
fn hostile_http_input_is_refused() {
    let folder = Folder::new("hostile");
    let port = free_port();
    let _relay = RelayProcess::start(port, &folder.0.join("relay.sqlite3"));
    let path = format!("/v1/blobs/{}/{}", "09".repeat(16), "ab".repeat(32));
    let status = |request: String| {
        let response = http(port, &request).expect("an answer");
        response.split(' ').nth(1).unwrap_or_default().to_owned()
    };
    // No token, a token that is not one, a path that is not hexadecimal, a version not served.
    assert_eq!(
        status(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n")),
        "401"
    );
    let bad = "Bearer AAAA";
    assert_eq!(
        status(format!(
            "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: {bad}\r\n\r\n"
        )),
        "401"
    );
    let token = format!("Bearer {}", "A".repeat(43));
    assert_eq!(
        status(format!(
            "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: {token}\r\n\r\n"
        )),
        "401",
        "a token no session has"
    );
    assert_eq!(
        status(format!(
            "GET /v1/blobs/XX/YY HTTP/1.1\r\nHost: x\r\nAuthorization: {token}\r\n\r\n"
        )),
        "400"
    );
    assert_eq!(
        status("GET /v2/sync HTTP/1.1\r\nHost: x\r\n\r\n".to_owned()),
        "404"
    );
    // A path that is not text is refused as every other refusal is: an `error` in CBOR.
    let not_text = http(
        port,
        &format!("GET /v1/blobs/%FF%FE/ab HTTP/1.1\r\nHost: x\r\nAuthorization: {token}\r\n\r\n"),
    )
    .unwrap();
    assert!(not_text.starts_with("HTTP/1.1 400"), "{not_text}");
    assert!(
        not_text
            .to_ascii_lowercase()
            .contains("content-type: application/cbor"),
        "{not_text}"
    );
    // A range of two spans, and an upload whose Content-Range does not fit its size.
    assert_eq!(
        status(format!(
            "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: {token}\r\nRange: bytes=0-1,4-5\r\n\r\n"
        )),
        "400"
    );
    assert_eq!(
        status(format!(
            "PUT {path} HTTP/1.1\r\nHost: x\r\nAuthorization: {token}\r\nContent-Range: bytes 5-1/10\r\nContent-Length: 0\r\n\r\n"
        )),
        "400"
    );
    // A WebSocket text message is malformed: an error, then close code 1002.
    let mut socket = connect(port).unwrap();
    if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream.set_nonblocking(false).unwrap();
    }
    let _challenge = socket.read().unwrap();
    socket.send(Message::Text("hello".into())).unwrap();
    let error = socket.read().unwrap();
    assert!(matches!(error, Message::Binary(_)));
    match socket.read() {
        Ok(Message::Close(Some(frame))) => assert_eq!(u16::from(frame.code), 1002),
        other => panic!("a close, not {other:?}"),
    }
    // A client that never finishes its headers is dropped after 10 seconds.
    let mut slow = TcpStream::connect(("127.0.0.1", port)).unwrap();
    slow.write_all(b"GET /v1/health HTTP/1.1\r\n").unwrap();
    slow.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let started = Instant::now();
    let mut buffer = [0; 64];
    let read = slow.read(&mut buffer);
    let dropped = matches!(read, Ok(0))
        || read
            .as_ref()
            .is_err_and(|e| e.kind() != ErrorKind::WouldBlock && e.kind() != ErrorKind::TimedOut);
    let waited = started.elapsed();
    assert!(dropped, "the relay closed the connection: {read:?}");
    assert!(
        waited < Duration::from_secs(19),
        "dropped before the client's timeout"
    );
}
