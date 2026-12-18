//! The program's life: `cairndb-relay health` for a container's health check, and, on
//! SIGTERM, `goodbye` `unavailable` to every WebSocket and a clean exit (`spec/sync.md` section
//! 4.2).

mod common;

use std::process::Command;

use common::*;

#[test]
fn the_health_command_says_whether_the_relay_answers() {
    let port = free_port();
    let folder = Folder::new("health");
    let health = |port: u16| {
        Command::new(env!("CARGO_BIN_EXE_cairndb-relay"))
            .arg("health")
            .env("CAIRNDB_RELAY_LISTEN", format!("0.0.0.0:{port}"))
            .output()
            .unwrap()
            .status
    };
    assert!(!health(port).success(), "nothing listens yet");
    let _relay = RelayProcess::start(port, &folder.0.join("store.sqlite3"));
    assert!(health(port).success());
}

#[cfg(unix)]
#[test]
fn on_sigterm_the_relay_says_goodbye_and_exits() {
    use std::time::Duration;

    use cairndb_sync::protocol::{Body, ErrorCode, Message as Wire};
    use tungstenite::Message;
    use tungstenite::stream::MaybeTlsStream;

    let port = free_port();
    let folder = Folder::new("sigterm");
    let mut relay = RelayProcess::start(port, &folder.0.join("store.sqlite3"));
    let (mut socket, _) = logged_in(port);
    if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
    }
    let killed = Command::new("kill")
        .args(["-TERM", &relay.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let goodbye = Body::Goodbye {
        code: ErrorCode::Unavailable.code(),
        retry_after: 5_000,
    };
    let mut said = false;
    loop {
        match socket.read() {
            Ok(Message::Binary(bytes)) => {
                said |= Wire::decode(&bytes).unwrap().body == goodbye;
            }
            Ok(Message::Close(frame)) => {
                assert_eq!(u16::from(frame.unwrap().code), 1001);
                break;
            }
            Ok(_) => {}
            Err(error) => panic!("closed without a close frame: {error}"),
        }
    }
    assert!(said, "goodbye before the close");
    let status = relay.wait_for_exit(Duration::from_secs(10));
    assert!(status.is_some_and(|s| s.success()), "{status:?}");
}
