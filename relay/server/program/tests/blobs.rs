//! Blobs over HTTP with a real session: a blob goes up in parts and comes back by ranges, a
//! body longer than it says and a WebSocket message over 6 MiB are refused, a large upload is
//! cut in 4 MiB parts, one over the largest blob is told the limit, a refusal reaches a client
//! that is still sending its part, and each kind of `DELETE` gets its answer.

mod common;

use std::time::Duration;

use tungstenite::Message;
use tungstenite::stream::MaybeTlsStream;

use common::*;

#[test]
fn a_blob_goes_up_in_parts_and_comes_back_by_ranges() {
    use base64::Engine;
    use sha2::{Digest, Sha256};

    let folder = Folder::new("blobs");
    let port = free_port();
    let _relay = RelayProcess::start(port, &folder.0.join("relay.sqlite3"));
    let (mut socket, token) = logged_in(port);
    let bearer = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
    let blob: Vec<u8> = (0..100u8).collect();
    let address: [u8; 32] = Sha256::digest(&blob).into();
    let hex = |bytes: &[u8]| {
        bytes.iter().fold(String::new(), |mut text, b| {
            use std::fmt::Write as _;
            let _ = write!(text, "{b:02x}");
            text
        })
    };
    let path = format!("/v1/blobs/{}/{}", hex(&SYNC_ID), hex(&address));
    let auth = format!("Host: x\r\nAuthorization: Bearer {bearer}\r\n");
    let put = |range: &str, bytes: &[u8]| {
        let mut request = format!(
            "PUT {path}?snapshot=1 HTTP/1.1\r\n{auth}Content-Range: {range}\r\nContent-Length: {}\r\n\r\n",
            bytes.len()
        )
        .into_bytes();
        request.extend_from_slice(bytes);
        http_bytes(port, &request).unwrap()
    };
    let status = |response: &str| response.split(' ').nth(1).unwrap_or_default().to_owned();
    let get =
        |extra: &str| http(port, &format!("GET {path} HTTP/1.1\r\n{auth}{extra}\r\n")).unwrap();

    assert_eq!(
        status(&http(port, &format!("HEAD {path} HTTP/1.1\r\n{auth}\r\n")).unwrap()),
        "404"
    );
    assert_eq!(status(&put("bytes 0-39/100", &blob[..40])), "202");
    let head = http(port, &format!("HEAD {path} HTTP/1.1\r\n{auth}\r\n")).unwrap();
    assert!(
        head.to_ascii_lowercase()
            .contains("content-range: bytes 0-39/100"),
        "{head}"
    );
    assert!(
        head.to_ascii_lowercase().contains("content-length: 100"),
        "{head}"
    );
    assert_eq!(status(&get("")), "404", "not all there yet");
    // A part that does not start where the stored bytes end is refused.
    assert_eq!(status(&put("bytes 50-99/100", &blob[50..])), "400");
    assert_eq!(status(&put("bytes 40-99/100", &blob[40..])), "200");
    let whole = get("");
    assert_eq!(status(&whole), "200");
    assert!(whole.ends_with(&String::from_utf8_lossy(&blob).into_owned()));
    let span = get("Range: bytes=10-19\r\n");
    assert_eq!(status(&span), "206");
    assert!(
        span.to_ascii_lowercase()
            .contains("content-range: bytes 10-19/100"),
        "{span}"
    );
    let open = get("Range: bytes=90-\r\n");
    assert!(
        open.to_ascii_lowercase()
            .contains("content-range: bytes 90-99/100"),
        "{open}"
    );
    let past = get("Range: bytes=95-500\r\n");
    assert!(
        past.to_ascii_lowercase()
            .contains("content-range: bytes 95-99/100"),
        "{past}"
    );
    assert_eq!(status(&get("Range: bytes=100-\r\n")), "416");
    // A body longer than its Content-Range says is refused, and stores nothing new.
    let other: Vec<u8> = vec![7; 20];
    let other_address: [u8; 32] = Sha256::digest(&other).into();
    let other_path = format!("/v1/blobs/{}/{}", hex(&SYNC_ID), hex(&other_address));
    let mut long = format!(
        "PUT {other_path} HTTP/1.1\r\n{auth}Content-Range: bytes 0-9/20\r\nContent-Length: 20\r\n\r\n"
    )
    .into_bytes();
    long.extend_from_slice(&other);
    assert_eq!(status(&http_bytes(port, &long).unwrap()), "400");
    // A WebSocket message over 6 MiB: `tooLarge`, then close code 1009.
    assert_eq!(close_code_after_a_huge_message(&mut socket), Some(1009));
}

