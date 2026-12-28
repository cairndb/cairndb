//! The relay's rules for its HTTP requests (`spec/sync.md` sections 4.1, 10.4 and 14), with no
//! HTTP library: how a request's path, headers and body are read, the status of each error, and the
//! limits on what is read, and which request a reply answers. Every server that serves the relay reads requests with these, so that a
//! device cannot tell which it reached. Moving the bytes is the server's part.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cairndb_sync::protocol::ErrorCode;
use serde_json::Value;

use crate::accounts::Account;
use crate::admission::MAX_ADMISSION_SUBJECT;
use crate::keys::{AccountKeys, hexadecimal_key};

/// What every path about an account begins with.
pub const ACCOUNTS_PATH: &str = "/v1/accounts/";
/// The most bytes of the body of a request about an account.
pub const MAX_ACCOUNT_BODY: usize = 1 << 10;
/// The largest message read before a login: the largest request sent before one,
/// `createDatabase`, holds an entry of at most 64 KiB and grants of a few hundred bytes each;
/// the mailbox (16 KiB) and `login` are smaller.
pub const MAX_BEFORE_LOGIN: usize = 256 << 10;
/// Requests one address may make a second, on average.
pub const REQUESTS_PER_SECOND: u64 = 20;
/// Requests one address may make at once after a quiet time.
pub const REQUEST_BURST: u64 = 200;
/// Blob uploads and downloads one session token may have in flight at once.
pub const TRANSFERS_PER_TOKEN: usize = 2;

/// The methods of the blob requests, which a browser asks about first (CORS).
pub const CORS_METHODS: &str = "GET, HEAD, PUT, DELETE";
/// The request headers the package sends with blob requests.
pub const CORS_REQUEST_HEADERS: &str =
    "authorization, cairndb-app-token, content-range, content-type, range";
/// The answer headers the package reads.
pub const CORS_EXPOSED_HEADERS: &str = "content-range, content-length";
/// How long a browser may keep a preflight's answer, in seconds.
pub const CORS_MAX_AGE: &str = "600";

/// The HTTP status of a request refused with `code` (4.1).
#[must_use]
pub fn http_status(code: ErrorCode) -> u16 {
    match code {
        ErrorCode::Malformed => 400,
        ErrorCode::Unauthenticated => 401,
        ErrorCode::DeviceRemoved | ErrorCode::NotDevice => 403,
        ErrorCode::BlobNotFound | ErrorCode::UnknownDatabase => 404,
        ErrorCode::Conflict => 409,
        ErrorCode::TooLarge => 413,
        ErrorCode::AddressMismatch => 422,
        ErrorCode::RateLimited => 429,
        ErrorCode::QuotaExceeded => 507,
        _ => 500,
    }
}

/// The request id of a message the relay encoded, read without decoding the rest: the CBOR
/// array `[type, requestId, ...]`.
#[must_use]
pub fn request_id(message: &[u8]) -> u32 {
    // A CBOR head: its argument, and the bytes it takes.
    let head = |at: usize| -> Option<(u64, usize)> {
        let info = message.get(at)? & 0x1f;
        let size = match info {
            0..=23 => return Some((u64::from(info), 1)),
            24 => 1,
            25 => 2,
            26 => 4,
            27 => 8,
            _ => return None,
        };
        let bytes = message.get(at + 1..at + 1 + size)?;
        let value = bytes.iter().fold(0, |n, b| (n << 8) | u64::from(*b));
        Some((value, 1 + size))
    };
    let read = || {
        let (_, array) = head(0)?;
        let (_, kind) = head(array)?;
        let (id, _) = head(array + kind)?;
        u32::try_from(id).ok()
    };
    // Every message the relay sends is its own encoding, so this does not fail.
    read().unwrap_or(0)
}

/// `N` bytes from lower-case hexadecimal, as a blob's path names its database and its address.
#[must_use]
pub fn lower_hexadecimal<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits = text.as_bytes();
    if digits.len() != 2 * N {
        return None;
    }
    let value = |digit: u8| match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    };
    let mut out = [0; N];
    for (byte, [high, low]) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
        *byte = value(*high)? << 4 | value(*low)?;
    }
    Some(out)
}

/// What follows `Bearer` in an `Authorization` header. The scheme's name is case-insensitive, and
/// one or more spaces follow it (RFC 9110 section 11.4).
fn bearer(authorization: &str) -> Option<&str> {
    let (scheme, given) = authorization.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| given.trim_start_matches(' '))
}

/// The session token of `Authorization: Bearer`, unpadded base64url.
#[must_use]
pub fn session_token(authorization: &str) -> Option<[u8; 32]> {
    URL_SAFE_NO_PAD
        .decode(bearer(authorization)?)
        .ok()?
        .try_into()
        .ok()
}

