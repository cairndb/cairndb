//! Requests from web pages on other origins (`CAIRNDB_RELAY_ALLOWED_ORIGINS`): a preflight
//! answered for a listed origin and refused for another, a listed origin given back with the
//! headers the package reads, never `*` and no credentials, a WebSocket from a page on another
//! origin refused, and without a list no CORS and only the relay's own origin let in.

mod common;

use common::{Folder, RelayProcess, free_port, http};
use tungstenite::client::IntoClientRequest;

const APP: &str = "http://localhost:5173";
const BLOB: &str = "/v1/blobs/09090909090909090909090909090909/\
                    0000000000000000000000000000000000000000000000000000000000000000";

fn preflight(port: u16, origin: &str) -> String {
    http(
        port,
        &format!(
            "OPTIONS {BLOB} HTTP/1.1\r\nHost: x\r\nOrigin: {origin}\r\n\
             Access-Control-Request-Method: PUT\r\n\
             Access-Control-Request-Headers: authorization, content-range\r\n\r\n"
        ),
    )
    .unwrap()
    .to_ascii_lowercase()
}

fn health(port: u16, origin: &str) -> String {
    http(
        port,
        &format!("GET /v1/health HTTP/1.1\r\nHost: x\r\nOrigin: {origin}\r\n\r\n"),
    )
    .unwrap()
    .to_ascii_lowercase()
}

/// Whether a WebSocket upgrade from a page on `origin` (or none) is accepted.
fn socket_opens(port: u16, origin: Option<&str>) -> bool {
    let mut request = format!("ws://127.0.0.1:{port}/v1/sync")
        .into_client_request()
        .unwrap();
    if let Some(origin) = origin {
        request
            .headers_mut()
            .insert("origin", origin.parse().unwrap());
    }
    tungstenite::connect(request).is_ok()
}

#[test]
fn listed_origins_get_cors_and_others_are_refused() {
    let folder = Folder::new("cors");
    let port = free_port();
    let _relay = RelayProcess::start_with(
        port,
        &folder.0.join("relay.sqlite3"),
        &[(
            "CAIRNDB_RELAY_ALLOWED_ORIGINS",
            "https://app.example.org, http://localhost:5173",
        )],
    );

    let allowed = preflight(port, APP);
    assert!(allowed.starts_with("http/1.1 204"), "{allowed}");
    assert!(allowed.contains(&format!("access-control-allow-origin: {APP}\r\n")));
    for method in ["get", "head", "put", "delete"] {
        assert!(allowed.contains(method), "{method}: {allowed}");
    }
    for name in [
        "authorization",
        "cairndb-app-token",
        "content-range",
        "content-type",
        "range",
    ] {
        assert!(allowed.contains(name), "{name}: {allowed}");
    }
    assert!(!allowed.contains("access-control-allow-credentials"));
    assert!(!allowed.contains("access-control-allow-origin: *"));

    let refused = preflight(port, "https://evil.example.org");
    assert!(refused.starts_with("http/1.1 403"), "{refused}");
    assert!(!refused.contains("access-control-"));

    let answer = health(port, APP);
    assert!(answer.starts_with("http/1.1 200"), "{answer}");
    assert!(answer.contains(&format!("access-control-allow-origin: {APP}\r\n")));
    assert!(answer.contains("access-control-expose-headers: content-range, content-length"));
    assert!(health(port, "https://evil.example.org").starts_with("http/1.1 403"));

    // A refusal too, so that a page can read why.
    let refused = http(
        port,
        &format!("GET {BLOB} HTTP/1.1\r\nHost: x\r\nOrigin: {APP}\r\n\r\n"),
    )
    .unwrap()
    .to_ascii_lowercase();
    assert!(refused.starts_with("http/1.1 401"), "{refused}");
    assert!(refused.contains(&format!("access-control-allow-origin: {APP}\r\n")));

    assert!(socket_opens(port, Some(APP)));
    assert!(
        socket_opens(port, None),
        "a client that is not a page sends no Origin"
    );
    assert!(!socket_opens(port, Some("https://evil.example.org")));
}

#[test]
fn without_a_list_only_the_relays_own_origin_gets_in() {
    let folder = Folder::new("no-cors");
    let port = free_port();
    let _relay = RelayProcess::start(port, &folder.0.join("relay.sqlite3"));
    let own = common::origin(port);
    let answer = health(port, &own);
    assert!(answer.starts_with("http/1.1 200"), "{answer}");
    assert!(!answer.contains("access-control-"));
    assert!(health(port, APP).starts_with("http/1.1 403"));
    assert!(socket_opens(port, Some(&own)));
    assert!(
        socket_opens(port, None),
        "a client that is not a page sends no Origin"
    );
    assert!(
        !socket_opens(port, Some("https://evil.example.org")),
        "a page elsewhere cannot use the person's cookies"
    );
}
