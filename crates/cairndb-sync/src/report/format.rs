//! A report's bytes (`spec/sync.md` section 8.1): the clear header, the content in deterministic
//! CBOR, the signed message, the padded plaintext and the sealed object; and reading one back
//! with the checks a receiving device makes.

use std::collections::BTreeMap;

use cairndb_crypto::{
    Error as CryptoError, Key, ObjectKind, PrivateKeys, RandomSource, SUITE_1, SignatureLabel,
    open as open_seal, seal,
};

use crate::batch::{Received, Waiting};
use crate::cbor::Item;
use crate::device_list::{DeviceId, DeviceList, Fingerprint, Hash, SyncId};
use crate::error::{Error, SendError};
use crate::keys::EpochKeys;
use crate::padded::{pad, unpad};

/// The length of a report's clear header: `0x04 || suite (u16) || sync id || epoch (u32) ||
/// fingerprint || sequence (u64)`.
pub const REPORT_HEADER_LENGTH: usize = 1 + 2 + 16 + 4 + 32 + 8;

/// The longest sealed report, in bytes: 64 KiB (`spec/sync.md` section 14).
pub const MAX_REPORT_BYTES: usize = 64 << 10;

/// The clear header of a report, which the relay reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReportHeader {
    /// The suite the report is sealed in.
    pub suite: u16,
    /// The database's sync id.
    pub sync_id: SyncId,
    /// The epoch whose key sealed it.
    pub epoch: u32,
    /// The fingerprint of the device that made it.
    pub fingerprint: Fingerprint,
    /// Its sequence number: the relay keeps the highest per device.
    pub sequence: u64,
}

impl ReportHeader {
    /// Reads a report's header: the kind byte, then the suite.
    ///
    /// # Errors
    ///
    /// [`Error::Tampered`] when the object does not start with the kind byte `0x04` or is
    /// shorter than a header; [`Error::UnsupportedSuite`] when its suite is not suite 1.
    pub fn read(object: &[u8]) -> Result<Self, Error> {
        ObjectKind::Report
            .check(object)
            .map_err(|_| Error::Tampered)?;
        let suite = object
            .get(1..3)
            .map(|suite| u16::from_be_bytes([suite[0], suite[1]]))
            .ok_or(Error::Tampered)?;
        if suite != SUITE_1 {
            return Err(Error::UnsupportedSuite);
        }
        let header: &[u8; REPORT_HEADER_LENGTH] = object.first_chunk().ok_or(Error::Tampered)?;
        Ok(Self {
            suite,
            sync_id: field(header, 3),
            epoch: u32::from_be_bytes(field(header, 19)),
            fingerprint: field(header, 23),
            sequence: u64::from_be_bytes(field(header, 55)),
        })
    }

    /// The header's bytes.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; REPORT_HEADER_LENGTH] {
        let mut header = [0; REPORT_HEADER_LENGTH];
        header[0] = ObjectKind::Report.byte();
        header[1..3].copy_from_slice(&self.suite.to_be_bytes());
        header[3..19].copy_from_slice(&self.sync_id);
        header[19..23].copy_from_slice(&self.epoch.to_be_bytes());
        header[23..55].copy_from_slice(&self.fingerprint);
        header[55..].copy_from_slice(&self.sequence.to_be_bytes());
        header
    }
}

/// What a report says (8.1): `[fingerprint, sequence, time, held, heads, schema, quarantined,
/// refused, missing, leaving]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Content {
    /// The fingerprint of the device that made it.
    pub fingerprint: Fingerprint,
    /// Its sequence: the larger of the previous one plus one and the time.
    pub sequence: u64,
    /// When it was made, in milliseconds since 1970.
    pub time: u64,
    /// For every device id, the highest batch of the device's batch vector and that batch's
    /// hash; for its own ids, the batches it has sealed.
    pub held: BTreeMap<DeviceId, (u64, Hash)>,
    /// The heads of the device list it holds, sorted.
    pub heads: Vec<Hash>,
    /// The newest schema version it holds.
    pub schema: u64,
    /// How many transactions it has quarantined.
    pub quarantined: u64,
    /// The device ids whose transactions it refuses with `writeIdReused`, sorted.
    pub refused: Vec<DeviceId>,
    /// The epoch entries whose key it lacks, by epoch and key check value, sorted.
    pub missing: Vec<(u32, [u8; 32])>,
    /// It waits to leave the database until another device reports that it holds what it holds
    /// (7.7).
    pub leaving: bool,
}