/// Sends a WebSocket message over 6 MiB and reads until the close; its code. The relay closes
/// while the client may still be sending the rest, so the close can come as a reset instead.
fn close_code_after_a_huge_message(
    socket: &mut tungstenite::WebSocket<MaybeTlsStream<std::net::TcpStream>>,
) -> Option<u16> {
    if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
    }
    let huge = vec![0; (6 << 20) + 1];
    let _ = socket.send(Message::Binary(huge.into()));
    loop {
        match socket.read() {
            Ok(Message::Close(frame)) => break frame.map(|f| u16::from(f.code)),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                break Some(1009);
            }
            // The same reset, as the WebSocket library names it when the stream ends unclosed.
            Err(tungstenite::Error::Protocol(
                tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
            )) => break Some(1009),
            Err(e) => panic!("{e}"),
        }
    }
}

/// A blob over the relay's largest is refused with the limit, and a 9 MiB body is stored in
/// parts of exactly 4 MiB, 4 MiB and 1 MiB, the hash carried from part to part.
#[test]
fn a_large_upload_is_cut_in_parts_and_one_too_large_is_told_the_limit() {
    use base64::Engine;
    use sha2::{Digest, Sha256};

    let folder = Folder::new("large");
    let port = free_port();
    let _relay = RelayProcess::start(port, &folder.0.join("relay.sqlite3"));
    let (_socket, token) = logged_in(port);
    let bearer = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
    let hex = |bytes: &[u8]| {
        bytes.iter().fold(String::new(), |mut text, b| {
            use std::fmt::Write as _;
            let _ = write!(text, "{b:02x}");
            text
        })
    };
    let auth = format!("Host: x\r\nAuthorization: Bearer {bearer}\r\n");
    let status = |response: &str| response.split(' ').nth(1).unwrap_or_default().to_owned();
    let path = format!("/v1/blobs/{}/{}", hex(&SYNC_ID), "ab".repeat(32));
    let put = |range: &str, bytes: &[u8]| {
        let mut request = format!(
            "PUT {path} HTTP/1.1\r\n{auth}Content-Range: {range}\r\nContent-Length: {}\r\n\r\n",
            bytes.len()
        )
        .into_bytes();
        request.extend_from_slice(bytes);
        http_bytes(port, &request).unwrap()
    };
    // A blob over the relay's largest is refused with the limit (1 GiB by default).
    let too_large = put("bytes 0-0/2000000000", &[0]);
    assert_eq!(status(&too_large), "413");
    let refusal = cairndb_sync::protocol::Message::new(
        0,
        cairndb_sync::protocol::Body::Error {
            code: 20,
            value: cairndb_sync::protocol::Value::Uint(1 << 30),
        },
    )
    .encode();
    assert!(too_large.ends_with(&*String::from_utf8_lossy(&refusal)));
    // 9 MiB in one request is stored in parts of exactly 4 MiB, 4 MiB and 1 MiB, the hash
    // carried from part to part.
    let big: Vec<u8> = (0..=250u8).cycle().take(9 << 20).collect();
    let big_address: [u8; 32] = Sha256::digest(&big).into();
    let big_path = format!("/v1/blobs/{}/{}", hex(&SYNC_ID), hex(&big_address));
    let mut request = format!(
        "PUT {big_path} HTTP/1.1\r\n{auth}Content-Length: {}\r\n\r\n",
        big.len()
    )
    .into_bytes();
    request.extend_from_slice(&big);
    assert_eq!(status(&http_bytes(port, &request).unwrap()), "200");
    let tail = http(
        port,
        &format!("GET {big_path} HTTP/1.1\r\n{auth}Range: bytes=8388600-\r\n\r\n"),
    )
    .unwrap();
    assert!(
        tail.to_ascii_lowercase()
            .contains("content-range: bytes 8388600-9437183/9437184"),
        "{tail}"
    );
}

