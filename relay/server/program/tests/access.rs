//! The app's access hook through the program (`spec/sync.md` section 4.1, "app token"): [`run_with`] asks it on
//! every connection with the app's token, read from the `cairndb-app-token` header, and on each
//! `createDatabase` that admission lets through.

mod common;

use base64::Engine;
use cairndb_crypto::OsRandom;
use cairndb_relay::{Access, AdmissionRequest, Admit};
use cairndb_relay_server::{Config, run_with};
use cairndb_sync::device_list::Fingerprint;
use cairndb_sync::protocol::login;
use cairndb_sync::protocol::{Body, ErrorCode, Message as Wire, Value};
use common::{Folder, free_port, http, origin, request};
use tungstenite::Message;
use tungstenite::client::IntoClientRequest;

/// Lets in connections with the app token `member` or `owner`, and creates databases and
/// serves blobs only for `owner`.
struct Members;

impl Access for Members {
    fn connect(&self, app_token: Option<&[u8]>) -> bool {
        matches!(app_token, Some(b"member" | b"owner"))
    }

    fn blob(&self, app_token: Option<&[u8]>, _: &Fingerprint, _: &[u8; 16]) -> bool {
        app_token == Some(b"owner")
    }

    fn admit(&self, request: &AdmissionRequest<'_>) -> Admit {
        if request.app_token == Some(b"owner") {
            Admit::Admitted { counted_as: None }
        } else {
            Admit::Refused
        }
    }
}

/// Starts the relay with [`Members`] on its own thread, for the rest of the test process.
fn start(store: &std::path::Path) -> u16 {
    let port = free_port();
    let variables = [
        ("CAIRNDB_RELAY_ORIGIN", origin(port)),
        ("CAIRNDB_RELAY_ADMISSION", "open".to_owned()),
        ("CAIRNDB_RELAY_LISTEN", format!("127.0.0.1:{port}")),
        ("CAIRNDB_RELAY_STORE", store.display().to_string()),
    ];
    let config = Config::from_variables(|name| {
        variables
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.clone())
    })
    .unwrap();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(run_with(config, Members)).unwrap();
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while http(port, "GET /v1/health HTTP/1.1\r\nHost: x\r\n\r\n").is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the relay never answered"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    port
}

/// Opens a WebSocket with these app token headers; the HTTP status if it is refused.
fn socket(
    port: u16,
    tokens: &[&str],
) -> Result<tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>, u16> {
    let mut asked = format!("ws://127.0.0.1:{port}/v1/sync")
        .into_client_request()
        .unwrap();
    for token in tokens {
        asked
            .headers_mut()
            .append("cairndb-app-token", token.parse().unwrap());
    }
    match tungstenite::connect(asked) {
        Ok((socket, _)) => Ok(socket),
        Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
        Err(other) => panic!("{other}"),
    }
}

#[test]
fn the_hook_sees_the_app_token_of_each_connection() {
    let folder = Folder::new("access-hook");
    let port = start(&folder.0.join("relay.sqlite3"));
    assert_eq!(socket(port, &[]).err(), Some(401), "no app token");
    assert_eq!(socket(port, &["stranger"]).err(), Some(401));
    assert_eq!(
        socket(port, &["member", "owner"]).err(),
        Some(400),
        "two tokens: neither is chosen"
    );
    let long = "m".repeat(8 << 10 | 1);
    assert_eq!(socket(port, &[&long]).err(), Some(400));

    let mut session = None;
    for (token, answer) in [
        (
            "member",
            Body::Error {
                code: ErrorCode::AdmissionRefused.code(),
                value: Value::Null,
            },
        ),
        ("owner", Body::Ok),
    ] {
        let mut socket = socket(port, &[token]).unwrap();
        let Message::Binary(first) = socket.read().unwrap() else {
            panic!("a challenge")
        };
        let Body::Challenge { nonce, .. } = Wire::decode(&first).unwrap().body else {
            panic!("a challenge")
        };
        let (created, keys) = common::new_database([1; 16]);
        assert_eq!(request(&mut socket, 1, created), answer, "{token}");
        if token == "owner" {
            let body = login(&keys, &origin(port), &nonce, &[[1; 16]], &OsRandom).unwrap();
            let Body::LoginResult { token, .. } = request(&mut socket, 2, body) else {
                panic!("a login")
            };
            session = Some(token);
        }
    }

    // Each blob request is asked with its own app token.
    let bearer = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(session.unwrap());
    let head = |app_token: &str| {
        let asked = format!(
            "HEAD /v1/blobs/{}/{} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {bearer}\r\n\
             cairndb-app-token: {app_token}\r\n\r\n",
            "01".repeat(16),
            "02".repeat(32),
        );
        http(port, &asked).unwrap()
    };
    assert!(head("owner").starts_with("HTTP/1.1 404"), "no such blob");
    assert!(
        head("member").starts_with("HTTP/1.1 401"),
        "the hook refuses"
    );

    // Two app tokens: refused before the relay is asked.
    let blob = format!(
        "HEAD /v1/blobs/{}/{} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\n\
         cairndb-app-token: a\r\ncairndb-app-token: b\r\n\r\n",
        "01".repeat(16),
        "02".repeat(32),
        "A".repeat(43)
    );
    assert!(http(port, &blob).unwrap().starts_with("HTTP/1.1 400"));
}

/// Opens a WebSocket with these `Cookie` header values, as a browser sends them.
fn socket_with_cookies(port: u16, cookies: &[&str]) -> Result<(), u16> {
    let mut asked = format!("ws://127.0.0.1:{port}/v1/sync")
        .into_client_request()
        .unwrap();
    for cookie in cookies {
        asked
            .headers_mut()
            .append("cookie", cookie.parse().unwrap());
    }
    match tungstenite::connect(asked) {
        Ok(_) => Ok(()),
        Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
        Err(other) => panic!("{other}"),
    }
}

/// A browser's WebSocket cannot send the header: the relay reads the token from the cookie
/// `cairndb-app-token` instead, and the header wins when both come.
#[test]
fn the_hook_sees_the_app_token_from_a_cookie_when_no_header_comes() {
    let folder = Folder::new("access-cookie");
    let port = start(&folder.0.join("relay.sqlite3"));
    assert_eq!(
        socket_with_cookies(port, &["theme=dark; cairndb-app-token=member"]),
        Ok(())
    );
    assert_eq!(
        socket_with_cookies(port, &["theme=dark", "cairndb-app-token=owner"]),
        Ok(())
    );
    assert_eq!(
        socket_with_cookies(port, &["cairndb-app-token=stranger"]),
        Err(401)
    );
    assert_eq!(socket_with_cookies(port, &["other-token=member"]), Err(401));
    assert_eq!(
        socket_with_cookies(port, &["cairndb-app-token=member; cairndb-app-token=owner"]),
        Err(400),
        "two cookies: neither is chosen"
    );
    // The header wins over the cookie.
    let mut asked = format!("ws://127.0.0.1:{port}/v1/sync")
        .into_client_request()
        .unwrap();
    asked
        .headers_mut()
        .append("cairndb-app-token", "stranger".parse().unwrap());
    asked
        .headers_mut()
        .append("cookie", "cairndb-app-token=member".parse().unwrap());
    let refused = match tungstenite::connect(asked) {
        Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
        other => panic!("{:?}", other.is_ok()),
    };
    assert_eq!(refused, 401);
}