impl Content {
    /// The content's deterministic CBOR.
    ///
    /// # Panics
    ///
    /// When `heads`, `refused` or `missing` is not sorted with no repeats, as the spec asks.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        assert!(is_sorted(&self.heads), "heads are sorted");
        assert!(is_sorted(&self.refused), "refused ids are sorted");
        assert!(is_sorted(&self.missing), "missing epochs are sorted");
        Item::Array(vec![
            bytes(&self.fingerprint),
            Item::Unsigned(self.sequence),
            Item::Unsigned(self.time),
            Item::Map(
                self.held
                    .iter()
                    .map(|(id, (number, hash))| {
                        (
                            bytes(id),
                            Item::Array(vec![Item::Unsigned(*number), bytes(hash)]),
                        )
                    })
                    .collect(),
            ),
            Item::Array(self.heads.iter().map(|head| bytes(head)).collect()),
            Item::Unsigned(self.schema),
            Item::Unsigned(self.quarantined),
            Item::Array(self.refused.iter().map(|id| bytes(id)).collect()),
            Item::Array(
                self.missing
                    .iter()
                    .map(|(epoch, check)| {
                        Item::Array(vec![Item::Unsigned(u64::from(*epoch)), bytes(check)])
                    })
                    .collect(),
            ),
            Item::Bool(self.leaving),
        ])
        .encode()
    }

    /// Reads a content, refusing any other form.
    ///
    /// # Errors
    ///
    /// [`Error::Malformed`] when the bytes are not a report's content in deterministic CBOR,
    /// with its fields' lengths, its lists sorted and its epochs under 2^32.
    pub fn decode(content: &[u8]) -> Result<Self, Error> {
        let Item::Array(items) = Item::decode(content).map_err(|_| Error::Malformed)? else {
            return Err(Error::Malformed);
        };
        let [
            fingerprint,
            sequence,
            time,
            Item::Map(held),
            Item::Array(heads),
            schema,
            quarantined,
            Item::Array(refused),
            Item::Array(missing),
            Item::Bool(leaving),
        ] = <[Item; 10]>::try_from(items).map_err(|_| Error::Malformed)?
        else {
            return Err(Error::Malformed);
        };
        let held = held
            .into_iter()
            .map(|(id, value)| {
                let Item::Array(pair) = value else {
                    return Err(Error::Malformed);
                };
                let [number, hash] = <[Item; 2]>::try_from(pair).map_err(|_| Error::Malformed)?;
                Ok((fixed(&id)?, (unsigned(&number)?, fixed(&hash)?)))
            })
            .collect::<Result<_, _>>()?;
        let heads: Vec<Hash> = heads.iter().map(fixed).collect::<Result<_, _>>()?;
        let refused: Vec<DeviceId> = refused.iter().map(fixed).collect::<Result<_, _>>()?;
        let missing: Vec<(u32, [u8; 32])> = missing
            .into_iter()
            .map(|pair| {
                let Item::Array(pair) = pair else {
                    return Err(Error::Malformed);
                };
                let [epoch, check] = <[Item; 2]>::try_from(pair).map_err(|_| Error::Malformed)?;
                let epoch = u32::try_from(unsigned(&epoch)?).map_err(|_| Error::Malformed)?;
                Ok((epoch, fixed(&check)?))
            })
            .collect::<Result<_, _>>()?;
        if !is_sorted(&heads) || !is_sorted(&refused) || !is_sorted(&missing) {
            return Err(Error::Malformed);
        }
        Ok(Self {
            fingerprint: fixed(&fingerprint)?,
            sequence: unsigned(&sequence)?,
            time: unsigned(&time)?,
            held,
            heads,
            schema: unsigned(&schema)?,
            quarantined: unsigned(&quarantined)?,
            refused,
            missing,
            leaving,
        })
    }

    /// The batch numbers of `held`, without their hashes: what stability reads (8.2).
    #[must_use]
    pub fn held_numbers(&self) -> BTreeMap<DeviceId, u64> {
        self.held
            .iter()
            .map(|(id, (number, _))| (*id, *number))
            .collect()
    }
}

