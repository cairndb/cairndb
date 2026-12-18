---
title: Overview
slug: /
---

# CairnDB

CairnDB is a database that lives **on the device**. Your app reads and writes records locally, so it is fast and keeps working with no network. CairnDB is built so that devices can later exchange their changes and **merge them by themselves**, field by field, with no server deciding.

:::info CairnDB is in alpha
The first alpha, `0.1.0-alpha.1` (not yet published on npm), is the **local database** for JavaScript and TypeScript, in browsers and Node, with React hooks. [Encryption at rest](../encryption-at-rest.md) is built for the next alpha. [Sync](../sync.md) between the devices of one person, through a relay, is built for the alpha after `0.1.0-alpha.1`. Sharing and the other platforms are **planned**: see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md). Expect breaking changes between alphas.
:::

## What you get today

- **Collections with schemas.** You declare each collection's fields and their types; CairnDB checks every write against them, and TypeScript types your records from them. See [Schema](../core/schema.md).
- **Queries and live queries.** Find records by conditions, sort and page them, and keep a result up to date as data changes. See [Queries](../core/queries.md) and [Live queries](../core/live-queries.md).
- **Merge rules per field.** Each field says what happens when two devices change it at the same time: keep both values for your app to choose, take the later one, add up a counter, combine a set, or run your own function. See [Conflicts](../core/conflicts.md).
- **Schema changes and migrations.** Add, remove and rename fields, and transform old records. Devices that run an older version of your app keep working with newer ones when they [sync](../sync.md). See [Schema changes](../core/schema-changes.md).
- **Transactions, export and import, events and logs, several databases, typed errors with hints.**
- **React hooks** that render again only when a result changes. See [React](../integrations/react.md).

## What is planned

These are designed or being designed, and not available yet:

- **Sync** directly between devices, with no relay.
- **Encryption** on disk and end-to-end encryption of everything that leaves the device.
- **Attachments**: files kept with records.
- **Shared spaces**: invites, roles, presence and collaborative text.
- **Other platforms**: Swift for iOS and macOS, Kotlin for Android, React Native.

The [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md) lists the phases, and the [decisions](https://github.com/cairndb/cairndb/tree/main/decisions) explain each choice.

## Where to start

1. [Quickstart](quickstart.md): install CairnDB and store, query and observe records in a few minutes.
2. [Is CairnDB right for you?](right-for-you.md): which apps it suits, and which it does not.
3. [Concepts](concepts.md): local-first, merging and conflicts, in plain words.

CairnDB is open source, under the MIT or Apache-2.0 licence, at your option.
