//! Admission through the program (`spec/sync.md` section 10.3): with `token`, a database is
//! created only with a valid token the app's server signed for it; with `open`, an address
//! creates a few a day.

mod common;

use cairndb_crypto::Key;
use cairndb_relay::admission_token;
use cairndb_sync::protocol::{Body, ErrorCode, Message as Wire, Value};
use common::{Folder, RelayProcess, connect, free_port, now, request};
use tungstenite::Message;

const KEY: [u8; 32] = [0x5a; 32];
const KEY_HEX: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";

/// Sends `createDatabase` for `sync_id` with `admission`, from a new identity on a new
/// connection, and returns the answer.
fn create(port: u16, sync_id: [u8; 16], admission: Option<Vec<u8>>) -> Body {
    let mut socket = connect(port).unwrap();
    if let tungstenite::stream::MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream.set_nonblocking(false).unwrap();
    }
    let Message::Binary(first) = socket.read().unwrap() else {
        panic!("a challenge")
    };
    assert!(matches!(
        Wire::decode(&first).unwrap().body,
        Body::Challenge { .. }
    ));
    let Body::CreateDatabase {
        sync_id,
        entry,
        grants,
        ..
    } = common::create_body(sync_id)
    else {
        unreachable!()
    };
    let created = Body::CreateDatabase {
        sync_id,
        entry,
        grants,
        admission,
    };
    request(&mut socket, 1, created)
}

fn refused(code: ErrorCode) -> Body {
    Body::Error {
        code: code.code(),
        value: Value::Null,
    }
}

#[test]
fn a_database_is_created_only_with_a_valid_token_for_it() {
    let folder = Folder::new("admission-token");
    let port = free_port();
    let variables = [
        ("CAIRNDB_RELAY_ADMISSION", "token"),
        ("CAIRNDB_RELAY_ADMISSION_KEYS", KEY_HEX),
        ("CAIRNDB_RELAY_DATABASES_PER_SUBJECT", "2"),
    ];
    let _relay = RelayProcess::start_with(port, &folder.0.join("relay.sqlite3"), &variables);
    let key = Key::from_bytes(KEY);
    let soon = now() + 60_000;
    let token =
        |sync_id, expires, subject: &[u8]| admission_token(&key, &sync_id, expires, subject);

    let first = [1; 16];
    let admission_refused = refused(ErrorCode::AdmissionRefused);
    assert_eq!(create(port, first, None), admission_refused, "no token");
    let forged = admission_token(&Key::from_bytes([0x5b; 32]), &first, soon, b"alice");
    assert_eq!(create(port, first, forged), admission_refused, "forged");
    let expired = token(first, now() - 1, b"alice");
    assert_eq!(create(port, first, expired), admission_refused, "expired");
    let other = token([2; 16], soon, b"alice");
    assert_eq!(
        create(port, first, other),
        admission_refused,
        "another database's"
    );
    let mut changed = token(first, soon, b"alice").unwrap();
    changed[30] ^= 1;
    assert_eq!(
        create(port, first, Some(changed)),
        admission_refused,
        "changed"
    );

    let valid = token(first, soon, b"alice");
    assert_eq!(create(port, first, valid.clone()), Body::Ok);
    // Sent again, by anyone: the database it names is there.
    assert_eq!(
        create(port, first, valid),
        refused(ErrorCode::DatabaseExists),
        "replayed"
    );

    // The quota counts each subject's databases.
    assert_eq!(
        create(port, [3; 16], token([3; 16], soon, b"alice")),
        Body::Ok
    );
    assert_eq!(
        create(port, [4; 16], token([4; 16], soon, b"alice")),
        refused(ErrorCode::QuotaExceeded)
    );
    assert_eq!(
        create(port, [4; 16], token([4; 16], soon, b"bob")),
        Body::Ok
    );
}

#[test]
fn an_open_relay_takes_a_few_databases_a_day_from_one_address() {
    let folder = Folder::new("admission-open");
    let port = free_port();
    let variables = [("CAIRNDB_RELAY_DATABASES_PER_ADDRESS", "2")];
    let _relay = RelayProcess::start_with(port, &folder.0.join("relay.sqlite3"), &variables);
    assert_eq!(create(port, [1; 16], None), Body::Ok);
    assert_eq!(create(port, [2; 16], None), Body::Ok);
    let Body::Error { code, value } = create(port, [3; 16], None) else {
        panic!("refused")
    };
    assert_eq!(code, ErrorCode::RateLimited.code());
    let Value::Uint(wait) = value else {
        panic!("a wait")
    };
    assert!(wait > 23 * 3_600_000 && wait <= 24 * 3_600_000, "{wait}");
}

#[test]
fn a_closed_relay_creates_nothing() {
    let folder = Folder::new("admission-closed");
    let port = free_port();
    let variables = [("CAIRNDB_RELAY_ADMISSION", "closed")];
    let _relay = RelayProcess::start_with(port, &folder.0.join("relay.sqlite3"), &variables);
    assert_eq!(
        create(port, [1; 16], None),
        refused(ErrorCode::AdmissionRefused)
    );
}