/// A `DELETE` is answered 204 when the blob goes at once (an upload not whole, or snapshot
/// content its uploader drops), 202 when whole attachment content is only marked for after the
/// grace period, which the relay goes on serving, and 404 for a blob it does not hold
/// (`spec/sync.md` section 4.1).
#[test]
fn a_delete_is_answered_by_what_the_relay_does() {
    use base64::Engine;
    use sha2::{Digest, Sha256};

    let folder = Folder::new("deletes");
    let port = free_port();
    let _relay = RelayProcess::start(port, &folder.0.join("relay.sqlite3"));
    let (_socket, token) = logged_in(port);
    let bearer = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
    let hex = |bytes: &[u8]| {
        bytes.iter().fold(String::new(), |mut text, b| {
            use std::fmt::Write as _;
            let _ = write!(text, "{b:02x}");
            text
        })
    };
    let auth = format!("Host: x\r\nAuthorization: Bearer {bearer}\r\n");
    let status = |response: &str| response.split(' ').nth(1).unwrap_or_default().to_owned();
    let path = |blob: &[u8]| {
        let address: [u8; 32] = Sha256::digest(blob).into();
        format!("/v1/blobs/{}/{}", hex(&SYNC_ID), hex(&address))
    };
    let put = |blob: &[u8], query: &str, bytes: usize| {
        let mut request = format!(
            "PUT {}{query} HTTP/1.1\r\n{auth}Content-Range: bytes 0-{}/{}\r\nContent-Length: {bytes}\r\n\r\n",
            path(blob),
            bytes - 1,
            blob.len()
        )
        .into_bytes();
        request.extend_from_slice(&blob[..bytes]);
        status(&http_bytes(port, &request).unwrap())
    };
    let ask = |method: &str, blob: &[u8]| {
        status(
            &http(
                port,
                &format!("{method} {} HTTP/1.1\r\n{auth}\r\n", path(blob)),
            )
            .unwrap(),
        )
    };

    // Whole attachment content: marked, and still served.
    let attachment: Vec<u8> = (0..100u8).collect();
    assert_eq!(put(&attachment, "", 100), "200");
    assert_eq!(ask("DELETE", &attachment), "202");
    assert_eq!(ask("HEAD", &attachment), "200");
    assert_eq!(ask("GET", &attachment), "200");
    // An upload not whole: gone at once.
    let unfinished: Vec<u8> = (100..200u8).collect();
    assert_eq!(put(&unfinished, "", 40), "202");
    assert_eq!(ask("DELETE", &unfinished), "204");
    assert_eq!(ask("HEAD", &unfinished), "404");
    // Snapshot content no stored header names, dropped by its uploader: gone at once.
    let snapshot: Vec<u8> = (50..150u8).collect();
    assert_eq!(put(&snapshot, "?snapshot=1", 100), "200");
    assert_eq!(ask("DELETE", &snapshot), "204");
    assert_eq!(ask("HEAD", &snapshot), "404");
    // A blob the relay does not hold.
    assert_eq!(ask("DELETE", &unfinished), "404");
}