/// Whether `Authorization: Bearer` carries one of the operator's account keys (10.4).
#[must_use]
pub fn has_account_key(keys: &AccountKeys, authorization: &str) -> bool {
    bearer(authorization)
        .and_then(hexadecimal_key)
        .is_some_and(|key| keys.accept(&key))
}

/// `Content-Range: bytes {first}-{last}/{size}`: the part's start, its length and the blob's
/// size.
#[must_use]
pub fn content_range(value: &str) -> Option<(u64, u64, u64)> {
    let text = value.strip_prefix("bytes ")?;
    let (span, size) = text.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    let (first, last, size): (u64, u64, u64) =
        (first.parse().ok()?, last.parse().ok()?, size.parse().ok()?);
    if first > last || last >= size {
        return None;
    }
    Some((first, last - first + 1, size))
}

/// `Range: bytes={first}-{last}` or `bytes={first}-`: the start, and the end after the last
/// byte if given. One span only.
#[must_use]
pub fn byte_range(value: &str) -> Option<(u64, Option<u64>)> {
    let text = value.strip_prefix("bytes=")?;
    let (first, last) = text.split_once('-')?;
    let first: u64 = first.parse().ok()?;
    if last.is_empty() {
        return Some((first, None));
    }
    let last: u64 = last.parse().ok()?;
    (first <= last).then_some((first, Some(last.checked_add(1)?)))
}

/// The account a path names: the bytes of the token's subject, percent-encoded, from 1 to 64 of
/// them.
#[must_use]
pub fn account_name(path: &str) -> Option<Vec<u8>> {
    let mut rest = path.strip_prefix(ACCOUNTS_PATH)?.bytes();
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

/// The limit in the body of a `PUT` of an account, exactly `{"limitBytes": n}`: `Some(None)` for
/// `null`, none of its own.
#[must_use]
#[allow(
    clippy::option_option,
    reason = "no limit, and no answer, are two things"
)]
pub fn account_limit(body: &[u8]) -> Option<Option<u64>> {
    let body: Value = serde_json::from_slice(body).ok()?;
    let fields = body.as_object().filter(|fields| fields.len() == 1)?;
    match fields.get("limitBytes")? {
        Value::Null => Some(None),
        limit => Some(Some(limit.as_u64()?)),
    }
}

/// The body that shows an account, in JSON.
#[must_use]
pub fn account_body(account: &Account) -> String {
    serde_json::json!({
        "usedBytes": account.used,
        "limitBytes": account.limit,
        "databases": account.databases,
    })
    .to_string()
}

/// The status and the JSON body of a request about an account refused with `code`: the error's
/// name.
#[must_use]
pub fn account_refusal(code: ErrorCode) -> (u16, String) {
    let status = match code {
        ErrorCode::Malformed | ErrorCode::Unauthenticated => http_status(code),
        _ => 500,
    };
    (
        status,
        serde_json::json!({ "error": code.name() }).to_string(),
    )
}

#[cfg(test)]
mod tests {
    use cairndb_sync::protocol::{Body, Message};

    use super::*;

    #[test]
    fn paths_tokens_and_ranges_are_read_strictly() {
        assert_eq!(lower_hexadecimal::<2>("0aff"), Some([0x0a, 0xff]));
        assert_eq!(lower_hexadecimal::<2>("0AFF"), None, "lower case only");
        assert_eq!(lower_hexadecimal::<2>("0af"), None);
        let token = URL_SAFE_NO_PAD.encode([7; 32]);
        for scheme in ["Bearer ", "bEARER ", "Bearer   "] {
            assert_eq!(session_token(&format!("{scheme}{token}")), Some([7; 32]));
        }
        assert_eq!(session_token("Bearer abc"), None);
        assert_eq!(session_token(&token), None);
        assert_eq!(content_range("bytes 10-19/100"), Some((10, 10, 100)));
        assert_eq!(content_range("bytes 10-100/100"), None);
        assert_eq!(content_range("bytes 20-10/100"), None);
        assert_eq!(byte_range("bytes=5-9"), Some((5, Some(10))));
        assert_eq!(byte_range("bytes=5-"), Some((5, None)));
        assert_eq!(byte_range("bytes=9-5"), None);
        assert_eq!(byte_range("bytes=0-1,5-6"), None);
        assert_eq!(byte_range("bytes=-5"), None);
    }

    #[test]
    fn a_reply_tells_its_request_without_being_decoded() {
        for id in [1, 23, 24, 255, 256, 70_000, u32::MAX] {
            assert_eq!(request_id(&Message::new(id, Body::Ok).encode()), id);
        }
    }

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
        assert_eq!(account_limit(br#"{"limitBytes": 5000}"#), Some(Some(5000)));
        assert_eq!(account_limit(br#"{"limitBytes":0}"#), Some(Some(0)));
        assert_eq!(account_limit(br#"{"limitBytes":null}"#), Some(None));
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
            assert_eq!(account_limit(bad.as_bytes()), None, "{bad}");
        }
    }
}
