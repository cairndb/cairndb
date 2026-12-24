---
title: Overview
description: CairnDB is a local-first database for JavaScript and TypeScript, with end-to-end encrypted sync between a person's devices.
slug: /
---

# CairnDB

**A database that lives in your app, and syncs without showing your users' data to a server.**

Your app reads and writes on the device, so it is fast and works with no network. When devices meet, they merge their changes by themselves, field by field. What they send each other is encrypted before it leaves the device.

![A laptop and a phone change the same product while offline: the laptop its price, the phone its stock. Each sends its change to the relay in a sealed box, and both end with both changes.](../img/two-devices.svg)

1. Each device writes to its own database, with or without a network.
2. Each sends its changes, sealed, to a **relay**: a small server you run. It passes them on and cannot read them.
3. Both devices end with the same records.

:::info CairnDB is in alpha

The first alpha, `0.1.0-alpha.1`, is not yet published on npm. The encryption has **not been reviewed by an outside security expert**. Expect breaking changes, also in how data is stored, and do not keep the only copy of important data in it. See [Releases](../releases.md) and [Security](../security.md).

:::

## See it in code

```ts file=samples/run/overview.ts region=overview
```

That is a complete program. It runs the same in a browser and in Node. The [quickstart](quickstart.md) builds it step by step.

## Why CairnDB

<div class="cards">
<div>

**Fast, and works offline**

Every read and write is on the device. There is no loading from a server, and nothing stops when the network does. [Concepts](concepts.md)

</div>
<div>

**Always up to date**

A [live query](../core/live-queries.md) calls your code each time its result changes, in every browser tab. [React hooks](../integrations/react.md) do it for components.

</div>
<div>

**Merges by your rules**

You choose per field what happens when two devices change it: keep both values, take the later one, add up a counter, combine a set. [Conflicts](../core/conflicts.md)

</div>
<div>

**Private sync**

Changes are encrypted and signed on the device. The relay cannot read records. It sees which device sends something, when, and how large it is. [Sync](../sync.md)

</div>
<div>

**Encrypted on disk**

A copied database file cannot be read without its secret. [Encryption at rest](../encryption-at-rest.md)

</div>
<div>

**Typed, and checked**

TypeScript knows your records from the [schema](../core/schema.md), every write is checked against it, and every [error](../core/errors.md) says how to fix it.

</div>
</div>

You start with the database alone. Sync, encryption and [attachments](../attachments.md) (files kept with records) are add-ons: an app that does not import them does not download them.

## What works today, and what does not

| | State |
|---|---|
| Database for browsers and Node 22.18 or later: schemas, queries, live queries, transactions, migrations | in the alpha |
| React hooks | in the alpha |
| Encryption at rest | in the alpha |
| Sync between the devices of **one person**, through a relay you run | in the alpha |
| Getting a synced database back from the recovery words, when every device is lost | in the alpha |
| Attachments | in the alpha |
| Safari, and web views inside mobile apps | not tested yet |
| Sharing with other people: invites, roles, presence, collaborative text | planned |
| Sync straight between devices, or through your own server or storage | planned |
| Backup made by CairnDB (in Node you can [copy the closed file](../core/copied-databases.md)) | planned |
| iOS, Android and React Native | planned |

The [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md) lists the phases.

## Where to go next

<div class="cards">
<div>

**[Quickstart](quickstart.md)**

Store, query and watch records in a few minutes.

</div>
<div>

**[Is CairnDB right for you?](right-for-you.md)**

Six questions that tell whether it suits your app.

</div>
<div>

**[Sync two devices](../sync/first-sync.md)**

A relay on your own computer, and two databases that sync through it.

</div>
</div>

CairnDB is open source, under the MIT or Apache-2.0 licence, at your option.