/// Uploads that stall hold none of the memory WebSocket messages take: with the least buffer,
/// six uploads that each send most of a 4 MiB part and then stop do not delay a request on the
/// WebSocket. An upload refused, or one to a blob already whole, is answered before any of its
/// body is sent.
#[test]
fn stalled_uploads_do_not_hold_up_the_websocket() {
    use base64::Engine;
    use cairndb_sync::protocol::{Body as Wire, Message as WireMessage};
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::time::Instant;

    let folder = Folder::new("stalled");
    let port = free_port();
    let least = ("CAIRNDB_RELAY_BUFFER_BYTES", "20971520");
    let header = ("CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER", "X-Forwarded-For");
    let _relay = RelayProcess::start_with(port, &folder.0.join("relay.sqlite3"), &[least, header]);
    let (mut socket, token, keys) = logged_in_as_a(port);
    // A session token has two transfers in flight at most: three sessions of the same device.
    let tokens = [
        token,
        log_in_again(port, &keys).1,
        log_in_again(port, &keys).1,
    ];
    let hex = |bytes: &[u8]| {
        bytes.iter().fold(String::new(), |mut text, b| {
            use std::fmt::Write as _;
            let _ = write!(text, "{b:02x}");
            text
        })
    };
    let head = |token: &[u8; 32], address: &str, size: usize| {
        let bearer = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
        format!(
            "PUT /v1/blobs/{}/{address} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {bearer}\r\n\
             Content-Length: {size}\r\n\r\n",
            hex(&SYNC_ID)
        )
    };
    let status = |response: &str| response.split(' ').nth(1).unwrap_or_default().to_owned();
    let blob = b"a whole blob".to_vec();
    let address = hex(&Sha256::digest(&blob));
    let mut whole = head(&tokens[0], &address, blob.len()).into_bytes();
    whole.extend_from_slice(&blob);
    assert_eq!(status(&http_bytes(port, &whole).unwrap()), "200");

    let mut stalled = Vec::new();
    for n in 0..6u8 {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let address = format!("{n:02x}").repeat(32);
        // Each from an address of its own, which may have one transfer with this little memory.
        let head = head(&tokens[usize::from(n / 2)], &address, 4 << 20).replace(
            "Host: x",
            &format!("Host: x\r\nX-Forwarded-For: 192.0.2.{}", n + 1),
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&vec![n; (4 << 20) - 1024]).unwrap();
        stalled.push(stream);
    }
    // The relay has read what it could of them.
    std::thread::sleep(Duration::from_secs(1));
    if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
    }
    let asked = Instant::now();
    socket
        .send(Message::Binary(
            WireMessage::new(7, Wire::Ping).encode().into(),
        ))
        .unwrap();
    let Message::Binary(reply) = socket.read().unwrap() else {
        panic!("a reply")
    };
    assert_eq!(WireMessage::decode(&reply).unwrap().body, Wire::Pong);
    assert!(
        asked.elapsed() < Duration::from_secs(5),
        "the request waited {:?}",
        asked.elapsed()
    );

    // Refused, or already whole: answered on the headers alone, while the uploads still stall.
    let too_large = http(port, &head(&tokens[0], &"ab".repeat(32), 2_000_000_000)).unwrap();
    assert_eq!(status(&too_large), "413", "{too_large}");
    let again = http(port, &head(&tokens[0], &address, 1 << 30)).unwrap();
    assert_eq!(status(&again), "200", "{again}");
    drop(stalled);
}

/// A client that sends a whole part before it reads the answer, as devices do, gets the relay's
/// refusal every time, not a broken connection: over the quota (507) and over the largest blob
/// (413), each known from the headers alone. A PUT to a blob already whole gets its 200 too.
#[test]
fn a_refusal_reaches_a_client_that_is_still_sending_its_part() {
    use base64::Engine;
    use sha2::{Digest, Sha256};

    const PART: usize = 1 << 20;
    let folder = Folder::new("refusals");
    let port = free_port();
    let quota = ("CAIRNDB_RELAY_QUOTA_BYTES", "1000");
    let _relay = RelayProcess::start_with(port, &folder.0.join("relay.sqlite3"), &[quota]);
    let (_socket, token) = logged_in(port);
    let bearer = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
    let hex = |bytes: &[u8]| {
        bytes.iter().fold(String::new(), |mut text, b| {
            use std::fmt::Write as _;
            let _ = write!(text, "{b:02x}");
            text
        })
    };
    // The answer's status; `None` when the request could not be written or no answer came. The
    // second half of the body follows the first after `pause`.
    let put = |address: &str, range: &str, bytes: &[u8], pause: Duration| {
        let mut request = format!(
            "PUT /v1/blobs/{}/{address} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {bearer}\r\n\
             {range}Content-Length: {}\r\n\r\n",
            hex(&SYNC_ID),
            bytes.len()
        )
        .into_bytes();
        let (first, rest) = bytes.split_at(bytes.len() / 2);
        request.extend_from_slice(first);
        let answer = if pause.is_zero() {
            request.extend_from_slice(rest);
            http_bytes(port, &request)?
        } else {
            http_pieces(port, &[&request, rest], pause)?
        };
        answer.split(' ').nth(1).map(str::to_owned)
    };
    let small = b"whole";
    let whole = hex(&Sha256::digest(small));
    assert_eq!(
        put(&whole, "", small, Duration::ZERO).as_deref(),
        Some("200")
    );

    let body = vec![7; PART];
    let other = "ab".repeat(32);
    let too_large = "Content-Range: bytes 0-1048575/2000000000\r\n";
    let (at_once, apart) = (Duration::ZERO, Duration::from_millis(50));
    for (address, range, pause, times, expected) in [
        (&other, "", apart, 10, "507"),
        (&other, too_large, apart, 10, "413"),
        (&whole, "", apart, 10, "200"),
        (&other, "", at_once, 50, "507"),
        (&other, too_large, at_once, 50, "413"),
    ] {
        let lost: Vec<_> = (0..times)
            .map(|_| put(address, range, &body, pause))
            .filter(|status| status.as_deref() != Some(expected))
            .collect();
        assert!(
            lost.is_empty(),
            "{} of {times} did not get {expected}: {lost:?}",
            lost.len()
        );
    }
}