/// A signed report: its epoch and content, and the device's signature over the header and the
/// content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    sync_id: SyncId,
    epoch: u32,
    content: Content,
    content_bytes: Vec<u8>,
    signature: Vec<u8>,
}

impl Report {
    /// Signs `content` with the device's `keys`, for sealing under `epoch`: the current epoch,
    /// or the newest whose key the device holds if it lacks the current one. The signature's
    /// randomness comes from `random`.
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    ///
    /// # Panics
    ///
    /// As [`Content::encode`].
    pub fn sign<R: RandomSource + ?Sized>(
        sync_id: SyncId,
        epoch: u32,
        content: Content,
        keys: &PrivateKeys,
        random: &R,
    ) -> Result<Self, R::Error> {
        let content_bytes = content.encode();
        let mut report = Self {
            sync_id,
            epoch,
            content,
            content_bytes,
            signature: Vec::new(),
        };
        report.signature = keys
            .sign(SignatureLabel::Report, &report.signed_fields(), random)?
            .to_vec();
        Ok(report)
    }

    /// The report's clear header.
    #[must_use]
    pub fn header(&self) -> ReportHeader {
        ReportHeader {
            suite: SUITE_1,
            sync_id: self.sync_id,
            epoch: self.epoch,
            fingerprint: self.content.fingerprint,
            sequence: self.content.sequence,
        }
    }

    /// What the report says.
    #[must_use]
    pub fn content(&self) -> &Content {
        &self.content
    }

    /// The device's hybrid signature.
    #[must_use]
    pub fn signature(&self) -> &[u8] {
        &self.signature
    }

    /// The signed message: `"cairndb/s1/report" || 0x00 || header || content`.
    #[must_use]
    pub fn signed_message(&self) -> Vec<u8> {
        [
            SignatureLabel::Report.as_str().as_bytes(),
            &[0],
            &self.signed_fields(),
        ]
        .concat()
    }

    /// Seals the report under `report_key`, its epoch's report key
    /// ([`EpochKeys::report_key`]): the header, then the padded plaintext sealed with the header
    /// as associated data. `padding_minimum` is the app's `paddingMinimum`, already checked.
    ///
    /// # Errors
    ///
    /// [`SendError::Refused`] with [`Error::TooLarge`] when the sealed report would pass 64 KiB,
    /// which every device and relay refuses; [`SendError::Random`] when `random` has no random
    /// bytes to give.
    pub fn seal<R: RandomSource + ?Sized>(
        &self,
        report_key: &Key,
        padding_minimum: u64,
        random: &R,
    ) -> Result<Vec<u8>, SendError<R::Error>> {
        let header = self.header().to_bytes();
        let sealed = seal(
            report_key,
            &header,
            &self.plaintext(padding_minimum),
            random,
        )
        .map_err(SendError::Random)?;
        let object = [&header[..], &sealed].concat();
        // Every device and relay refuses a larger report (8.1): sending it would help no one.
        if object.len() > MAX_REPORT_BYTES {
            return Err(SendError::Refused(Error::TooLarge));
        }
        Ok(object)
    }

