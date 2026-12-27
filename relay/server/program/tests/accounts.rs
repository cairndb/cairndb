//! The app's server's requests about its accounts (`spec/sync.md` section 10.4), against the
//! program: usage, limits and deletion, the key they need, and what a device sees of them.

mod common;

use cairndb_crypto::{Key, PrivateKeys};
use cairndb_relay::admission_token;
use cairndb_sync::batch::Header;
use cairndb_sync::protocol::{Body, ErrorCode, Message as Wire};
use common::{Folder, RelayProcess, SYNC_ID, connect, free_port, http, log_in_again, now, request};
use serde_json::{Value, json};
use tungstenite::Message;

const KEY: &str = "7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c";
const ADMISSION_KEY: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";

const TOKENS: [(&str, &str); 2] = [
    ("CAIRNDB_RELAY_ADMISSION", "token"),
    ("CAIRNDB_RELAY_ADMISSION_KEYS", ADMISSION_KEY),
];

/// One request with `headers`; its status and JSON body, null for none.
fn ask_with(port: u16, method: &str, account: &str, headers: &str, body: &str) -> (u16, Value) {
    let length = body.len();
    let answer = http(
        port,
        &format!(
            "{method} /v1/accounts/{account} HTTP/1.1\r\nHost: x\r\n{headers}\
             Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
        ),
    )
    .unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap_or_default())
}

fn ask(port: u16, method: &str, account: &str, body: &str) -> (u16, Value) {
    let key = format!("Authorization: Bearer {KEY}\r\n");
    ask_with(port, method, account, &key, body)
}

/// Creates the database [`SYNC_ID`] for `account`, and returns its device's keys.
fn create(port: u16, account: &[u8]) -> (Body, PrivateKeys) {
    let mut socket = connect(port).unwrap();
    if let tungstenite::stream::MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream.set_nonblocking(false).unwrap();
    }
    let _challenge = socket.read().unwrap();
    let (body, keys) = common::new_database(SYNC_ID);
    let Body::CreateDatabase {
        sync_id,
        entry,
        grants,
        ..
    } = body
    else {
        unreachable!()
    };
    let key = Key::from_bytes([0x5a; 32]);
    let created = Body::CreateDatabase {
        sync_id,
        entry,
        grants,
        admission: admission_token(&key, &SYNC_ID, now() + 60_000, account),
    };
    (request(&mut socket, 1, created), keys)
}

/// The code of the relay's answer to batch `number` of 200 bytes.
fn put(
    socket: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>,
    number: u64,
) -> u64 {
    let header = Header {
        suite: 1,
        sync_id: SYNC_ID,
        device_id: [1; 16],
        number,
        epoch: 1,
    };
    let mut batch = header.to_bytes().to_vec();
    batch.extend([0; 200]);
    let body = Body::PutBatches {
        sync_id: SYNC_ID,
        batches: vec![batch],
    };
    let id = u32::try_from(number).unwrap() + 10;
    let Body::Results { results } = request(socket, id, body) else {
        panic!("results")
    };
    results[0].code
}

