//! The signature of a request to S3-compatible storage: AWS Signature Version 4, with the headers
//! that carry it. Only what the relay's four requests need: no query, and paths without escapes.

use std::fmt::Write as _;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::ObjectStorageConfig;

/// The secret key of the storage's account: never shown, and wiped from memory once dropped.
#[derive(Clone)]
pub(crate) struct Secret(Zeroizing<String>);

impl Secret {
    pub(crate) fn new(text: &str) -> Self {
        Self(Zeroizing::new(text.to_owned()))
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret")
    }
}

/// The headers of a signed request, besides `Host`.
pub(super) struct Signed {
    authorization: String,
    date: String,
    content_hash: String,
    range: Option<String>,
}

impl Signed {
    pub(super) fn headers(&self) -> impl Iterator<Item = (&'static str, &str)> {
        [
            ("authorization", self.authorization.as_str()),
            ("x-amz-date", &self.date),
            ("x-amz-content-sha256", &self.content_hash),
        ]
        .into_iter()
        .chain(self.range.as_deref().map(|range| ("range", range)))
    }
}

/// Signs a request for `path` whose body has the SHA-256 `content`, at `time`, in seconds since
/// the Unix epoch.
pub(super) fn sign(
    config: &ObjectStorageConfig,
    method: &str,
    path: &str,
    range: Option<String>,
    content: &[u8; 32],
    time: u64,
) -> Signed {
    let host = config
        .endpoint
        .split_once("://")
        .map_or(config.endpoint.as_str(), |(_, host)| host);
    let date = timestamp(time);
    let day = &date[..8];
    let content_hash = hex(content);
    let mut headers = format!("host:{host}\n");
    let mut names = "host".to_owned();
    if let Some(range) = &range {
        let _ = writeln!(headers, "range:{range}");
        names.push_str(";range");
    }
    let _ = write!(
        headers,
        "x-amz-content-sha256:{content_hash}\nx-amz-date:{date}\n"
    );
    names.push_str(";x-amz-content-sha256;x-amz-date");
    let request = format!("{method}\n{path}\n\n{headers}\n{names}\n{content_hash}");
    let scope = format!("{day}/{}/s3/aws4_request", config.region);
    let text = format!(
        "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
        hex(&Sha256::digest(request))
    );
    let first = Zeroizing::new(format!("AWS4{}", config.secret.0.as_str()));
    let key = [day, &config.region, "s3", "aws4_request"]
        .iter()
        .fold(Zeroizing::new(first.as_bytes().to_vec()), |key, part| {
            Zeroizing::new(mac(&key, part).to_vec())
        });
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={names},Signature={}",
        config.key_id,
        hex(&*mac(&key, &text))
    );
    Signed {
        authorization,
        date,
        content_hash,
        range,
    }
}

/// The HMAC-SHA-256 of `text`: a key of the signature, or the signature itself.
fn mac(key: &[u8], text: &str) -> Zeroizing<[u8; 32]> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(text.as_bytes());
    Zeroizing::new(mac.finalize().into_bytes().into())
}

/// `time` as `20130524T000000Z`.
fn timestamp(time: u64) -> String {
    let (days, second) = (time / 86_400, time % 86_400);
    let (mut year, mut day) = (1970, days);
    let leap = |year: u64| {
        year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
    };
    while day >= 365 + u64::from(leap(year)) {
        day -= 365 + u64::from(leap(year));
        year += 1;
    }
    let mut month = 1;
    for length in [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ] {
        if day < length {
            break;
        }
        day -= length;
        month += 1;
    }
    format!(
        "{year:04}{month:02}{:02}T{:02}{:02}{:02}Z",
        day + 1,
        second / 3_600,
        second / 60 % 60,
        second % 60
    )
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example "GET Object" of Amazon's description of Signature Version 4 for S3, with the
    /// example keys printed there.
    #[test]
    fn amazons_example_is_signed_as_printed() {
        let config = ObjectStorageConfig {
            endpoint: "https://examplebucket.s3.amazonaws.com".to_owned(),
            region: "us-east-1".to_owned(),
            bucket: String::new(),
            key_id: "AKIAIOSFODNN7EXAMPLE".to_owned(),
            secret: Secret::new("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"),
        };
        let signed = sign(
            &config,
            "GET",
            "/test.txt",
            Some("bytes=0-9".to_owned()),
            &Sha256::digest([]).into(),
            1_369_353_600,
        );
        assert_eq!(signed.date, "20130524T000000Z");
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,\
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date,\
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        assert_eq!(format!("{:?}", config.secret), "Secret");
    }

    #[test]
    fn times_are_written_as_dates() {
        for (time, text) in [
            (0, "19700101T000000Z"),
            (951_782_399, "20000228T235959Z"),
            (951_782_400, "20000229T000000Z"),
            (951_868_800, "20000301T000000Z"),
            (1_798_761_599, "20261231T235959Z"),
            (4_107_542_400, "21000301T000000Z"),
        ] {
            assert_eq!(timestamp(time), text);
        }
    }
}