/// While less than half of the memory for transfers is free, a download answers 1 MiB at a time,
/// and says so; and an address with a quarter of that memory in use, or one transfer if that is
/// more, gets no other.
#[test]
fn downloads_are_shorter_and_addresses_limited_while_memory_is_short() {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    use std::io::Write;

    let folder = Folder::new("short-memory");
    let port = free_port();
    // Transfers have 8 MiB of it, so an address has one at a time.
    let _relay = RelayProcess::start_with(
        port,
        &folder.0.join("relay.sqlite3"),
        &[
            ("CAIRNDB_RELAY_BUFFER_BYTES", "20971520"),
            ("CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER", "X-Forwarded-For"),
        ],
    );
    // A token has two transfers at most: the uploads use one token, the downloads another.
    let (_socket, token, keys) = logged_in_as_a(port);
    let (_other, downloads) = log_in_again(port, &keys);
    let hex = |bytes: &[u8]| {
        bytes.iter().fold(String::new(), |mut text, b| {
            let _ = write!(text, "{b:02x}");
            text
        })
    };
    let head = |method: &str, address: &str, from: u8, more: &str| {
        let token = if method == "GET" { downloads } else { token };
        let bearer = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
        format!(
            "{method} /v1/blobs/{}/{address} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {bearer}\r\n\
             X-Forwarded-For: 192.0.2.{from}\r\n{more}\r\n",
            hex(&SYNC_ID)
        )
    };
    let blob = vec![b'b'; 3 << 20];
    let address = hex(&Sha256::digest(&blob));
    let length = format!("Content-Length: {}\r\n", blob.len());
    let mut put = head("PUT", &address, 1, &length).into_bytes();
    put.extend_from_slice(&blob);
    assert!(http_bytes(port, &put).unwrap().starts_with("HTTP/1.1 200"));
    let get = |from| http(port, &head("GET", &address, from, "")).unwrap();
    assert!(get(1).starts_with("HTTP/1.1 200"), "whole: memory is free");

    // Two uploads that stall hold more than half of the memory, for 10 seconds.
    let mut stalled = Vec::new();
    for (from, size) in [(2, 4 << 20), (3, 1 << 20)] {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let length = format!("Content-Length: {size}\r\n");
        let head = head("PUT", &hex(&[from; 32]), from, &length);
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&vec![0; size - 1024]).unwrap();
        stalled.push(stream);
    }
    std::thread::sleep(Duration::from_millis(500));
    let cut = get(1);
    let cut = cut.split("\r\n\r\n").next().unwrap().to_ascii_lowercase();
    assert!(cut.starts_with("http/1.1 206"), "{cut}");
    assert!(
        cut.contains("content-range: bytes 0-1048575/3145728"),
        "{cut}"
    );
    let limited = get(2);
    assert!(limited.starts_with("HTTP/1.1 429"), "one at a time");
    drop(stalled);
}
