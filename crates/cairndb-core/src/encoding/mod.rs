//! Encodings of values: how they are written to the change log, to record columns and to
//! stored schemas.
//!
//! - [`cbor`]: deterministic CBOR, the encoding of values in the change log.
//! - [`json`]: canonical JSON, for stored schemas, schema hashes and array columns.
//! - [`typed`]: values checked against their field's type, in each of those encodings.

pub(crate) mod cbor;
pub(crate) mod json;
pub(crate) mod typed;
