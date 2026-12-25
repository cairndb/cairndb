//! The host's status, notices and updates as the JSON the package reads.

use cairndb::sync::{
    ChangeKind, ChangeWait, HostUpdate, Notice, PairingError, PairingUpdate, PendingChange,
    RecoveryUpdate, RemovedBy, StartOverReport, State, Status,
};
use cairndb_sync::protocol::{AttachmentRef, ErrorCode, QuarantineReason};
use serde_json::{Value as JsonValue, json};
use wasm_bindgen::prelude::*;

use crate::convert::hex;
use crate::errors::JsResult;

pub(super) fn to_js(value: &JsonValue) -> JsResult<JsValue> {
    js_sys::JSON::parse(&value.to_string())
}

fn state_name(state: State) -> &'static str {
    match state {
        State::Off => "off",
        State::Joining => "joining",
        State::Connecting => "connecting",
        State::Syncing => "syncing",
        State::UpToDate => "upToDate",
        State::Waiting => "waiting",
        State::Stopped => "stopped",
        _ => "unknown",
    }
}

/// What starting over does, as the package gives it.
pub(super) fn start_over_json(report: &StartOverReport) -> JsonValue {
    json!({
        "token": hex(&report.token),
        "missingAttachments": report.missing_attachments,
        "unreadBatches": report.unread_batches,
        "setAside": report.set_aside.iter().map(|device| json!({
            "fingerprint": device.fingerprint.map(|f| hex(&f)),
            "thisDevice": device.this_device,
            "earlierKeysOfThisDevice": device.earlier_keys_of_this_device,
            "removedBy": device.removed_by.iter().map(removed_by_json).collect::<Vec<_>>(),
            "leftOut": device.left_out,
            "transactions": device.transactions,
            "records": device.records,
            "deleted": device.deleted,
            "firstWrite": device.first_write,
            "lastWrite": device.last_write,
            "staysOut": device.stays_out,
            "dependent": device.dependent,
            "maybeOwn": device.maybe_own,
        })).collect::<Vec<_>>(),
    })
}

fn removed_by_json(by: &RemovedBy) -> JsonValue {
    match by {
        RemovedBy::ThisDevice => json!({ "kind": "thisDevice" }),
        RemovedBy::KeysOfThisDevice => json!({ "kind": "keysOfThisDevice" }),
        RemovedBy::Device(device) => json!({ "kind": "device", "fingerprint": hex(device) }),
        RemovedBy::RecoveryWords => json!({ "kind": "recoveryWords" }),
        _ => json!({ "kind": "unknown" }),
    }
}

/// The status as the package gives it: names as `spec/sync.md` section 15 writes them, ids
/// and fingerprints in hex, times in milliseconds since the Unix epoch.
pub(super) fn status_json(status: &Status) -> JsonValue {
    json!({
        "state": state_name(status.state),
        "pendingUp": status.pending_up,
        "pendingDown": status.pending_down,
        "pendingEntries": status.pending_entries,
        "pendingAttachments": {
            "streams": status.pending_attachments.streams,
            "bytes": status.pending_attachments.bytes,
        },
        "change": status.change.as_ref().map(change_json),
        "needsWords": status.needs_words,
        "snapshot": status.snapshot.map(|id| hex(&id)),
        "waitingFor": {
            "transactions": status.waiting_for.transactions,
            "deviceIds": status.waiting_for.device_ids.iter().map(|id| hex(id)).collect::<Vec<_>>(),
        },
        "lastExchange": status.last_exchange,
        "error": status.error.as_ref().map(|e| json!({
            "name": e.name,
            "relayCode": e.code.map(ErrorCode::name),
            "retryAt": e.retry_at,
        })),
        "notices": status.notices.iter().map(notice_json).collect::<Vec<_>>(),
        "devices": status.devices.iter().map(|d| json!({
            "fingerprint": hex(&d.fingerprint),
            "deviceIds": d.device_ids.iter().map(|id| hex(id)).collect::<Vec<_>>(),
            "thisDevice": d.this_device,
            "current": d.current,
            "added": d.added.iter().map(|f| hex(f)).collect::<Vec<_>>(),
            "removedAt": d.removed_at,
            "reportTime": d.report_time,
            "reportSchema": d.report_schema,
            "earlierKeysOfThisDevice": d.earlier_keys_of_this_device,
            "holdsBackSnapshots": d.holds_back_snapshots,
        })).collect::<Vec<_>>(),
    })
}

