//! The requests of the app's server about its accounts (`spec/sync.md` section 10.4):
//! `GET`, `PUT` and `DELETE` of `/v1/accounts/{account}`, with JSON bodies, since a server makes
//! them and not a device. The routes exist only when the operator gives the relay a key for them.

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use cairndb_relay::web::{
    ACCOUNTS_PATH, MAX_ACCOUNT_BODY, account_body, account_limit, account_name, account_refusal,
    has_account_key,
};
use cairndb_sync::protocol::ErrorCode;
use tokio::sync::oneshot;

use super::{Shared, ask};
use crate::actor::{AccountRequest, Command};

/// How long a request's body may take to come.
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
        Ok(account) => as_json(StatusCode::OK, account_body(&account)),
    }
}

/// Whether `request` is one about accounts that carries an account key.
pub(super) fn is_app_server<B>(shared: &Shared, request: &Request<B>) -> bool {
    request.uri().path().starts_with(ACCOUNTS_PATH) && has_key(shared, request.headers())
}

/// Whether the request carries one of the operator's keys: `Authorization: Bearer` and its 64
/// hexadecimal digits.
fn has_key(shared: &Shared, headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| has_account_key(&shared.account_keys, value))
}

/// The limit in a `PUT`'s body, exactly `{"limitBytes": n}`, with `null` for none of its own.
async fn read_limit(body: Body) -> Option<AccountRequest> {
    let bytes = tokio::time::timeout(BODY_TIMEOUT, to_bytes(body, MAX_ACCOUNT_BODY)).await;
    account_limit(&bytes.ok()?.ok()?).map(AccountRequest::Limit)
}

/// A refused request: the status, and the error's name.
fn failed(code: ErrorCode) -> Response {
    let (status, body) = account_refusal(code);
    as_json(
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        body,
    )
}

fn as_json(status: StatusCode, body: String) -> Response {
    let headers = [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        ),
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
    ];
    (status, headers, body).into_response()
}
