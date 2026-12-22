//! Entries as another device would send them, made by hand for tests: a long log without
//! writing it on a device first, or one no honest device makes.

use crate::encoding::cbor::Encoder;
use crate::encoding::typed::FieldValue;
use crate::storage::op;
use crate::{Database, Entry};

/// A transaction of one write to the record `k`.
#[derive(Clone, Debug)]
pub(crate) struct Made {
    /// The device: its id is this number, written 8 times.
    pub device: u16,
    /// The write's number.
    pub number: i64,
    /// The other devices it saw, and up to which write, by device.
    pub saw: Vec<(u16, i64)>,
    pub wall: i64,
    /// Its kind (`storage::kind`).
    pub kind: i64,
    /// The delete rule it records, as the log stores it.
    pub on_delete: i64,
    /// The fields it sets.
    pub set: Vec<(String, FieldValue)>,
}

fn id_of(device: u16) -> [u8; 16] {
    let pair = device.to_be_bytes();
    std::array::from_fn(|i| pair[i % 2])
}

impl Made {
    /// The entry, made under version `schema` of `db`'s chain. Each change records the rule
    /// that version gives its field.
    pub fn entry(&self, db: &Database, collection: &str, schema: u32) -> Entry {
        let id = db.view(collection).unwrap().id;
        let view = db.view_at(schema, id).unwrap();
        let mut e = Encoder::new();
        e.array(6);
        e.bytes(&id_of(self.device));
        e.integer(self.number);
        e.map(self.saw.len());
        for (device, number) in &self.saw {
            e.bytes(&id_of(*device));
            e.integer(*number);
        }
        e.integer(i64::from(schema));
        e.bytes(&db.chain.hash(schema));
        e.array(1);
        e.array(7);
        e.integer(self.wall);
        e.integer(0);
        e.integer(self.kind);
        e.integer(id);
        e.text("k");
        e.integer(self.on_delete);
        let mut set: Vec<_> = self.set.iter().map(|(f, v)| (view.ids[f], f, v)).collect();
        set.sort_unstable_by_key(|(field, _, _)| *field);
        e.array(set.len());
        for (field, path, value) in set {
            e.array(4);
            e.integer(field);
            e.integer(op::SET);
            e.text(&view.def.fields[path].rule.as_ref().unwrap().name());
            e.raw(&value.to_cbor());
        }
        Entry::from_bytes(e.into_bytes())
    }
}