fn change_json(change: &PendingChange) -> JsonValue {
    json!({
        "kind": match change.kind {
            ChangeKind::Remove => "remove",
            ChangeKind::Leave => "leave",
            ChangeKind::Reset => "reset",
            _ => "unknown",
        },
        "devices": change.devices.iter().map(|f| hex(f)).collect::<Vec<_>>(),
        "keep": change.keep.iter().map(|f| hex(f)).collect::<Vec<_>>(),
        "waitsFor": match change.waits_for {
            ChangeWait::Connection => "connection",
            ChangeWait::Words => "words",
            ChangeWait::Batches => "batches",
            ChangeWait::Unproven => "unproven",
            ChangeWait::Loading => "loading",
            ChangeWait::OwnWrites => "ownWrites",
            ChangeWait::Attachments => "attachments",
            ChangeWait::OtherDevice => "otherDevice",
            ChangeWait::Relay => "relay",
            _ => "unknown",
        },
        "missing": change.missing.iter().map(|(device, batches)| json!({
            "fingerprint": hex(device), "batches": batches,
        })).collect::<Vec<_>>(),
        "notUploaded": change.not_uploaded.iter().map(|refused| json!({
            "attachments": attachments_json(&refused.attachments), "reason": refused.reason,
        })).collect::<Vec<_>>(),
    })
}

fn notice_json(notice: &Notice) -> JsonValue {
    match notice {
        Notice::DeviceRemoved => json!({ "kind": "deviceRemoved" }),
        Notice::NeedsReset => json!({ "kind": "needsReset" }),
        Notice::ResetAdvised => json!({ "kind": "resetAdvised" }),
        Notice::Reinstated => json!({ "kind": "reinstated" }),
        Notice::ResetNotMade { reason } => json!({ "kind": "resetNotMade", "reason": reason }),
        Notice::BatchesLeftOut { device, batches } => {
            json!({ "kind": "batchesLeftOut", "device": hex(device), "batches": batches })
        }
        Notice::OnlyInThisCopy { device, changes } => {
            json!({ "kind": "onlyInThisCopy", "device": hex(device), "changes": changes })
        }
        Notice::RemovalUndone { device, by } => {
            json!({ "kind": "removalUndone", "device": hex(device), "by": hex(by) })
        }
        Notice::SnapshotOfRemovedDevice { device } => {
            json!({ "kind": "snapshotOfRemovedDevice", "device": hex(device) })
        }
        Notice::BatchConflict { device_id, number } => {
            json!({ "kind": "batchConflict", "deviceId": hex(device_id), "number": number })
        }
        Notice::Equivocation { device_id, number } => {
            json!({ "kind": "equivocation", "deviceId": hex(device_id), "number": number })
        }
        Notice::ForkSuspected { device } => {
            json!({ "kind": "forkSuspected", "device": hex(device) })
        }
        Notice::KeyNotRecovered { epoch } => json!({ "kind": "keyNotRecovered", "epoch": epoch }),
        Notice::RelayFault { device_id, number } => {
            json!({ "kind": "relayFault", "deviceId": hex(device_id), "number": number })
        }
        Notice::BatchRefused {
            device_id,
            number,
            error,
        } => json!({
            "kind": "batchRefused", "deviceId": hex(device_id), "number": number, "error": error,
        }),
        Notice::Quarantined {
            transactions,
            reason,
        } => json!({
            "kind": "quarantined",
            "transactions": transactions,
            "reason": match reason {
                QuarantineReason::Removed => "removed",
                _ => "unknown",
            },
        }),
        Notice::InvalidEntry { hash, error } => json!({
            "kind": "invalidEntry", "hash": hash.map(|h| hex(&h)), "error": error,
        }),
        Notice::UnsupportedVersion => json!({ "kind": "unsupportedVersion" }),
        Notice::SnapshotNotTaken {
            snapshot_id,
            reason,
        } => json!({
            "kind": "snapshotNotTaken", "snapshot": hex(snapshot_id), "reason": reason,
        }),
        Notice::AttachmentNotUploaded {
            attachments,
            reason,
        } => json!({
            "kind": "attachmentNotUploaded",
            "attachments": attachments_json(attachments),
            "reason": reason,
        }),
        Notice::AttachmentNotDownloaded {
            attachments,
            reason,
        } => json!({
            "kind": "attachmentNotDownloaded",
            "attachments": attachments_json(attachments),
            "reason": reason,
        }),
        _ => json!({ "kind": "unknown" }),
    }
}

