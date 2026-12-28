//! [`ObjectStorageConfig`]: where the operator's object storage is, read from environment
//! variables.

use super::Secret;
use crate::keys::read_secret;

/// Where the object storage is and how to sign requests to it.
#[derive(Clone, Debug)]
pub(crate) struct ObjectStorageConfig {
    /// `https://host[:port]`, or `http` for this host itself.
    pub(crate) endpoint: String,
    pub(crate) region: String,
    pub(crate) bucket: String,
    pub(crate) key_id: String,
    pub(crate) secret: Secret,
}

impl ObjectStorageConfig {
    /// The settings in the `CAIRNDB_RELAY_S3_` variables; `None` when none is set. With any of
    /// them set, all but the region must be. No message shows the secret.
    pub(crate) fn from_variables(
        variable: &impl Fn(&str) -> Option<String>,
        warnings: &mut Vec<String>,
    ) -> Result<Option<Self>, String> {
        const ENDPOINT: &str = "CAIRNDB_RELAY_S3_ENDPOINT";
        const BUCKET: &str = "CAIRNDB_RELAY_S3_BUCKET";
        const KEY_ID: &str = "CAIRNDB_RELAY_S3_KEY_ID";
        const SECRET: &str = "CAIRNDB_RELAY_S3_SECRET";
        const REGION: &str = "CAIRNDB_RELAY_S3_REGION";
        let secret = read_secret(variable, SECRET, warnings)?;
        let [endpoint, bucket, key_id, region] = [ENDPOINT, BUCKET, KEY_ID, REGION].map(variable);
        if secret.is_none()
            && [&endpoint, &bucket, &key_id, &region]
                .iter()
                .all(|value| value.is_none())
        {
            return Ok(None);
        }
        let (Some(endpoint), Some(bucket), Some(key_id), Some((secret_name, secret))) =
            (endpoint, bucket, key_id, secret)
        else {
            return Err(format!(
                "an object storage needs {ENDPOINT}, {BUCKET}, {KEY_ID}, and {SECRET} or {SECRET}_FILE"
            ));
        };
        // The object's address is built from these, and signed: no character in them needs an escape.
        let plain = |text: &str, others: &[u8]| {
            !text.is_empty()
                && text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || others.contains(&b))
        };
        let text = endpoint.trim();
        let endpoint = cairndb_relay::normalize_origin(text.strip_suffix('/').unwrap_or(text))
            .filter(|origin| origin.starts_with("https://") || is_this_host(origin))
            .ok_or(format!(
                "{ENDPOINT}: https:// and a host, without a path or a bucket, such as \
                 https://s3.eu-central-1.amazonaws.com (http:// only for this host itself), not {endpoint}"
            ))?;
        if !plain(&bucket, b"-._") || bucket == "." || bucket == ".." {
            return Err(format!("{BUCKET}: not a bucket's name: {bucket}"));
        }
        if !plain(&key_id, b"-._") {
            return Err(format!("{KEY_ID}: not an access key id"));
        }
        let region = region.unwrap_or_else(|| "us-east-1".to_owned());
        if !plain(&region, b"-") {
            return Err(format!("{REGION}: not a region's name: {region}"));
        }
        let secret = secret.trim();
        if secret.is_empty() || !secret.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(format!("{secret_name}: not a secret access key"));
        }
        Ok(Some(Self {
            endpoint,
            region,
            bucket,
            key_id,
            secret: Secret::new(secret),
        }))
    }
}

