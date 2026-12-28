//! Rules that a client must find the same at every server of the relay: how a blob request's path
//! and range are read, how many transfers a session may have, wrong account keys counted against
//! their address, a refused request that resets no limit, and numbers past 2^53 kept exactly.

mod common;

use std::io::Write;
use std::net::TcpStream;

use base64::Engine;
use cairndb_sync::protocol::{Body, ErrorCode, Value};
use common::attachments::hex;
use common::*;
use sha2::{Digest, Sha256};

fn status(response: &str) -> u16 {
    response
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or_else(|| panic!("no status: {response}"))
}

fn path_of(blob: &[u8]) -> String {
    format!("/v1/blobs/{}/{}", hex(&SYNC_ID), hex(&Sha256::digest(blob)))
}

fn authorized(token: &[u8; 32]) -> String {
    let bearer = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
    format!("Host: x\r\nAuthorization: Bearer {bearer}\r\n")
}

#[test]
fn paths_and_ranges_of_blobs_are_read_strictly() {
    let folder = Folder::new("rules-blobs");
    let port = free_port();
    let _relay = RelayProcess::start(port, &folder.0.join("relay.sqlite3"));
    let (_socket, token) = logged_in(port);
    let auth = authorized(&token);
    let ask = |method: &str, path: &str, extra: &str| {
        http(
            port,
            &format!("{method} {path} HTTP/1.1\r\n{auth}{extra}\r\n"),
        )
        .unwrap()
    };
    let empty = path_of(b"");
    assert_eq!(status(&ask("PUT", &empty, "Content-Length: 0\r\n")), 200);
    let whole = ask("GET", &empty, "Range: bytes=0-\r\n");
    assert_eq!(status(&whole), 200, "{whole}");
    assert!(whole.ends_with("\r\n\r\n"), "no byte: {whole}");
    assert_eq!(status(&ask("GET", &empty, "Range: bytes=5-2\r\n")), 400);
    assert_eq!(status(&ask("GET", &empty, "Range: items=0-\r\n")), 400);
    let mut request = format!(
        "PUT {} HTTP/1.1\r\n{auth}Content-Length: 3\r\n\r\n",
        path_of(b"abc")
    )
    .into_bytes();
    request.extend(b"abc");
    assert_eq!(status(&http_bytes(port, &request).unwrap()), 200);
    assert_eq!(status(&ask("GET", &path_of(b"abc"), "")), 200);
    // All of it, but asked for as a range.
    let ranged = ask("GET", &path_of(b"abc"), "Range: bytes=0-2\r\n");
    assert_eq!(status(&ranged), 206, "{ranged}");
    assert!(ranged.to_lowercase().contains("content-range: bytes 0-2/3"));
    assert!(ranged.ends_with("abc"), "{ranged}");
    let upper = format!("/v1/blobs/{}/{}", hex(&SYNC_ID), "AB".repeat(32));
    assert_eq!(status(&ask("GET", &upper, "")), 400);
    assert_eq!(status(&ask("GET", &upper.to_lowercase(), "")), 404);
}

/// Two uploads that send slowly leave no room for a third of the same session, until one ends.
#[test]
fn a_session_has_two_transfers_at_once() {
    let folder = Folder::new("rules-transfers");
    let port = free_port();
    let _relay = RelayProcess::start(port, &folder.0.join("relay.sqlite3"));
    let (_socket, token) = logged_in(port);
    let upload = |blob: &[u8]| {
        format!(
            "PUT {} HTTP/1.1\r\n{}Content-Length: {}\r\n\r\n",
            path_of(blob),
            authorized(&token),
            blob.len()
        )
        .into_bytes()
    };
    let slow: Vec<TcpStream> = [b"first", b"other"]
        .iter()
        .map(|blob| {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.write_all(&upload(*blob)).unwrap();
            stream.write_all(&blob[..1]).unwrap();
            stream
        })
        .collect();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let mut third = upload(b"third");
    third.extend(b"third");
    assert_eq!(status(&http_bytes(port, &third).unwrap()), 429);
    drop(slow);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while status(&http_bytes(port, &third).unwrap()) != 200 {
        assert!(std::time::Instant::now() < deadline, "no room again");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[test]
fn wrong_account_keys_are_counted_and_the_right_one_is_not() {
    let folder = Folder::new("rules-keys");
    let port = free_port();
    let (key, wrong) = ("7c".repeat(32), "7d".repeat(32));
    let variables = [
        ("CAIRNDB_RELAY_ADMISSION", "token"),
        ("CAIRNDB_RELAY_ADMISSION_KEYS", &"5a".repeat(32)),
        ("CAIRNDB_RELAY_ACCOUNT_KEYS", &key),
    ];
    let _relay = RelayProcess::start_with(port, &folder.0.join("relay.sqlite3"), &variables);
    // On one connection, so that they come faster than the limit fills.
    let request = |key: &str| {
        format!("GET /v1/accounts/a HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\n\r\n")
    };
    let refused = (0..2_000).any(|_| status(&http(port, &request(&wrong)).unwrap()) == 429);
    assert!(refused, "wrong keys are limited");
    assert_eq!(status(&http(port, &request(&key)).unwrap()), 200);
}

/// The relay counts most limits in memory: undoing what a refused request wrote must not undo
/// them.
#[test]
fn a_refused_request_resets_no_limit() {
    let folder = Folder::new("rules-refused");
    let port = free_port();
    let one = [("CAIRNDB_RELAY_DATABASES_PER_ADDRESS", "1")];
    let _relay = RelayProcess::start_with(port, &folder.0.join("relay.sqlite3"), &one);
    let (mut socket, token) = logged_in(port);
    let limited = |answer: Body| matches!(answer, Body::Error { code, .. } if code == ErrorCode::RateLimited.code());
    assert!(limited(request(&mut socket, 50, create_body([1; 16]))));
    let gone = format!(
        "DELETE {} HTTP/1.1\r\n{}\r\n",
        path_of(b"never stored"),
        authorized(&token)
    );
    assert_eq!(status(&http(port, &gone).unwrap()), 404);
    assert!(limited(request(&mut socket, 51, create_body([1; 16]))));
}

/// A report's sequence is any number of 64 bits, and the next must be above it.
#[test]
fn large_sequences_are_kept_exactly() {
    let folder = Folder::new("rules-numbers");
    let port = free_port();
    let _relay = RelayProcess::start(port, &folder.0.join("relay.sqlite3"));
    let (mut socket, _token, keys) = logged_in_as_a(port);
    let mut id = 50;
    let mut put = |sequence: u64| {
        let mut report = vec![0x04, 0, 1];
        report.extend(SYNC_ID);
        report.extend(1_u32.to_be_bytes());
        report.extend(keys.public_keys().fingerprint());
        report.extend(sequence.to_be_bytes());
        report.extend([7; 200]);
        let held = Value::Bytes(Sha256::digest(&report).to_vec());
        id += 1;
        let body = Body::PutReport {
            sync_id: SYNC_ID,
            report,
        };
        (request(&mut socket, id, body), held)
    };
    for sequence in [(1 << 53) + 1, (1 << 53) + 2, 1 << 63, u64::MAX] {
        let (stored, held) = put(sequence);
        assert_eq!(stored, Body::Ok, "{sequence}");
        let conflict = Body::Error {
            code: ErrorCode::Conflict.code(),
            value: held,
        };
        assert_eq!(put(sequence).0, conflict, "{sequence} again");
        assert_eq!(put(sequence - 1).0, conflict, "{sequence} less one");
    }
}
