//! The program's own limits: connections overall and per client address, requests per
//! address with and without a trusted proxy, requests waiting on a WebSocket, a large message
//! before a login, and replies that a client does not read.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use tungstenite::Message;
use tungstenite::stream::MaybeTlsStream;

use common::batches::*;
use common::*;

/// Connections are limited, overall and per client address: past the overall limit the relay
/// answers only its health check until one closes; past 32 from one
/// address it closes the newcomer at once.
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

    // The overall limit, from a relay that allows two at once.
    let port = free_port();
    let _small = RelayProcess::start_with(
        port,
        &folder.0.join("small.sqlite3"),
        &[("CAIRNDB_RELAY_MAX_CONNECTIONS", "2")],
    );
    std::thread::sleep(Duration::from_millis(300));
    let mut first = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut second = TcpStream::connect(("127.0.0.1", port)).unwrap();
    // Twice: one past the limit is answered once, then closed.
    for stream in [&mut first, &mut second] {
        assert!(answers(stream, 10_000) && answers(stream, 10_000));
    }
    let answer = |request: &str| {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = Vec::new();
        // The answer ends with the connection.
        let _ = stream.read_to_end(&mut answer);
        String::from_utf8_lossy(&answer).into_owned()
    };
    for _ in 0..40 {
        let healthy = answer(health);
        assert!(healthy.starts_with("HTTP/1.1 200") && healthy.ends_with("ok"));
    }
    let refused = answer("GET /v1/blobs/00/00 HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(refused.starts_with("HTTP/1.1 503"), "{refused}");
    let no_body = answer("HEAD /v1/health HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(no_body.starts_with("HTTP/1.1 200") && no_body.ends_with("\r\n\r\n"));
    // A device with a long app token hears that the relay is full, not that its request is wrong.
    let token = "a".repeat(8 << 10);
    let refused = answer(&format!(
        "GET /v1/sync HTTP/1.1\r\nHost: x\r\ncairndb-app-token: {token}\r\n\r\n"
    ));
    assert!(refused.starts_with("HTTP/1.1 503"), "{refused}");
    // Clients that say nothing hold the health check up for 5 seconds at most, and are
    // not counted once one of the two closes.
    let opened = Instant::now();
    let silent: Vec<_> = (0..16)
        .map(|_| TcpStream::connect(("127.0.0.1", port)).unwrap())
        .collect();
    assert!(answer(health).ends_with("ok"));
    let waited = opened.elapsed();
    assert!(
        (Duration::from_millis(1_500)..Duration::from_secs(7)).contains(&waited),
        "{waited:?}"
    );
    drop((first, silent));
    std::thread::sleep(Duration::from_millis(300));
    let mut third = TcpStream::connect(("127.0.0.1", port)).unwrap();
    assert!(
        answers(&mut third, 10_000) && answers(&mut third, 10_000),
        "served as any other once one closed"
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
    assert!(connect(port).is_none(), "refused while two are open");
    assert!(answers(port, 1_000), "but the health check is answered");
    drop(open.pop());
    std::thread::sleep(Duration::from_millis(300));
    assert!(connect(port).is_some(), "served once one closed");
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
    let mut id = 1;
    while id <= 200 {
        let Message::Binary(bytes) = socket.read().unwrap() else {
            panic!("a reply");
        };
        let reply = WireMessage::decode(&bytes).unwrap();
        // A relay may ask whether what it sent was read.
        if reply.body != Wire::Ping {
            assert_eq!((reply.request_id, reply.body), (id, Wire::Pong));
            id += 1;
        }
    }
}

/// Before a login, a message over 256 KiB is refused with `tooLarge` and that limit, then code
/// 1009, once the relay has read a little over 256 KiB of it, not the whole: a 6 MiB message
/// sent in pieces is refused long before it has all been sent. After a login, a message of
/// 1 MiB is read whole.
#[test]
fn a_large_message_before_a_login_is_refused_before_it_is_all_read() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use cairndb_sync::protocol::{Body as Wire, ErrorCode, Message as WireMessage, Value};

    /// The message's length.
    const LENGTH: usize = 6 << 20;

    let folder = Folder::new("before-login");
    let port = free_port();
    let _relay = RelayProcess::start(port, &folder.0.join("relay.sqlite3"));
    let mut socket = connect(port).unwrap();
    let MaybeTlsStream::Plain(stream) = socket.get_ref() else {
        panic!("a plain connection");
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let _challenge = socket.read().unwrap();

    // One binary frame of 6 MiB, masked with a zero key as a client must, its bytes sent 16 KiB
    // at a time.
    let sent = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let writing = {
        let (sent, stop) = (sent.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut head = vec![0x82, 0x80 | 127];
            head.extend_from_slice(&(LENGTH as u64).to_be_bytes());
            head.extend_from_slice(&[0; 4]);
            writer.write_all(&head).unwrap();
            let piece = [0; 16 << 10];
            while sent.load(Ordering::Relaxed) < LENGTH && !stop.load(Ordering::Relaxed) {
                if writer.write_all(&piece).is_err() {
                    break;
                }
                sent.fetch_add(piece.len(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    let reply = loop {
        match socket.read() {
            Ok(Message::Binary(bytes)) => break bytes,
            Ok(_) => {}
            Err(error) => panic!("no refusal: {error}"),
        }
    };
    let sent_by_then = sent.load(Ordering::Relaxed);
    stop.store(true, Ordering::Relaxed);
    let refusal = Wire::Error {
        code: ErrorCode::TooLarge.code(),
        value: Value::Uint(256 << 10),
    };
    assert_eq!(WireMessage::decode(&reply).unwrap().body, refusal);
    // Without the limit on reading, the relay would answer only once all 6 MiB had come.
    assert!(
        sent_by_then < 2 << 20,
        "refused only after {sent_by_then} bytes were sent"
    );
    let code = loop {
        match socket.read() {
            Ok(Message::Close(frame)) => break frame.map(|f| u16::from(f.code)),
            Ok(_) => {}
            // The relay closes while the client may still be sending: a reset instead.
            Err(_) => break Some(1009),
        }
    };
    assert_eq!(code, Some(1009));
    writing.join().unwrap();

    // After a login, the limit is gone: a message of 1 MiB is read and answered as any other,
    // not refused for its size.
    let (mut socket, _token) = logged_in(port);
    socket
        .send(Message::Binary(vec![0; 1 << 20].into()))
        .unwrap();
    let reply = loop {
        match socket.read().unwrap() {
            Message::Binary(bytes) => break bytes,
            Message::Close(frame) => panic!("closed: {frame:?}"),
            _ => {}
        }
    };
    let body = WireMessage::decode(&reply).unwrap().body;
    assert!(
        !matches!(body, Wire::Error { code, .. } if code == ErrorCode::TooLarge.code()),
        "{body:?}"
    );
}

/// A client that asks for much and reads none of it does not hold up other clients: with the
/// least buffer, 100 `fetchBatches` of 4 MiB each on one WebSocket, none of the replies read,
/// delay neither a large message nor a `ping` on others. Once the client does read, slowly at
/// first, every one of its requests has its batches, in order: none was refused or lost.
#[test]
fn replies_not_read_do_not_hold_up_other_clients() {
    use cairndb_sync::protocol::{Body as Wire, Message as WireMessage};

    const FETCHES: u32 = 100;

    let folder = Folder::new("unread-replies");
    let port = free_port();
    let least = ("CAIRNDB_RELAY_BUFFER_BYTES", "20971520");
    let _relay = RelayProcess::start_with(port, &folder.0.join("relay.sqlite3"), &[least]);
    let (mut slow, _token, keys) = logged_in_as_a(port);
    store_batches(&mut slow);
    let (mut large, _token) = log_in_again(port, &keys);
    let (mut small, _token) = log_in_again(port, &keys);
    for socket in [&slow, &large, &small] {
        if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
            stream
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
        }
    }

    ask_for_batches(&mut slow, FETCHES);
    // The relay has made the replies it could, and the network holds what it can of them.
    std::thread::sleep(Duration::from_secs(2));

    // A message of 5 MiB (of no use: its batch is malformed), then a ping on another WebSocket,
    // which would wait behind it for memory.
    let asked = Instant::now();
    let put = Wire::PutBatches {
        sync_id: SYNC_ID,
        batches: vec![vec![0; 5 << 20]],
    };
    large
        .send(Message::Binary(WireMessage::new(7, put).encode().into()))
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(request(&mut small, 8, Wire::Ping), Wire::Pong);
    let ping = asked.elapsed();
    let Message::Binary(reply) = large.read().unwrap() else {
        panic!("a reply")
    };
    assert_eq!(WireMessage::decode(&reply).unwrap().request_id, 7);
    let put = asked.elapsed();
    assert!(
        ping < Duration::from_secs(5) && put < Duration::from_secs(5),
        "the ping waited {ping:?}, the large message {put:?}"
    );

    for id in 1..=FETCHES {
        if id <= 5 {
            std::thread::sleep(Duration::from_millis(200));
        }
        let Message::Binary(bytes) = slow.read().unwrap() else {
            panic!("a reply")
        };
        let reply = WireMessage::decode(&bytes).unwrap();
        assert_eq!(reply.request_id, id);
        let Wire::Batches { batches, more, .. } = reply.body else {
            panic!("batches, not {:?}", reply.body)
        };
        assert_eq!((batches.len(), more), (4, true));
    }
}

/// One address does not use up the memory for replies: while it holds all it may on four
/// connections that read nothing, a client at another address gets its batches at once, each
/// time.
#[test]
fn replies_not_read_at_one_address_leave_memory_for_another() {
    use cairndb_sync::protocol::Body as Wire;
    use tungstenite::client::IntoClientRequest;

    let folder = Folder::new("unread-address");
    let port = free_port();
    // The replies have 16 MiB of it: four of 4 MiB and a little do not fit.
    let _relay = RelayProcess::start_with(
        port,
        &folder.0.join("relay.sqlite3"),
        &[
            ("CAIRNDB_RELAY_BUFFER_BYTES", "67108864"),
            ("CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER", "X-Forwarded-For"),
        ],
    );
    let (mut first, _token, keys) = logged_in_as_a(port);
    store_batches(&mut first);
    let from = |address: &str| {
        let mut request = format!("ws://127.0.0.1:{port}/v1/sync")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("X-Forwarded-For", address.parse().unwrap());
        let (socket, _) = tungstenite::connect(request).unwrap();
        log_in_on(socket, port, &keys).0
    };
    let mut slow: Vec<_> = (0..4).map(|_| from("192.0.2.1")).collect();
    let mut other = from("192.0.2.2");
    for socket in &mut slow {
        ask_for_batches(socket, 100);
    }
    std::thread::sleep(Duration::from_secs(2));

    let asked = Instant::now();
    for id in 10..15 {
        let reply = request(&mut other, id, fetch());
        assert!(
            matches!(&reply, Wire::Batches { batches, .. } if batches.len() == 4),
            "{reply:?}"
        );
    }
    let waited = asked.elapsed();
    assert!(waited < Duration::from_secs(10), "waited {waited:?}");
    drop(slow);
}
