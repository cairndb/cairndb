//! Pairing (`spec/sync.md` section 9): the codes a current device makes and a new device reads,
//! the mailbox id and MAC key from a code's secret, and what goes in the mailbox's slots: bodies
//! with a MAC, commitments and their openings, each side's payload and the comparison code.
//! Pure functions and values; the steps, run over the relay's mailbox, are in
//! [`protocol`](crate::protocol) ([`Connection::start_pairing`](crate::protocol::Connection::start_pairing)
//! and [`Connection::pair_with_code`](crate::protocol::Connection::pair_with_code)).
//!
//! - `code`: a scanned code's bytes and a typed code's text, read and written.
//! - `slots`: slot bodies, commitments, payloads and the comparison code.

mod code;
mod slots;
#[cfg(test)]
mod vectors;

pub use code::{MailboxId, ScannedCode, TYPED_CODE_LENGTH, TypedCode};
pub use slots::{
    Answer, Facts, MAX_MAILBOX_BYTES, commitment, comparison_code, device_payload, open_commitment,
    open_slot_body, opening, read_device_payload, slot_body,
};
