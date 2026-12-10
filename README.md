<p align="center">
  <h1 align="center">CairnDB</h1>
  <h3 align="center">A local-first database with end-to-end encrypted sync and collaboration,<br />for web, desktop, iOS and Android</h3>
</p>

<p align="center">
  <img alt="status: alpha" src="https://img.shields.io/badge/status-alpha-orange?style=flat-square" />
  &nbsp;
  <img alt="license: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-blue?style=flat-square" />
</p>

> **CairnDB is in alpha.** The first alpha, `0.1.0-alpha.1`, is the local database for JavaScript and TypeScript, with React hooks: the [quickstart](#quickstart) runs today. Sync, encryption, sharing and the other platforms below are **planned**. Expect breaking changes between alphas. Follow the [roadmap](ROADMAP.md) and the [decisions](decisions/).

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

| Platform | Package | State |
|---|---|---|
| JavaScript and TypeScript: browser, Node, desktop web views | npm `cairndb` | alpha (Safari and its web views not tested yet) |
| React | npm `@cairndb/react` | alpha |
| iOS and macOS | Swift package `CairnDB` | planned |
| Android | Maven `cairndb` | planned |
| Rust | crate `cairndb` | in this repository; not on crates.io yet |

<br />

## Quickstart

The first alpha is the local database for JavaScript and TypeScript, in browsers and Node 22.18 or later. Sync and sharing come in the next phases.

#### Install

```sh
npm install cairndb@alpha
```

#### Store data

```ts
import { createDatabase } from "cairndb";

// open a database on this device, with collections and their schemas
const db = await createDatabase({
  name: "shop",
  collections: {
    products: {
      schema: {
        primaryKey: "id",
        fields: {
          id:          { type: "string" },
          name:        { type: "string", required: true },    // keepBoth: conflicts are kept
          stock:       { type: "counter" },                   // tills add and subtract
          description: { type: "string" },                    // collaborative text comes later
        },
        indexes: [["stock"]],                                 // for the low-stock query
      },
    },
  },
});

// insert records, typed by the schema; the first time only, as the browser keeps them
if ((await db.products.count().exec()) === 0) {
  await db.products.insert({ id: "tea", name: "Green tea", stock: 12 });
  await db.products.insert({ id: "matcha", name: "Matcha", stock: 3 });
}

// a sale: counters add, so sales on two devices both count
await db.products.add("tea", "stock", -1);
```

Where the data lives: in browsers, the origin private file system (OPFS), so it is still there after a reload; in Node, memory, unless `path` names a file. With Vite, set `worker: { format: "es" }` in `vite.config.ts`: the database runs in a module Worker.

#### Query data once

```ts
const lowStock = await db.products
  .find({ where: { stock: { $lt: 5 } }, sort: [{ name: "asc" }] })
  .exec();
```

#### Observe a query

```ts
const reorder = db.products
  .find({ where: { stock: { $lt: 5 } } })
  .subscribe((products) => console.log("reorder:", products.map((p) => p.name)));

// when the list is no longer shown: reorder.unsubscribe();
```

#### Resolve a conflict

Two devices that change the same `keepBoth` field while apart both keep their value, and the record is in conflict until the app picks one. Sync between devices comes in the next phase; to see a conflict today, `cairndb/testing` makes two devices in memory and syncs them in the same process (for tests and trying things only):

```ts
import { createTestDatabase, sync } from "cairndb/testing";

const collections = {
  products: {
    schema: {
      primaryKey: "id",
      fields: { id: { type: "string" }, name: { type: "string" } },
    },
  },
} as const;
const laptop = await createTestDatabase({ name: "laptop", device: "L", collections });
const phone = await createTestDatabase({ name: "phone", device: "P", collections });
await laptop.products.insert({ id: "tea", name: "Green tea" });
await sync(laptop, phone);

// both devices rename the tea while apart, then sync: name keeps both values
await laptop.products.update("tea", { name: "Sencha" });
await phone.products.update("tea", { name: "Loose green tea" });
await sync(laptop, phone);

const inConflict = await laptop.products.find({ hasConflicts: true }).exec();
console.log("in conflict:", inConflict.map((p) => p.id));
for (const product of inConflict) {
  const conflict = product.conflicts.name;
  if (!conflict) continue;
  // conflict.base: the value before both edits; conflict.versions: each value, who made it, when
  const latest = conflict.versions.at(-1);
  if (latest) await product.resolve("name", latest.value);
}
await sync(laptop, phone); // the choice syncs like any other write

const left = await phone.products.find({ hasConflicts: true }).exec();
console.log("still in conflict:", left.map((p) => p.id));
```

#### Use it in React

```sh
npm install @cairndb/react@alpha
```

```tsx
import { createHooks } from "@cairndb/react";
import { createRoot } from "react-dom/client";

// hooks typed by the database's collections
const { CairnDBProvider, useQuery } = createHooks<typeof db>();

function ReorderList() {
  // renders again only when the result changes, in this tab or another
  const lowStock = useQuery("products", { where: { stock: { $lt: 5 } } });
  if (lowStock.status !== "ready") return <p>Loading…</p>;
  return <ul>{lowStock.data.map((p) => <li key={p.id}>{p.name}</li>)}</ul>;
}

createRoot(document.getElementById("root")!).render(
  <CairnDBProvider database={db}>
    <ReorderList />
  </CairnDBProvider>,
);
```

More in the package guides: [`cairndb`](bindings/js/README.md) and [`@cairndb/react`](bindings/react/README.md), and a complete [to-do app](examples/react-todo/). A test runs this quickstart as written, in Node and in browsers ([`examples/readme`](examples/readme/)).

<br />

## Coming next: sync and sharing (planned API)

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
