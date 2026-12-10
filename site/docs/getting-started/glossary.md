---
title: Glossary
---

# Glossary

The words these pages use, each in one sentence. Every page uses them in these senses only.

**Base.** The value a field had before two devices changed it at the same time.

**Change.** One thing a device does to the data: an insert, an update, a delete, an addition to a counter or a set, or resolving a conflict.

**Collection.** A group of records of the same kind, like a table: `products` or `orders`.

**Conflict.** The state of a field that two devices changed to different values at the same time, under the merge rule `keepBoth` (or a custom rule that failed): CairnDB keeps both values until your app chooses one.

**Counter.** A field that holds a whole number (or an exact decimal) that devices change only by adding or subtracting, so that every change counts.

**Cursor.** A position after the last record of a query result, which you give back to get the next page.

**Database.** Everything one app keeps on one device under one name: its collections and their records.

**Delete conflict.** The state of a record that one device deleted while another changed it, under `onDelete: "keepBoth"`: the record stays until your app keeps or deletes it.

**Development mode.** A database option for your app's debug builds: it warns about slow queries and makes a failing migration function stop the database from opening.

**Device.** One copy of a database on one machine: a browser profile, a phone, a laptop.

**Device id.** A random number that a database gets when it is created on a device, which tells that copy's changes apart from other devices'.

**Field.** One named value in a record, such as `name` or `price`, with a type.

**Field path.** The name of a field inside a nested object, with dots: `supplier.country`.

**Functions build.** A name you give the current version of your custom rules and migration functions; changing it makes failed migrations run again.

**Hint.** A short sentence that every error carries, saying how to fix it.

**History.** The list of changes made to a record, which you can read back: what changed, when, and on which device.

**Index.** A sorted list of the values of one or more fields, which lets a query find records without reading the whole collection.

**Key.** The value of a record's primary key field, unique in its collection: `"tea"`.

**Live query.** A query that keeps its result up to date and tells your app each time the result changes.

**Local-first.** Data lives on the device first; the app reads and writes it there, with or without a network.

**Local-only collection.** A collection whose records stay on the device that wrote them and are never sent to other devices.

**Merge.** Combining the changes that two or more devices made apart, so that every device ends with the same data.

**Merge rule.** The rule a field follows when two devices changed it at the same time: `keepBoth`, `lastWins`, `counter`, `set` or one you write.

**Migration.** Steps in a new schema version that turn records written under the version before into records of the new one.

**OPFS.** The origin private file system: storage a browser gives each site, where CairnDB keeps its databases in browsers.

**Provisional value.** The value a field in conflict shows until the conflict is resolved: the later of the competing values.

**Query.** A description of the records you want from one collection: conditions, an order, how many.

**Record.** One entry in a collection: a key and a value for each field that has one.

**Relay.** A server that carries changes between devices. Planned: see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md).

**Schema.** The description of a collection: its fields, their types and merge rules, its primary key and its indexes.

**Schema version.** A numbered version of all the schemas of a database. Your app adds a new one each time it changes a schema.

**Set.** A list field whose items each appear at most once, changed by adding and removing single items, so that changes from several devices combine.

**Sync.** Devices exchanging the changes the other lacks. Planned: see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md).

**Transaction.** Several changes stored together: all of them, or none.

**Upsert.** A write that inserts a record, or changes the fields it gives if a record with that key exists.

**Version.** In a conflict, one of the competing values, with the device that wrote it and when. In a schema, see *schema version*.

**Worker.** A browser thread apart from the page, where CairnDB runs the database so the page stays responsive.

**Write.** A method call that changes data (`insert`, `update`, `delete`, `add` and so on), and the change it stores.

**Write numbers.** The numbers a device gives its own changes, one after another. A small record of them is kept apart from the database file, so a copied file is never taken for the same device.
