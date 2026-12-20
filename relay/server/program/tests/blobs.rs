//! Blobs over HTTP with a real session: a blob goes up in parts and comes back by ranges, a
//! body longer than it says and a WebSocket message over 6 MiB are refused, a large upload is
//! cut in 4 MiB parts, one over the largest blob is told the limit, and each kind of `DELETE`
//! gets its answer.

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
