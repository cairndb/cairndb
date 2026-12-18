//! The program's own limits: connections overall and per client address, requests per
//! address with and without a trusted proxy, and requests waiting on a WebSocket.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use tungstenite::Message;
use tungstenite::stream::MaybeTlsStream;

use common::*;

/// Connections are limited, overall and per client address: past the overall limit the relay
/// accepts no more until one closes; past 32 from one address it closes the newcomer at once.
#[test]
fn connections_are_limited_overall_and_per_address() {
    let folder = Folder::new("connections");
    let port = free_port();
    let _relay = RelayProcess::start_with(
        port,
        &folder.0.join("relay.sqlite3"),
        &[("CAIRNDB_RELAY_MAX_CONNECTIONS", "40")],
    );
    let health = "GET /v1/health HTTP/1.1\r\nHost: x\r\n\r\n";
    // The start's own health checks have closed.
    std::thread::sleep(Duration::from_millis(300));
    let answers = |stream: &mut TcpStream, wait: u64| {
        stream
            .set_read_timeout(Some(Duration::from_millis(wait)))
            .unwrap();
        let _ = stream.write_all(health.as_bytes());
        let mut buffer = [0; 256];
        matches!(stream.read(&mut buffer), Ok(n) if n > 0)
    };
    // 32 from this address are served; the 33rd is closed without an answer.
    let mut held: Vec<TcpStream> = (0..32)
        .map(|_| TcpStream::connect(("127.0.0.1", port)).unwrap())
        .collect();
    for stream in &mut held {
        assert!(answers(stream, 10_000));
    }
    let mut extra = TcpStream::connect(("127.0.0.1", port)).unwrap();
    assert!(!answers(&mut extra, 10_000), "the 33rd is closed");
    held.pop();
    std::thread::sleep(Duration::from_millis(200));
    let mut again = TcpStream::connect(("127.0.0.1", port)).unwrap();
    assert!(
        answers(&mut again, 10_000),
        "a closed connection frees its place"
    );
    drop((held, again));

    // The overall limit, from a relay that allows two at once: the third waits to be accepted.
    let port = free_port();
    let _small = RelayProcess::start_with(
        port,
        &folder.0.join("small.sqlite3"),
        &[("CAIRNDB_RELAY_MAX_CONNECTIONS", "2")],
    );
    let mut first = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut second = TcpStream::connect(("127.0.0.1", port)).unwrap();
    assert!(answers(&mut first, 10_000) && answers(&mut second, 10_000));
    let mut third = TcpStream::connect(("127.0.0.1", port)).unwrap();
    assert!(
        !answers(&mut third, 1_000),
        "not accepted while two are open"
    );
    drop(first);
    let mut buffer = [0; 256];
    third
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    assert!(
        matches!(third.read(&mut buffer), Ok(n) if n > 0),
        "accepted once one closed"
    );
}

/// A WebSocket keeps its places in both connection limits while it is open, after its HTTP
/// connection has ended.
#[test]
fn websockets_count_in_both_connection_limits() {
    let folder = Folder::new("websockets");
    let health = "GET /v1/health HTTP/1.1\r\nHost: x\r\n\r\n";
    let answers = |port: u16, wait: u64| {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(wait)))
            .unwrap();
        let _ = stream.write_all(health.as_bytes());
        let mut buffer = [0; 256];
        matches!(stream.read(&mut buffer), Ok(n) if n > 0)
    };
    // Three per address: a fourth WebSocket is refused, until one closes.
    let port = free_port();
    let _relay = RelayProcess::start_with(
        port,
        &folder.0.join("address.sqlite3"),
        &[("CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS", "3")],
    );
    std::thread::sleep(Duration::from_millis(300));
    let mut open: Vec<_> = (0..3).map(|_| connect(port).expect("open")).collect();
    assert!(connect(port).is_none(), "a fourth from the address");
    assert!(!answers(port, 2_000), "nor a plain request");
    drop(open.pop());
    std::thread::sleep(Duration::from_millis(300));
    assert!(connect(port).is_some(), "a closed one frees its place");
    drop(open);

    // Two overall: a third connection is not accepted while two WebSockets are open.
    let port = free_port();
    let _small = RelayProcess::start_with(
        port,
        &folder.0.join("overall.sqlite3"),
        &[("CAIRNDB_RELAY_MAX_CONNECTIONS", "2")],
    );
    std::thread::sleep(Duration::from_millis(300));
    let mut open: Vec<_> = (0..2).map(|_| connect(port).expect("open")).collect();
    assert!(!answers(port, 1_000), "not accepted while two are open");
    drop(open.pop());
    std::thread::sleep(Duration::from_millis(300));
    assert!(answers(port, 10_000), "accepted once one closed");
}

