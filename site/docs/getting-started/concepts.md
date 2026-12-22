---
title: Concepts
description: What local-first means, how changes from several devices merge, and what a conflict is.
---

# Concepts

Four ideas explain most of CairnDB: data lives on the device, a database keeps changes rather than copies, changes merge field by field, and your app settles what cannot merge.

## Local-first

In most apps, the data lives on a server, and the app asks the server for it. With no network, the app stops.

In a **local-first** app, the data lives on the device first:

![Your app writes to and reads from CairnDB on the same device at once, with or without a network. Later, when it can, CairnDB sends sealed changes to a relay.](../img/local-first.svg)

- Your app reads and writes a database on the device. That is fast, and works with no network.
- Devices exchange their changes in the background, when they can. This is called **sync**.

CairnDB is that database. The devices of one person [sync](../sync.md) through a relay, a small server that cannot read what it carries. You do not need sync to start: a database on one device works without it.

## Changes, not copies

CairnDB keeps every **change** a device makes (an insert, an update, a delete, an addition to a counter), with what that device had already seen when it made it. A record's current value is worked out from its changes.

This is what lets two devices merge. Each gets the changes it lacks, and both work out the same records from the same changes, in whatever order they arrived. No server decides.

It also gives each record a **history**: you can read who changed what, and when. See [Records](../core/records.md#read-a-records-history).

## Merging

Two devices can change the same record while apart. When they sync, the changes merge field by field:

![Before, a product is called Green tea, costs 4.50 and has 12 in stock. The laptop changes the price to 5.00 and sells one; the phone renames it Sencha and sells three. After syncing, both devices have Sencha, 5.00, and 8 in stock.](../img/merge.svg)

- **Changes to different fields simply combine.** The laptop changed the price, the phone the name: the record gets both.
- **Changes to the same field** follow that field's **merge rule**. Here `stock` is a counter, so both sales count.

You choose the rule for each field in the [schema](../core/schema.md#choose-how-fields-merge):

| Merge rule | When two devices change the field at the same time |
|---|---|
| `keepBoth` (the default) | Both values are kept, and the record is **in conflict** until your app chooses one. Nothing is lost silently. |
| `lastWins` | The later change wins. The other value stays in the record's history. |
| `counter` | Both changes count: a sale on each device takes 2 from the stock. For counter fields. |
| `set` | Additions and removals of single items combine. For lists of strings or whole numbers. |
| custom | A function you write picks the value. |

"At the same time" here means that neither device had seen the other's change when it made its own, even if hours passed between them.

## Conflicts

A **conflict** is CairnDB telling your app: two devices changed this field to different values, and the merge rule says a person (or your code) should choose.

While a field is in conflict:

- it shows a **provisional value**, the later of the competing values, the same on every device, so your app keeps working;
- your app can read every competing value, who made it and when, and the **base**, the value before both changes;
- `find({ hasConflicts: true })` finds the records in conflict.

Your app **resolves** the conflict by writing the value to keep: one of the versions, or a new one. The conflict then closes on every device that receives the resolution. See [Conflicts](../core/conflicts.md).

A record can also be deleted on one device and changed on another. By default the record stays, with a **delete conflict** your app resolves by keeping or deleting it. You can choose another behaviour per collection.

## Schemas and versions

Every collection has a **schema**: its fields, their types and merge rules. CairnDB checks every write against it.

Apps change over time, and devices update at different times, so a schema has **versions**. You add a new version for each change, and CairnDB keeps devices on different versions working together. A new version can carry a **migration** that turns old records into the new shape. See [Schema changes and migrations](../core/schema-changes.md).

## Learn more

- [Glossary](glossary.md): every term in one sentence.
- [Merge rules](../generated/spec/merge-rules.md): the exact rules, in the specification.
