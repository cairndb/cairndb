<p align="center">
  <h1 align="center">CairnDB</h1>
  <h3 align="center">A local-first database with end-to-end encrypted sync and collaboration,<br />for web, desktop, iOS and Android</h3>
</p>

<p align="center">
  <img alt="status: design" src="https://img.shields.io/badge/status-design-orange?style=flat-square" />
  &nbsp;
  <img alt="license: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-blue?style=flat-square" />
</p>

> **CairnDB is being designed.** Nothing is published yet, and the code below shows the **planned** API. Follow the [roadmap](ROADMAP.md) and the [decisions](decisions/) as they are made.

<br />

## What is CairnDB?

CairnDB is a database that lives **on the device**. Apps read and write locally, so they are instant and keep working with no connection. When devices reconnect, their changes **merge by themselves**, with no server deciding.

Everything that leaves the device is **encrypted first**. The relay that carries changes between devices only ever sees locked bytes, and devices that can reach each other sync **directly**, without it.

Start with storage alone, then add only what your app needs: encryption, sync, shared spaces, live cursors, collaborative text.

<br />

## Private by design

- **End-to-end encrypted.** Data is locked on the device before it is sent. The relay cannot read it, and neither can whoever runs the relay.
- **Encrypted on disk** on desktop and mobile.
- **Your relay or none.** Host the relay yourself, on Cloudflare, or let devices sync directly.

## Works offline, merges like git

Two people can change the same record while apart. Changes to different fields simply combine. When the **same field** changes on both sides, CairnDB keeps **both values**, marks the record as in conflict, and lets your app resolve it, as git does with a merge conflict. Nothing is lost silently.

Each field picks its own rule: keep both, last change wins, counter, collaborative text, set, or your own function ([ADR 0005](decisions/0005-field-merge-rules.md)).

## Sync your way

| Path | When |
|---|---|
| **Direct** | Devices that can reach each other sync straight to each other: on the same network, or across the internet. |
| **Relay** | Devices that are offline get their changes later from the relay, which holds them encrypted. Browsers always use the relay. |

## Share with other people

Invite people into a **space**, give them a role (owner, editor, viewer), see their cursors live, and remove them when they leave. Access is enforced with keys and signatures, not by trusting a server.

## Runs everywhere, from one core

One Rust core, the same concepts on every platform.

| Platform | Package |
|---|---|
| JavaScript and TypeScript: browser, Node, desktop web views | npm `cairndb` |
| iOS and macOS | Swift package `CairnDB` |
| Android | Maven `cairndb` |
| Rust | crate `cairndb` |

<br />

## Quickstart (planned API)

#### Install

```sh
npm install cairndb
```

#### Store data

```ts
import { createDatabase } from "cairndb";

// create a database on this device
const db = await createDatabase({ name: "shop" });

// add collections with a schema
await db.addCollections({
  products: {
    schema: {
      version: 0,
      primaryKey: "id",
      fields: {
        id:          { type: "string" },
        name:        { type: "string" },                       // keepBoth: conflicts are kept
        stock:       { type: "counter" },                      // tills add and subtract
        description: { type: "text" },                         // edited together
      },
      indexes: [["stock"]],                                    // for the low-stock query
    },
  },
});

// insert a record
await db.products.insert({ id: "tea", name: "Green tea", stock: 12 });
```

#### Query data once

```ts
const lowStock = await db.products
  .find({ where: { stock: { $lt: 5 } }, sort: [{ name: "asc" }] })
  .exec();
```

#### Observe a query

```ts
db.products
  .find({ where: { stock: { $lt: 5 } } })
  .subscribe(products => showReorderList(products));
```

#### Resolve a conflict

```ts
const inConflict = await db.products.find({ hasConflicts: true }).exec();

for (const product of inConflict) {
  const { base, versions } = product.conflicts.name;
  // base: the value before both edits; versions: each value, who made it, when
  await product.resolve("name", versions[0].value);
}
```

#### Sync and share

```ts
import { syncRelay } from "cairndb/sync-relay";
import { syncDirect } from "cairndb/sync-direct";

await db.addSync(syncRelay({ url: "wss://relay.example.com" }), syncDirect());

const space = await db.createSpace({ name: "Shop team", collections: ["products"] });
const link  = await space.invite({ role: "editor", expiresIn: "7d" });
```

<br />

## Is CairnDB right for you?

**Yes**, for private data owned by people and teams that must keep working offline: notes and docs, tasks and projects, CRM, field work, clinics and legal records, personal finance, family apps, team chat.

**With care**, using the patterns CairnDB provides (counters, per-device numbering, checks after a merge, a trusted helper device): point of sale, inventory, small-team booking, invoicing.

**No**, for public data, one central truth, or data too large for a device: social networks, marketplaces, payments and ledgers, search engines, fast multiplayer games.

The full test is in [ADR 0001](decisions/0001-scope.md).

<br />

## Get involved

- Read the [roadmap](ROADMAP.md) and the [decisions](decisions/).
- Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.
- Ask questions and share ideas in GitHub Discussions ([SUPPORT.md](SUPPORT.md)).
- Report security problems privately ([SECURITY.md](SECURITY.md)).
- Leave a star to follow along.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option. Unless you state otherwise, any contribution you submit for inclusion is dual licensed as above, without any additional terms or conditions.