/// Whether `origin`, as `normalize` writes it, is `http` on this host.
fn is_this_host(origin: &str) -> bool {
    let host = origin.strip_prefix("http://").unwrap_or_default();
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => name,
        _ => host,
    };
    matches!(name, "localhost" | "127.0.0.1" | "[::1]")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(pairs: &[(&str, &str)]) -> Result<Option<ObjectStorageConfig>, String> {
        let variable = |name: &str| {
            let last = pairs.iter().rev().find(|(set, _)| *set == name);
            last.map(|(_, value)| (*value).to_owned())
        };
        ObjectStorageConfig::from_variables(&variable, &mut Vec::new())
    }

    const S3: [(&str, &str); 4] = [
        ("CAIRNDB_RELAY_S3_ENDPOINT", "https://s3.example.org/"),
        ("CAIRNDB_RELAY_S3_BUCKET", "attachments"),
        ("CAIRNDB_RELAY_S3_KEY_ID", "key-id"),
        ("CAIRNDB_RELAY_S3_SECRET", "not/shown+anywhere="),
    ];

    /// [`S3`] with `changes`: another value, or one more.
    fn s3(changes: &[(&'static str, &'static str)]) -> Result<Option<ObjectStorageConfig>, String> {
        let mut pairs = S3.to_vec();
        pairs.extend(changes);
        config(&pairs)
    }

    #[test]
    fn an_object_storage_is_off_or_given_in_full() {
        assert!(config(&[]).unwrap().is_none());
        let storage = s3(&[]).unwrap().unwrap();
        assert_eq!(storage.endpoint, "https://s3.example.org");
        assert_eq!(storage.region, "us-east-1");
        for (missing, (name, _)) in S3.iter().enumerate() {
            let mut pairs = S3.to_vec();
            pairs.remove(missing);
            let error = config(&pairs).unwrap_err();
            assert!(error.contains(name), "{error}");
        }
        let other = s3(&[("CAIRNDB_RELAY_S3_REGION", "eu-central-1")]);
        assert_eq!(other.unwrap().unwrap().region, "eu-central-1");
    }

    #[test]
    fn an_object_storage_is_reached_over_https_or_on_this_host() {
        for (endpoint, good) in [
            ("http://127.0.0.1:9000", true),
            ("http://localhost:9000", true),
            ("http://[::1]:9000", true),
            ("https://storage.internal:9000", true),
            ("http://storage.internal:9000", false),
            ("http://127.0.0.1.example.org", false),
            ("https://s3.example.org/bucket", false),
            ("https://user@s3.example.org", false),
            ("s3.example.org", false),
            ("", false),
        ] {
            let read = s3(&[("CAIRNDB_RELAY_S3_ENDPOINT", endpoint)]);
            assert_eq!(read.is_ok(), good, "{endpoint}");
        }
    }

    #[test]
    fn what_an_object_storage_could_not_be_asked_with_is_refused_and_the_secret_not_shown() {
        for (name, value) in [
            ("CAIRNDB_RELAY_S3_BUCKET", "a/b"),
            ("CAIRNDB_RELAY_S3_BUCKET", ".."),
            ("CAIRNDB_RELAY_S3_REGION", "eu/central"),
            ("CAIRNDB_RELAY_S3_KEY_ID", "a\nb"),
            ("CAIRNDB_RELAY_S3_SECRET", "hidden words"),
            ("CAIRNDB_RELAY_S3_SECRET", ""),
            ("CAIRNDB_RELAY_S3_SECRET_FILE", "both"),
        ] {
            let error = s3(&[(name, value)]).unwrap_err();
            assert!(error.contains("CAIRNDB_RELAY_S3_"), "{error}");
            assert!(
                !error.contains("hidden") && !error.contains("shown"),
                "{error}"
            );
        }
        assert!(!format!("{:?}", s3(&[]).unwrap()).contains("shown"));
    }

    #[test]
    fn an_object_storages_secret_is_read_from_a_file() {
        let name = format!("cairndb-s3-secret-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, "from-the-file\n").unwrap();
        let mut pairs = S3[..3].to_vec();
        let file = path.display().to_string();
        pairs.push(("CAIRNDB_RELAY_S3_SECRET_FILE", &file));
        assert!(config(&pairs).unwrap().is_some());
        std::fs::remove_file(&path).unwrap();
        assert!(config(&pairs).is_err());
    }
}
