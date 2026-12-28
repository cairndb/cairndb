//! The requests of the app's server about its accounts (`spec/sync.md` section 10.4):
//! `GET`, `PUT` and `DELETE` of `/v1/accounts/{account}`, with JSON bodies, since a server makes
//! them and not a device. The routes exist only when the operator gives the relay a key for them.

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use cairndb_relay::{Account, MAX_ADMISSION_SUBJECT};
use cairndb_sync::protocol::ErrorCode;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{Shared, ask};
use crate::actor::{AccountRequest, Command};
use cairndb_relay::hexadecimal_key;

/// What every path about an account begins with.
const PATH: &str = "/v1/accounts/";
/// The most bytes of a request's body, and how long it may take to come.
const MAX_BODY: usize = 1 << 10;
const BODY_TIMEOUT: Duration = Duration::from_secs(10);

/// One request: the key first, then its form, then the relay's answer.
pub(super) async fn account(
    State(shared): State<Arc<Shared>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // A web page must never hold the key: whatever its origin, it is not let in with it.
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !has_key(&shared, &headers) {
        return failed(ErrorCode::Unauthenticated);
    }
    let request = match method {
        Method::PUT => read_limit(body).await,
        Method::DELETE => Some(AccountRequest::Delete),
        // `HEAD` too: the answer's body is left out.
        _ => Some(AccountRequest::Read),
    };
    let (Some(request), Some(account)) = (request, account_name(uri.path())) else {
        return failed(ErrorCode::Malformed);
    };
    let (reply, answer) = oneshot::channel();
    let command = Command::Account {
        account,
        request,
        reply,
    };
    match ask(&shared, command, answer).await {
        Err(code) => failed(code),
        Ok(_) if matches!(request, AccountRequest::Delete) => {
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(account) => as_json(StatusCode::OK, &shown(&account)),
    }
}

/// Whether `request` is one about accounts that carries an account key.
pub(super) fn is_app_server<B>(shared: &Shared, request: &Request<B>) -> bool {
    request.uri().path().starts_with(PATH) && has_key(shared, request.headers())
}

/// Whether the request carries one of the operator's keys: `Authorization: Bearer` and its 64
/// hexadecimal digits.
fn has_key(shared: &Shared, headers: &HeaderMap) -> bool {
    let key = || {
        let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let (scheme, key) = value.split_once(' ')?;
        let is_bearer = scheme.eq_ignore_ascii_case("bearer");
        hexadecimal_key(key.trim_start_matches(' ')).filter(|_| is_bearer)
    };
    key().is_some_and(|key| shared.account_keys.accept(&key))
}

/// The account a path names: the bytes of the token's subject, percent-encoded, from 1 to 64 of
/// them.
fn account_name(path: &str) -> Option<Vec<u8>> {
    let mut rest = path.strip_prefix(PATH)?.bytes();
    let mut name = Vec::new();
    while let Some(byte) = rest.next() {
        if byte != b'%' {
            name.push(byte);
            continue;
        }
        let mut digit = || char::from(rest.next()?).to_digit(16);
        let (high, low) = (digit()?, digit()?);
        name.push(u8::try_from(high * 16 + low).ok()?);
    }
    (1..=MAX_ADMISSION_SUBJECT)
        .contains(&name.len())
        .then_some(name)
}

/// The limit in a `PUT`'s body, exactly `{"limitBytes": n}`, with `null` for none of its own.
async fn read_limit(body: Body) -> Option<AccountRequest> {
    let bytes = tokio::time::timeout(BODY_TIMEOUT, to_bytes(body, MAX_BODY)).await;
    parse_limit(&bytes.ok()?.ok()?)
}

fn parse_limit(body: &[u8]) -> Option<AccountRequest> {
    let body: Value = serde_json::from_slice(body).ok()?;
    let fields = body.as_object().filter(|fields| fields.len() == 1)?;
    let limit = match fields.get("limitBytes")? {
        Value::Null => None,
        limit => Some(limit.as_u64()?),
    };
    Some(AccountRequest::Limit(limit))
}

fn shown(account: &Account) -> Value {
    json!({
        "usedBytes": account.used,
        "limitBytes": account.limit,
        "databases": account.databases,
    })
}

/// A refused request: the status, and the error's name.
fn failed(code: ErrorCode) -> Response {
    let status = match code {
        ErrorCode::Malformed => StatusCode::BAD_REQUEST,
        ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    as_json(status, &json!({ "error": code.name() }))
}

fn as_json(status: StatusCode, body: &Value) -> Response {
    let headers = [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        ),
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
    ];
    (status, headers, body.to_string()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_names_an_account_by_its_bytes() {
        let name = |rest: &str| account_name(&format!("/v1/accounts/{rest}"));
        assert_eq!(name("user-1842"), Some(b"user-1842".to_vec()));
        assert_eq!(name("a%2Fb%20%ff%00"), Some(b"a/b \xff\0".to_vec()));
        for bad in ["", "%", "%2", "%zz", "%+1", &"a".repeat(65)] {
            assert_eq!(name(bad), None, "{bad}");
        }
        assert_eq!(name(&"%41".repeat(64)), Some(vec![b'A'; 64]));
    }

    #[test]
    fn a_limit_is_read_only_in_its_exact_form() {
        let limit = |bytes| Some(AccountRequest::Limit(bytes));
        assert_eq!(parse_limit(br#"{"limitBytes": 5000}"#), limit(Some(5000)));
        assert_eq!(parse_limit(br#"{"limitBytes":0}"#), limit(Some(0)));
        assert_eq!(parse_limit(br#"{"limitBytes":null}"#), limit(None));
        for bad in [
            "",
            "{}",
            "null",
            "5000",
            r#"{"limitBytes":"5000"}"#,
            r#"{"limitBytes":-1}"#,
            r#"{"limitBytes":1.5}"#,
            r#"{"limitbytes":1}"#,
            r#"{"limitBytes":1,"more":1}"#,
            r#"{"limitBytes":99999999999999999999}"#,
        ] {
            assert_eq!(parse_limit(bad.as_bytes()), None, "{bad}");
        }
    }
}
