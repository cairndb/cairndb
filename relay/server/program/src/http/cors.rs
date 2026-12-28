//! Requests from web pages on other origins (CORS), for the origins the operator lists in
//! `CAIRNDB_RELAY_ALLOWED_ORIGINS`. Pages on the relay's own origin (`CAIRNDB_RELAY_ORIGIN`)
//! are always let in, with no CORS headers, which they do not need. With none listed, the
//! relay sends no CORS headers and lets in only those: a page elsewhere cannot open the
//! WebSocket with the person's cookies.
//!
//! A listed origin gets its own origin back, never `*`, and no credentials: a browser's blob
//! requests carry the session token and the app token as headers. A WebSocket is not covered
//! by CORS, so the relay checks its `Origin` itself: one from a page whose origin is not
//! listed is refused. A request with no `Origin`, as from Node or a server, is not a page's
//! and is not checked.

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};

/// The methods of the blob requests, which a browser asks about first.
const METHODS: &str = "GET, HEAD, PUT, DELETE";
/// The request headers the package sends with blob requests.
const REQUEST_HEADERS: &str =
    "authorization, cairndb-app-token, content-range, content-type, range";
/// The answer headers the package reads.
const EXPOSED_HEADERS: &str = "content-range, content-length";
/// How long a browser may keep a preflight's answer, in seconds.
const MAX_AGE: &str = "600";

/// Where a request's `Origin` stands against the list.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Origin {
    /// No `Origin` (not a page), or a page on the relay's own origin: nothing to add.
    Unchecked,
    /// A listed origin, to give back.
    Allowed(HeaderValue),
    /// A page on an origin that is not listed.
    Refused,
}

/// Where `headers`' `Origin` stands: the relay's own origin `own` is let in, then any of
/// `allowed`.
pub(super) fn origin(allowed: &[String], own: Option<&str>, headers: &HeaderMap) -> Origin {
    let Some(value) = headers.get(header::ORIGIN) else {
        return Origin::Unchecked;
    };
    let given = value
        .to_str()
        .ok()
        .and_then(cairndb_relay::normalize_origin);
    if given.is_some() && given.as_deref() == own {
        return Origin::Unchecked;
    }
    if given.is_some_and(|given| allowed.contains(&given)) {
        Origin::Allowed(value.clone())
    } else {
        Origin::Refused
    }
}

/// The answer to a preflight (`OPTIONS`): 204 with what the blob requests may use for a listed
/// origin, 403 without CORS headers otherwise.
pub(super) fn preflight(origin: &Origin) -> Response {
    let Origin::Allowed(value) = origin else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value.clone());
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(METHODS),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(REQUEST_HEADERS),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static(MAX_AGE),
    );
    headers.insert(header::VARY, HeaderValue::from_static("origin"));
    response
}

/// Whether `method` asks for a preflight's answer.
pub(super) fn is_preflight(method: &Method) -> bool {
    method == Method::OPTIONS
}

/// Adds to `response` what lets a listed origin's page read it.
pub(super) fn allow(origin: &Origin, response: &mut Response) {
    let Origin::Allowed(value) = origin else {
        return;
    };
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value.clone());
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(EXPOSED_HEADERS),
    );
    headers.append(header::VARY, HeaderValue::from_static("origin"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_listed_origin_is_given_back() {
        let allowed = vec!["https://app.example.org".to_owned()];
        let own = Some("https://relay.example.org");
        let at = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::ORIGIN, HeaderValue::from_static(value));
            headers
        };
        let none = HeaderMap::new();
        assert_eq!(origin(&allowed, own, &none), Origin::Unchecked);
        assert_eq!(origin(&[], own, &none), Origin::Unchecked);
        let app = at("https://app.example.org");
        assert!(matches!(origin(&allowed, own, &app), Origin::Allowed(_)));
        assert_eq!(origin(&[], own, &app), Origin::Refused);
        assert_eq!(
            origin(&[], own, &at("https://relay.example.org")),
            Origin::Unchecked
        );
        assert_eq!(
            origin(&allowed, own, &at("https://evil.example.org")),
            Origin::Refused
        );
        // The relay's own origin is let in with a list too.
        assert_eq!(
            origin(&allowed, own, &at("https://relay.example.org")),
            Origin::Unchecked
        );
        assert_eq!(origin(&allowed, own, &at("null")), Origin::Refused);
        assert_eq!(origin(&[], own, &at("null")), Origin::Refused);
    }
}
