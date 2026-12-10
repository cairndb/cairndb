//! Live queries as JavaScript sees them: subscribing, and the events and `slowQuery` warnings
//! taken from the database.

use std::cell::RefCell;

use cairndb::{LiveChange, LiveEvent, LiveResult, SlowQuery};
use js_sys::{Array, Object};
use wasm_bindgen::prelude::*;

use crate::callbacks::failure_event;
use crate::convert::{array_items, error_to_js, record_to_js, records_to_js, set};
use crate::convert::{float, usize_float};
use crate::database::{Subscription, WasmDatabase};
use crate::errors::{JsResult, invalid, js};
use crate::ops::{query_from_json, read_from};

thread_local! {
    /// `slowQuery` warnings not yet taken, by database.
    pub(crate) static SLOW: RefCell<Vec<(u32, SlowQuery)>> = const { RefCell::new(Vec::new()) };
}

/// A live update as JavaScript receives it.
pub(crate) fn live_event_to_js(subscription: u32, event: &LiveEvent) -> JsValue {
    let object = Object::new();
    set(
        &object,
        "subscription",
        &JsValue::from_f64(f64::from(subscription)),
    );
    match event {
        LiveEvent::Update(update) => {
            set(&object, "type", &JsValue::from_str("live"));
            match &update.result {
                LiveResult::Records(records) => {
                    set(&object, "records", &records_to_js(records));
                }
                LiveResult::Count(n) => set(&object, "count", &JsValue::from_f64(float(*n))),
                // A result a later core adds; this crate is built with its own core, which
                // has none yet.
                _ => {}
            }
            let changes: Array = update.changes.iter().map(change_to_js).collect();
            set(&object, "changes", &changes);
        }
        LiveEvent::Ended(error) => {
            set(&object, "type", &JsValue::from_str("ended"));
            set(&object, "error", &error_to_js(error));
        }
        // An event a later core adds, as for the result above.
        _ => set(&object, "type", &JsValue::from_str("unknown")),
    }
    object.into()
}

/// The changes from one result of a live `find` or `findOne` to the next (`spec/query.md`
/// section 11), as the core computes them: for a tab whose live query a new leading tab started
/// again, between the last result the page got and the first from the new tab. Both are lists
/// of records as live events give them; an added or changed record is the one `after` holds.
/// No change means the two results are the same.
///
/// # Errors
///
/// `invalidValue` if either list is not a list of records in that form.
#[wasm_bindgen(js_name = liveChanges)]
pub fn live_changes(before: &JsValue, after: &JsValue) -> JsResult<Array> {
    let read = |list: &JsValue| -> Result<(Vec<JsValue>, Vec<cairndb::Record>), cairndb::Error> {
        let items = array_items(list)?.ok_or_else(|| invalid("a result must be an array"))?;
        let records = items
            .iter()
            .map(crate::convert::record_from_js)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, records))
    };
    let (_, old) = read(before).map_err(|e| js(&e))?;
    let (given, new) = read(after).map_err(|e| js(&e))?;
    Ok(LiveChange::between(&old, &new)
        .iter()
        .map(|change| {
            let object = change_to_js(change);
            // The record as the page was given it, not as read back.
            if let LiveChange::Added { index, .. } | LiveChange::Changed { index, .. } = change {
                set(
                    object.unchecked_ref(),
                    "record",
                    given.get(*index).unwrap_or(&JsValue::UNDEFINED),
                );
            }
            object
        })
        .collect())
}

pub(crate) fn change_to_js(change: &LiveChange) -> JsValue {
    let object = Object::new();
    let index = |n: usize| JsValue::from_f64(usize_float(n));
    match change {
        LiveChange::Added { index: i, record } => {
            set(&object, "type", &JsValue::from_str("added"));
            set(&object, "index", &index(*i));
            set(&object, "record", &record_to_js(record));
        }
        LiveChange::Removed { index: i, key } => {
            set(&object, "type", &JsValue::from_str("removed"));
            set(&object, "index", &index(*i));
            set(&object, "key", &JsValue::from_str(key));
        }
        LiveChange::Moved { key, from, to } => {
            set(&object, "type", &JsValue::from_str("moved"));
            set(&object, "key", &JsValue::from_str(key));
            set(&object, "from", &index(*from));
            set(&object, "to", &index(*to));
        }
        LiveChange::Changed { index: i, record } => {
            set(&object, "type", &JsValue::from_str("changed"));
            set(&object, "index", &index(*i));
            set(&object, "record", &record_to_js(record));
        }
    }
    object.into()
}