#[test]
fn a_server_reads_limits_and_deletes_an_account() {
    let folder = Folder::new("accounts");
    let store = folder.0.join("relay.sqlite3");
    let port = free_port();
    let keys = ("CAIRNDB_RELAY_ACCOUNT_KEYS", KEY);
    let default = ("CAIRNDB_RELAY_ACCOUNT_BYTES", "0");
    let variables = [TOKENS[0], TOKENS[1], keys, default];
    let relay = RelayProcess::start_with(port, &store, &variables);

    // Nothing until the server gives the account room, also before its first database.
    let nothing = json!({"usedBytes": 0, "limitBytes": 0, "databases": 0});
    assert_eq!(ask(port, "GET", "user%201", ""), (200, nothing.clone()));
    let refused = Body::Error {
        code: ErrorCode::QuotaExceeded.code(),
        value: cairndb_sync::protocol::Value::Null,
    };
    assert_eq!(create(port, b"user 1").0, refused);
    let limit = r#"{"limitBytes": 5000}"#;
    let limited = json!({"usedBytes": 0, "limitBytes": 5000, "databases": 0});
    assert_eq!(ask(port, "PUT", "user%201", limit), (200, limited));
    let (created, device) = create(port, b"user 1");
    assert_eq!(created, Body::Ok);
    let (mut socket, _) = log_in_again(port, &device);
    assert_eq!(put(&mut socket, 1), 0);
    let (_, account) = ask(port, "GET", "user%201", "");
    let used = account["usedBytes"].as_u64().unwrap();
    assert!((200..400).contains(&used), "{account}");
    assert_eq!(account["databases"], 1);

    // A limit below that holds at once, and after a restart.
    ask(port, "PUT", "user%201", r#"{"limitBytes": 10}"#);
    let full = ErrorCode::QuotaExceeded.code();
    assert_eq!(put(&mut socket, 2), full);
    drop((socket, relay));
    let _relay = RelayProcess::start_with(port, &store, &variables);
    let kept = json!({"usedBytes": used, "limitBytes": 10, "databases": 1});
    assert_eq!(ask(port, "GET", "user%201", ""), (200, kept));
    let (mut socket, _) = log_in_again(port, &device);
    assert_eq!(put(&mut socket, 2), full);
    ask(port, "PUT", "user%201", limit);
    assert_eq!(put(&mut socket, 2), 0);

    // Deleted: the open connection is told and closed, and the account is as never seen.
    assert_eq!(ask(port, "DELETE", "user%201", ""), (204, Value::Null));
    let Message::Binary(goodbye) = socket.read().unwrap() else {
        panic!("goodbye")
    };
    let goodbye = Wire::decode(&goodbye).unwrap().body;
    assert!(
        matches!(goodbye, Body::Goodbye { code, .. } if code == ErrorCode::SessionExpired.code())
    );
    assert_eq!(ask(port, "GET", "user%201", ""), (200, nothing));
    assert_eq!(ask(port, "DELETE", "user%201", ""), (204, Value::Null));
}

#[test]
fn only_a_server_with_the_key_is_answered() {
    let folder = Folder::new("accounts-key");
    let port = free_port();
    let keys = ("CAIRNDB_RELAY_ACCOUNT_KEYS", KEY);
    let page = ("CAIRNDB_RELAY_ALLOWED_ORIGINS", "https://app.example.org");
    let variables = [TOKENS[0], TOKENS[1], keys, page];
    let _relay = RelayProcess::start_with(port, &folder.0.join("relay.sqlite3"), &variables);
    let unknown = json!({"error": "unauthenticated"});
    let other = KEY.replace("7c7c7c7c7c7c7c7c7c7c7c7c", "7c7c7c7c7c7c7c7c7c7c7c7d");
    for headers in [
        String::new(),
        format!("Authorization: Bearer {ADMISSION_KEY}\r\n"),
        format!("Authorization: Bearer {}\r\n", &KEY[..62]),
        format!("Authorization: Bearer {other}\r\n"),
        format!("Authorization: Basic {KEY}\r\n"),
    ] {
        for method in ["GET", "PUT", "DELETE"] {
            let answer = ask_with(port, method, "a", &headers, r#"{"limitBytes": 1}"#);
            assert_eq!(answer, (401, unknown.clone()), "{method} {headers}");
        }
    }
    // Not from a web page, though its origin may sync and the key is right.
    for origin in ["https://app.example.org", &common::origin(port)] {
        let headers = format!("Authorization: Bearer {KEY}\r\nOrigin: {origin}\r\n");
        assert_eq!(ask_with(port, "GET", "a", &headers, "").0, 403, "{origin}");
    }
    // No limit on how often the app's server asks; a path with no account is no such request.
    for _ in 0..300 {
        assert_eq!(ask(port, "GET", "a", "").0, 200);
    }
    assert_eq!(ask(port, "GET", "", "").0, 404);
    let malformed = json!({"error": "malformed"});
    for (method, account, body) in [
        ("PUT", "a", ""),
        ("PUT", "a", r#"{"limit": 1}"#),
        ("PUT", "a", r#"{"limitBytes": 9223372036854775808}"#),
        ("GET", "%4", ""),
        ("DELETE", &"a".repeat(65), ""),
    ] {
        let answer = ask(port, method, account, body);
        assert_eq!(
            answer,
            (400, malformed.clone()),
            "{method} {account} {body}"
        );
    }
    let long = format!(r#"{{"limitBytes": 1{}}}"#, " ".repeat(2_000));
    assert_eq!(ask(port, "PUT", "a", &long).0, 400);
    let (_, account) = ask(port, "GET", "a", "");
    assert_eq!(account["limitBytes"], Value::Null, "nothing was set");
}

#[test]
fn without_a_key_there_are_no_such_requests() {
    let folder = Folder::new("accounts-off");
    let port = free_port();
    let _relay = RelayProcess::start_with(port, &folder.0.join("relay.sqlite3"), &TOKENS);
    for method in ["GET", "PUT", "DELETE"] {
        assert_eq!(ask(port, method, "a", r#"{"limitBytes": 1}"#).0, 404);
    }
}
