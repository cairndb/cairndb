//! The vectors of encrypted pages and WAL frames: `page-001`, `page-002` and `wal-001`
//! (`spec/encryption.md` sections 5.3 and 5.4). They run natively and in WebAssembly.

mod support;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use std::cell::RefCell;

use cairndb_crypto::{DeriveLabel, Error, Key, PAGE_RESERVED_BYTES, PageKey, derive};
use serde_json::Value;
use support::Fixed;

const PAGE_001: &str = include_str!("../../../spec/vectors/encryption/page-001.json");
const PAGE_002: &str = include_str!("../../../spec/vectors/encryption/page-002.json");
const WAL_001: &str = include_str!("../../../spec/vectors/encryption/wal-001.json");

#[test]
fn page_001_and_page_002() {
    for text in [PAGE_001, PAGE_002] {
        let vector: Value = serde_json::from_str(text).unwrap();
        let id = vector["id"].as_str().unwrap();
        let file_key = key(&vector["fileKey"]);
        let file_id: [u8; 16] = hex(&vector["fileId"]).try_into().unwrap();
        let number = u32::try_from(vector["page"].as_u64().unwrap()).unwrap();
        let page_size = usize::try_from(vector["pageSize"].as_u64().unwrap()).unwrap();
        assert_eq!(
            derive(file_key.as_bytes(), DeriveLabel::FilePages, &file_id).as_bytes(),
            hex(&vector["pageKey"]).as_slice(),
            "{id}"
        );
        let mut aad = vec![0x01, 0x00, 0x01];
        aad.extend_from_slice(&file_id);
        aad.extend_from_slice(&number.to_be_bytes());
        assert_eq!(aad, hex(&vector["aad"]), "{id}");

        let page_key = PageKey::new(&file_key, file_id);
        let plain = hex(&vector["plain"]);
        assert_eq!(plain.len(), page_size, "{id}");
        assert!(
            plain[page_size - PAGE_RESERVED_BYTES..]
                .iter()
                .all(|&b| b == 0)
        );
        let mut page = plain.clone();
        page_key
            .seal_page(
                number,
                &mut page,
                &Fixed(RefCell::new(hex(&vector["nonce"]))),
            )
            .unwrap();
        let disk = hex(&vector["disk"]);
        assert_eq!(page, disk, "{id}");

        let wrong = u32::try_from(vector["wrongPageFails"].as_u64().unwrap()).unwrap();
        let mut moved = disk.clone();
        assert_eq!(
            page_key.open_page(wrong, &mut moved),
            Err(Error::Tag),
            "{id}"
        );
        let mut changed = disk.clone();
        changed[0] ^= 1;
        assert_eq!(
            page_key.open_page(number, &mut changed),
            Err(Error::Tag),
            "{id}"
        );
        page_key.open_page(number, &mut page).unwrap();
        assert_eq!(page, plain, "{id}");
    }
}

#[test]
fn wal_001() {
    let vector: Value = serde_json::from_str(WAL_001).unwrap();
    let file_key = key(&vector["fileKey"]);
    let file_id: [u8; 16] = hex(&vector["fileId"]).try_into().unwrap();
    let index = u32::try_from(vector["frame"].as_u64().unwrap()).unwrap();
    let header = hex(&vector["walHeader"]);
    let salts: [u8; 8] = header[16..24].try_into().unwrap();
    let mut aad = vec![0x02, 0x00, 0x01];
    aad.extend_from_slice(&file_id);
    aad.extend_from_slice(&index.to_be_bytes());
    aad.extend_from_slice(&salts);
    assert_eq!(aad, hex(&vector["aad"]));

    let page_key = PageKey::new(&file_key, file_id);
    let mut plain = hex(&vector["frameHeader"]);
    plain.extend_from_slice(&hex(&vector["page"]));
    let mut frame = plain.clone();
    page_key
        .seal_frame(
            index,
            &salts,
            &mut frame,
            &Fixed(RefCell::new(hex(&vector["nonce"]))),
        )
        .unwrap();
    let disk = hex(&vector["disk"]);
    assert_eq!(frame, disk);

    let other_salts: [u8; 8] = hex(&vector["otherSaltsFail"]).try_into().unwrap();
    let mut copy = disk.clone();
    assert_eq!(
        page_key.open_frame(index, &other_salts, &mut copy),
        Err(Error::Tag)
    );
    assert_eq!(
        page_key.open_frame(index + 1, &salts, &mut copy),
        Err(Error::Tag)
    );
    assert_eq!(
        page_key.open_page(index, &mut copy),
        Err(Error::Tag),
        "a frame does not open as a page"
    );
    page_key.open_frame(index, &salts, &mut frame).unwrap();
    assert_eq!(frame, plain);
}

fn key(value: &Value) -> Key {
    Key::from_bytes(hex(value).try_into().unwrap())
}

/// The bytes of a vector's hexadecimal string.
fn hex(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap();
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}