#[wasm_bindgen(js_class = Db)]
impl WasmDatabase {
    /// Subscribes to a live `read` (`find`, `findOne` or `count`) and returns its number. Its
    /// first result is among the next [`WasmDatabase::take_events`].
    ///
    /// # Errors
    ///
    /// As [`WasmDatabase::find`]: an invalid query is refused here.
    pub fn subscribe(&mut self, collection: &str, query: &str, read: &str) -> JsResult<u32> {
        let (live, events) = query_from_json(query, None)
            .and_then(|q| {
                let read = read_from(read)?;
                self.db_mut()?.subscribe_channel(collection, &q, read)
            })
            .map_err(|e| js(&e))?;
        let number = self.next_subscription;
        self.next_subscription += 1;
        self.subscriptions
            .insert(number, Subscription { live, events });
        Ok(number)
    }

    /// Ends a live query. Returns whether it was running.
    pub fn unsubscribe(&mut self, subscription: u32) -> bool {
        let Some(s) = self.subscriptions.remove(&subscription) else {
            return false;
        };
        self.inner.as_mut().is_some_and(|db| db.unsubscribe(s.live))
    }

    /// The events since the last call, in order: live updates (`{ type: "live", subscription,
    /// records | count, changes }`), ended live queries (`{ type: "ended", subscription, error
    /// }`), custom rule failures (`ruleFailure`), quarantines (`quarantine`), failed migration
    /// translations (`migrationFailed`) and `slowQuery` warnings.
    #[wasm_bindgen(js_name = takeEvents)]
    pub fn take_events(&mut self) -> Array {
        let events = Array::new();
        let mut ended = Vec::new();
        for (&number, subscription) in &self.subscriptions {
            while let Ok(event) = subscription.events.try_recv() {
                if matches!(event, LiveEvent::Ended(_)) {
                    ended.push(number);
                }
                events.push(&live_event_to_js(number, &event));
            }
        }
        for number in ended {
            self.subscriptions.remove(&number);
        }
        if let Some(db) = self.inner.as_mut() {
            for failure in db.take_rule_failures() {
                let object = Object::new();
                set(&object, "type", &JsValue::from_str("ruleFailure"));
                set(
                    &object,
                    "collection",
                    &JsValue::from_str(&failure.collection),
                );
                set(&object, "key", &JsValue::from_str(&failure.key));
                set(&object, "field", &JsValue::from_str(&failure.field));
                set(&object, "rule", &JsValue::from_str(&failure.rule));
                set(&object, "message", &JsValue::from_str(&failure.message));
                events.push(&object);
            }
            for report in db.take_quarantine_reports() {
                let object = Object::new();
                set(&object, "type", &JsValue::from_str("quarantine"));
                set(
                    &object,
                    "version",
                    &JsValue::from_f64(f64::from(report.version)),
                );
                set(
                    &object,
                    "transactions",
                    &JsValue::from_f64(usize_float(report.transactions)),
                );
                set(&object, "own", &JsValue::from_bool(report.own));
                events.push(&object);
            }
            for failure in db.take_migration_failures() {
                events.push(&failure_event(&failure));
            }
        }
        let id = self.id;
        let slow: Vec<SlowQuery> = SLOW.with(|s| {
            let mut all = s.borrow_mut();
            let (mine, others): (Vec<_>, Vec<_>) = all.drain(..).partition(|(db, _)| *db == id);
            *all = others;
            mine.into_iter().map(|(_, q)| q).collect()
        });
        for warning in slow {
            let object = Object::new();
            set(&object, "type", &JsValue::from_str("slowQuery"));
            set(
                &object,
                "collection",
                &JsValue::from_str(&warning.collection),
            );
            let fields: Array = warning
                .fields
                .iter()
                .map(|f| JsValue::from_str(f))
                .collect();
            set(&object, "fields", &fields);
            let index: Array = warning
                .suggested_index
                .iter()
                .map(|f| JsValue::from_str(f))
                .collect();
            set(&object, "suggestedIndex", &index);
            set(&object, "message", &JsValue::from_str(&warning.to_string()));
            events.push(&object);
        }
        events
    }
}