    /// Reads a received report with the checks of 8.1: the kind byte and suite, its size, the
    /// sync id, the seal under a key of the header's epoch, the padding, the content's form;
    /// that the header's fingerprint and sequence are the content's; that the device is current
    /// in `list`; and the signature under its keys. Whether the sequence is new is the caller's
    /// to check, against the last report it read from that device.
    ///
    /// # Errors
    ///
    /// [`Error::Tampered`] for a wrong kind byte, another sync id, a seal that no key of the
    /// epoch opens, padding that is not zeros, or a header that disagrees with the content;
    /// [`Error::UnsupportedSuite`]; [`Error::TooLarge`] beyond [`MAX_REPORT_BYTES`];
    /// [`Error::Malformed`] for content not in its form; [`Error::DeviceRemoved`] when the
    /// device is not current in `list`, removed or not yet known: the caller ignores the report
    /// (8.1), and reads the device's next one once the list holds it; [`Error::BadSignature`].
    /// A report that no held key of its epoch opens waits when the list starts that epoch with
    /// a key not held, the other branch of a fork.
    pub fn take_in(
        object: &[u8],
        keys: &EpochKeys,
        list: &DeviceList,
    ) -> Result<Received<Self>, Error> {
        let header = ReportHeader::read(object)?;
        if object.len() > MAX_REPORT_BYTES {
            return Err(Error::TooLarge);
        }
        if header.sync_id != keys.sync_id() {
            return Err(Error::Tampered);
        }
        if !keys.holds(header.epoch) {
            return Ok(Received::Waiting(Waiting::Key {
                epoch: header.epoch,
            }));
        }
        let (header_bytes, sealed) = object.split_at(REPORT_HEADER_LENGTH);
        let mut plaintext = None;
        for database_key in keys.of_epoch(header.epoch) {
            match open_seal(
                &keys.report_key(database_key, header.epoch),
                header_bytes,
                sealed,
            ) {
                Ok(opened) => {
                    plaintext = Some(opened);
                    break;
                }
                Err(CryptoError::Commitment) => {}
                Err(_) => return Err(Error::Tampered),
            }
        }
        let Some(plaintext) = plaintext else {
            // As for batches: wait for the other branch's key of a fork, else refuse.
            return if keys.lacks_one_of(header.epoch, &list.opening_key_checks(header.epoch)) {
                Ok(Received::Waiting(Waiting::Key {
                    epoch: header.epoch,
                }))
            } else {
                Err(Error::Tampered)
            };
        };
        let inner = unpad(&plaintext).ok_or(Error::Tampered)?;
        let Item::Array(inner) = Item::decode(inner).map_err(|_| Error::Malformed)? else {
            return Err(Error::Malformed);
        };
        let [Item::Bytes(content_bytes), Item::Bytes(signature)] =
            <[Item; 2]>::try_from(inner).map_err(|_| Error::Malformed)?
        else {
            return Err(Error::Malformed);
        };
        let content = Content::decode(&content_bytes)?;
        if content.fingerprint != header.fingerprint || content.sequence != header.sequence {
            return Err(Error::Tampered);
        }
        if !list.state().is_current(&header.fingerprint) {
            return Err(Error::DeviceRemoved);
        }
        let report = Self {
            sync_id: header.sync_id,
            epoch: header.epoch,
            content,
            content_bytes,
            signature,
        };
        list.public_keys(&header.fingerprint)
            .ok_or(Error::BadSignature)?
            .verify(
                SignatureLabel::Report,
                &report.signed_fields(),
                &report.signature,
            )
            .map_err(|_| Error::BadSignature)?;
        Ok(Received::Ready(report))
    }

    /// The plaintext: `length (u32) || inner`, padded with zeros, where `inner` is the CBOR
    /// array `[content, signature]`.
    pub(crate) fn plaintext(&self, padding_minimum: u64) -> Vec<u8> {
        let inner = Item::Array(vec![
            Item::Bytes(self.content_bytes.clone()),
            Item::Bytes(self.signature.clone()),
        ])
        .encode();
        pad(&inner, padding_minimum)
    }

    /// The report with a given signature, for the vectors' placeholder.
    #[cfg(test)]
    pub(crate) fn with_signature(
        sync_id: SyncId,
        epoch: u32,
        content: Content,
        signature: Vec<u8>,
    ) -> Self {
        Self {
            sync_id,
            epoch,
            content_bytes: content.encode(),
            content,
            signature,
        }
    }

    fn signed_fields(&self) -> Vec<u8> {
        [&self.header().to_bytes()[..], &self.content_bytes].concat()
    }
}

fn field<const N: usize>(header: &[u8; REPORT_HEADER_LENGTH], at: usize) -> [u8; N] {
    header[at..at + N].try_into().expect("inside the header")
}

fn bytes(bytes: &[u8]) -> Item {
    Item::Bytes(bytes.to_vec())
}

fn fixed<const N: usize>(item: &Item) -> Result<[u8; N], Error> {
    match item {
        Item::Bytes(bytes) => bytes.as_slice().try_into().map_err(|_| Error::Malformed),
        _ => Err(Error::Malformed),
    }
}

fn unsigned(item: &Item) -> Result<u64, Error> {
    match item {
        Item::Unsigned(n) => Ok(*n),
        _ => Err(Error::Malformed),
    }
}

/// Whether a list is in increasing order with no repeats.
fn is_sorted<T: Ord>(list: &[T]) -> bool {
    list.windows(2).all(|pair| pair[0] < pair[1])
}