/// Attachments by name, for the app to find them.
fn attachments_json(attachments: &[AttachmentRef]) -> JsonValue {
    attachments
        .iter()
        .map(|a| json!({ "collection": a.collection, "key": a.key, "id": a.id }))
        .collect()
}

fn pairing_error_json(error: PairingError) -> JsonValue {
    json!({ "code": error.name(), "reason": error.reason() })
}

/// An update for the app, as `{ kind, ... }`.
pub(super) fn update_json(update: &HostUpdate) -> JsonValue {
    match update {
        HostUpdate::Pairing { pairing, update } => {
            let mut value = match update {
                PairingUpdate::AsksToJoin {
                    fingerprint,
                    comparison,
                } => json!({
                    "kind": "asksToJoin", "fingerprint": hex(fingerprint), "comparison": comparison,
                }),
                PairingUpdate::Compare { comparison } => {
                    json!({ "kind": "compare", "comparison": comparison })
                }
                PairingUpdate::Added { fingerprint } => {
                    json!({ "kind": "added", "fingerprint": hex(fingerprint) })
                }
                PairingUpdate::Joining { sync_id, .. } => {
                    json!({ "kind": "joining", "syncId": hex(sync_id) })
                }
                PairingUpdate::Failed { error, added } => json!({
                    "kind": "failed",
                    "error": pairing_error_json(*error),
                    "added": added.map(|f| hex(&f)),
                }),
                _ => json!({ "kind": "unknown" }),
            };
            value["type"] = "pairing".into();
            value["pairing"] = pairing.0.into();
            value
        }
        HostUpdate::AttachmentDownloaded { attachments, .. } => json!({
            "type": "attachmentDownloaded", "attachments": attachments_json(attachments),
        }),
        HostUpdate::Recovery(update) => {
            let mut value = match update {
                RecoveryUpdate::Joining { sync_id, .. } => {
                    json!({ "kind": "joining", "syncId": hex(sync_id) })
                }
                RecoveryUpdate::Several { databases } => json!({
                    "kind": "several",
                    "databases": databases
                        .iter()
                        .map(|found| json!({ "syncId": hex(&found.sync_id) }))
                        .collect::<Vec<_>>(),
                }),
                RecoveryUpdate::Failed { error } => {
                    json!({ "kind": "failed", "reason": error.name() })
                }
                _ => json!({ "kind": "unknown" }),
            };
            value["type"] = "recovery".into();
            value
        }
        HostUpdate::AdmissionNeeded { sync_id, .. } => {
            json!({ "type": "admissionNeeded", "syncId": hex(sync_id) })
        }
        HostUpdate::IdentityNeeded => json!({ "type": "identityNeeded" }),
        HostUpdate::JoinFailed(error) => {
            json!({ "type": "joinFailed", "error": pairing_error_json(*error) })
        }
        _ => json!({ "type": "unknown" }),
    }
}
