//! Adding a checked write to the change log: its clock reading, its changes, and its record
//! computed again, or updated in place for a plain local edit.

use rusqlite::params;

use super::Transaction;
use crate::database::{View, write_number_to_i64};
use crate::error::Result;
use crate::merge::clock;
use crate::merge::exchange::{attachments_bound, transaction_bound, write_bound};
use crate::schema::Rule;
use crate::schema::chain::FieldId;
use crate::storage::derived;
use crate::storage::kind;

/// An empty CBOR map: what a local-only transaction saw.
const EMPTY_MAP: [u8; 1] = [0xa0];

/// One change of a write, before it is stored.
pub(crate) struct Change {
    pub field: FieldId,
    pub op: i64,
    pub rule: Option<Rule>,
    pub value: Vec<u8>,
}

/// One attachment change of a write, before it is stored (`spec/storage.md` section 15.2).
pub(crate) struct AttachmentChange {
    /// The attachment id.
    pub id: String,
    /// The collection's attachment rule: `keepBoth` or `lastWins`.
    pub rule: Rule,
    /// The attachment's CBOR, or CBOR `null` for a removal.
    pub value: Vec<u8>,
}

impl Transaction<'_> {
    /// The next clock reading (`spec/merge-rules.md` section 3.2), as [`clock::tick`] gives it.
    fn tick(&mut self) -> Result<(i64, i64)> {
        self.clock = clock::tick(self.clock, self.db.platform.now())?;
        Ok(self.clock)
    }

    /// The lane a write of at most `bytes` bytes goes to, local-only or shared, as its `dev`,
    /// the write number before the lane's first write, and its row in `cairn_transactions`,
    /// added if the lane has none yet. A transaction that splits when full is sealed first if
    /// the write would make it too large.
    fn lane_for(&mut self, local: bool, bytes: usize) -> Result<(i64, u64, i64)> {
        if !local && self.full_before(bytes) {
            self.seal().inspect_err(|_| self.seal_failed = true)?;
        }
        let db = self.db;
        let numbers = self.numbers;
        let (dev, held, lane) = if local {
            (db.local.dev, numbers.local_held, &mut self.local)
        } else {
            (numbers.device_row, numbers.held, &mut self.shared)
        };
        if let Some(txn) = lane.txn {
            return Ok((dev, held, txn));
        }
        // `last` and the digest are set when the transaction is sealed. A local-only
        // transaction saw no other device: it is never sent (`spec/storage.md` 4.7).
        let first = write_number_to_i64(held + 1)?;
        let saw = if local {
            EMPTY_MAP.to_vec()
        } else {
            db.saw_excluding(&numbers.device)?
        };
        db.conn.execute(
            "INSERT INTO cairn_transactions (dev, first, last, saw, schema, hash, digest)
             VALUES (?1, ?2, ?2, ?3, ?4, ?5, x'')",
            params![
                dev,
                first,
                saw,
                db.version,
                db.chain.hash(db.version).to_vec()
            ],
        )?;
        lane.bytes = transaction_bound(saw.len());
        let txn = db.conn.last_insert_rowid();
        lane.txn = Some(txn);
        Ok((dev, held, txn))
    }

    /// Adds a checked write to the log and computes its record again.
    pub(crate) fn push(
        &mut self,
        view: &View<'_>,
        write_kind: i64,
        key: &str,
        changes: Vec<Change>,
    ) -> Result<()> {
        self.push_with_attachments(view, write_kind, key, changes, Vec::new())
    }

    /// Adds a checked write with attachment changes to the log and computes its record again.
    pub(crate) fn push_with_attachments(
        &mut self,
        view: &View<'_>,
        write_kind: i64,
        key: &str,
        mut changes: Vec<Change>,
        mut attachments: Vec<AttachmentChange>,
    ) -> Result<()> {
        changes.sort_by_key(|c| c.field);
        attachments.sort_by(|a, b| a.id.as_bytes().cmp(b.id.as_bytes()));
        // A local update sees every write the device holds: it changes the values and conflicts
        // of the fields it writes, and the record's existence only through an open delete
        // (its `onDelete` can differ from theirs), which is checked after it is computed.
        let edit = matches!(write_kind, kind::UPDATE | kind::RESOLVE);
        if edit && attachments.is_empty() {
            self.touched
                .fields(view.id, key, changes.iter().map(|c| c.field));
        } else {
            self.touched.whole(view.id, key);
        }
        let (wall, count) = self.tick()?;
        let db = self.db;
        let bytes = write_bound(
            key.len(),
            changes
                .iter()
                .map(|c| (c.rule.as_ref().map(|r| r.name().len()), c.value.len())),
        ) + attachments_bound(
            attachments
                .iter()
                .map(|a| (a.id.len(), a.rule.name().len(), a.value.len())),
        );
        let (dev, held, txn) = self.lane_for(view.def.local, bytes)?;
        let lane = if view.def.local {
            &mut self.local
        } else {
            &mut self.shared
        };
        lane.writes += 1;
        lane.bytes += bytes;
        let number = write_number_to_i64(held + lane.writes)?;
        db.conn
            .prepare_cached(
                "INSERT INTO cairn_writes (dev, number, txn, wall, count, kind, collection, key, onDelete)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute(params![
                dev,
                number,
                txn,
                wall,
                count,
                write_kind,
                view.id,
                key,
                view.def.on_delete as i64
            ])?;
        for change in &changes {
            let rule = change
                .rule
                .as_ref()
                .map(|r| db.rule_number_by_name(&r.name()))
                .transpose()?;
            db.conn
                .prepare_cached(
                    "INSERT INTO cairn_changes (dev, number, field, op, rule, value)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    dev,
                    number,
                    change.field,
                    change.op,
                    rule,
                    change.value
                ])?;
        }
        for attachment in &attachments {
            let rule = db.rule_number_by_name(&attachment.rule.name())?;
            db.conn
                .prepare_cached(
                    "INSERT INTO cairn_attachment_changes (dev, number, id, rule, value, address)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    dev,
                    number,
                    attachment.id,
                    rule,
                    attachment.value,
                    crate::attachment::address_of(&attachment.value)?.map(|a| a.to_vec())
                ])?;
        }
        if attachments.is_empty() && derived::local_edit(db, view, key, write_kind, &changes, dev)?
        {
            // The shortcut changes no record's existence.
            return Ok(());
        }
        // The log rows just added leave the record table as it was.
        let existed = if edit {
            Some(self.exists(view, key)?)
        } else {
            None
        };
        let derived = derived::compute(db, view, key)?;
        derived::write(db, view, key, &derived)?;
        if let Some(before) = existed
            && before != self.exists(view, key)?
        {
            self.touched.whole(view.id, key);
        }
        Ok(())
    }
}
