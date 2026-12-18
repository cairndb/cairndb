//! The admission token vector `admission-001` (`spec/vectors/sync/README.md`).

use cairndb_crypto::Key;
use cairndb_relay::{TokenAdmission, admission_token};
use serde_json::Value;

fn bytes(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap();
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn admission_001() {
    let vector: Value = serde_json::from_str(include_str!(
        "../../../spec/vectors/sync/admission-001.json"
    ))
    .unwrap();
    let key = Key::from_bytes(bytes(&vector["key"]).try_into().unwrap());
    let sync_id: [u8; 16] = bytes(&vector["syncId"]).try_into().unwrap();
    let now = vector["now"].as_u64().unwrap();
    let policy = TokenAdmission::new(vec![key.clone()]).unwrap();
    for case in vector["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let token = bytes(&case["token"]);
        let checked = policy.check(&token, &sync_id, now);
        if case["expect"] == "admitted" {
            let subject = bytes(&case["subject"]);
            assert_eq!(checked.as_ref(), Some(&subject), "{name}");
            // The token is made the same way.
            let expires = u64::from_be_bytes(token[17..25].try_into().unwrap());
            assert_eq!(
                admission_token(&key, &sync_id, expires, &subject),
                Some(token),
                "{name}"
            );
        } else {
            assert_eq!(checked, None, "{name}");
        }
    }
}