/// Requests are counted per client address, which is read from the header only on a
/// connection from a trusted proxy.
#[test]
fn requests_per_address_count_by_the_proxy_header_only_from_trusted_proxies() {
    let folder = Folder::new("proxies");
    let header = ("CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER", "X-Forwarded-For");
    let request = |forwarded: &str| {
        format!("GET /v1/health HTTP/1.1\r\nHost: x\r\nX-Forwarded-For: {forwarded}\r\n\r\n")
    };
    let status = |port, forwarded: &str| {
        let response = http(port, &request(forwarded)).expect("an answer");
        response.split(' ').nth(1).unwrap_or_default().to_owned()
    };
    // Loopback is trusted by default: each forwarded address has its own 200 at once.
    let port = free_port();
    let _relay = RelayProcess::start_with(port, &folder.0.join("trusted.sqlite3"), &[header]);
    // A burst of 200, refilled at 20 a second while the requests go out.
    let until_limited = |port, forwarded: &dyn Fn(usize) -> String| {
        (0..400)
            .find(|n| status(port, &forwarded(*n)) == "429")
            .expect("limited")
    };
    let served = until_limited(port, &|_| "203.0.113.1, 192.0.2.1".to_owned());
    assert!((200..260).contains(&served), "{served}");
    let limited = http(port, &request("192.0.2.1")).unwrap();
    assert!(limited.starts_with("HTTP/1.1 429"), "{limited}");
    assert!(limited.to_ascii_lowercase().contains("application/cbor"));
    assert_eq!(status(port, "192.0.2.2"), "200", "another address");
    // A value with a port counts by its address; a request with no header (the proxy's own
    // health check) counts as the proxy.
    assert_eq!(status(port, "[2001:db8::1]:443"), "200");
    let missing = http(port, "GET /v1/health HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    assert!(missing.starts_with("HTTP/1.1 200"), "{missing}");
    assert_eq!(status(port, "not an address"), "400");

    // When only another host is trusted, the header is ignored: all count as this address.
    let port = free_port();
    let _relay = RelayProcess::start_with(
        port,
        &folder.0.join("untrusted.sqlite3"),
        &[header, ("CAIRNDB_RELAY_TRUSTED_PROXIES", "10.0.0.1")],
    );
    let served = until_limited(port, &|n| format!("192.0.2.{}", n % 250));
    assert!((190..260).contains(&served), "{served}");
}

/// More than 32 requests sent at once on a WebSocket are all answered, in order: past 32, the
/// relay reads no more until it has written a reply.
#[test]
fn many_requests_sent_at_once_are_all_answered_in_order() {
    use cairndb_sync::protocol::{Body as Wire, Message as WireMessage};

    let folder = Folder::new("pipelined");
    let port = free_port();
    let _relay = RelayProcess::start(port, &folder.0.join("relay.sqlite3"));
    let mut socket = connect(port).unwrap();
    if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream.set_nonblocking(false).unwrap();
    }
    let _challenge = socket.read().unwrap();
    for id in 1..=200 {
        socket
            .write(Message::Binary(
                WireMessage::new(id, Wire::Ping).encode().into(),
            ))
            .unwrap();
    }
    socket.flush().unwrap();
    for id in 1..=200 {
        let Message::Binary(bytes) = socket.read().unwrap() else {
            panic!("a reply");
        };
        let reply = WireMessage::decode(&bytes).unwrap();
        assert_eq!((reply.request_id, reply.body), (id, Wire::Pong));
    }
}
