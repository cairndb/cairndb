<p align="center">
  <h1 align="center">CairnDB</h1>
  <h3 align="center">A local-first database with end-to-end encrypted sync: your relay carries your users' data without being able to read it, and sees only metadata such as sizes and times.<br />For apps where people create and share notes, documents and boards. Sharing, collaboration, iOS and Android are planned.</h3>
</p>

<p align="center">
  <img alt="status: alpha" src="https://img.shields.io/badge/status-alpha-orange?style=flat-square" />
  &nbsp;
  <img alt="licence: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-blue?style=flat-square" />
</p>

> **CairnDB is in alpha.** The first alpha, `0.1.0-alpha.1`, is the local database for JavaScript and TypeScript, with React hooks, encryption at rest, attachments (files kept with records), and end-to-end encrypted sync between the devices of one person through a relay you run. It is **not published on npm yet**: until it is, build the packages from this repository ([scripts/README.md](scripts/README.md)). A test runs the [quickstart](#quickstart) as written. The encryption has **not been reviewed** by an outside security expert. Do not keep the only copy of data you cannot lose in an alpha. Sharing, direct sync and the other platforms below are **planned**. Expect breaking changes between alphas. Follow the [roadmap](ROADMAP.md) and the [decisions](decisions/).

<br />

## What is CairnDB?

CairnDB is a database that lives **on the device**. Apps read and write locally, so they are instant and keep working with no connection. CairnDB keeps every change, so devices that sync **merge their changes by themselves**, field by field, with no server deciding.

![A laptop and a phone each change a product while offline. Each sends its change, sealed, to a relay, which cannot read it. Then both devices have both changes.](site/docs/img/two-devices.svg)

Sync between the devices of one person **encrypts everything first**: a relay carries the changes between devices and cannot read them. It still sees some details, such as how many devices a database has, when they sync and roughly how much they write ([Security](site/docs/security.md)). Direct sync between devices, without a relay, is planned.

Start with storage alone. Encryption and sync are add-ons an app imports only if it needs them; shared spaces, live cursors and collaborative text are planned the same way.

<br />

## Private by design

The encryption has not been reviewed by an outside security expert; its [specification](spec/encryption.md), [threat model](spec/threat-model.md) and [test vectors](spec/vectors/encryption/) are public, for anyone to check. [Security](site/docs/security.md) lists what it protects and what it does not.

- **End-to-end encrypted sync.** Changes are sealed and signed on the device before they are sent. The relay cannot read or change them, and neither can whoever runs it; it sees metadata such as the number of devices, sizes and times.
- **Encrypted on disk**, opt-in through `cairndb/encryption`, in browsers, Node and native Rust programs; a database file that syncs must be encrypted, or plain only when the app says so. Mobile is planned.
- **Your relay.** You run the relay yourself, or let someone run it for you. Direct sync without a relay is planned.

## Works offline, merges field by field

Two devices can change the same record while apart. Changes to different fields simply combine. When the **same field** changes on both sides, a field with the default rule keeps **both values**: the record is marked as in conflict until your app picks one. Nothing is lost silently. You can see this between databases in a test ([`cairndb/testing`](#resolve-a-conflict)), or between devices that sync.

Each field picks its own rule: keep both, last change wins, counter, set, or your own function ([ADR 0005](decisions/0005-field-merge-rules.md)). Collaborative text is planned.

## Sync your way

| Path | When |
|---|---|
| **Relay** | Devices send their changes to the relay, which holds them encrypted, and get the others' changes from it, also after being offline. Available in the alpha. |
| **Direct** (planned) | Devices that can reach each other will sync straight to each other: on the same network, or across the internet. Browsers will always use the relay. |

## Share with other people (planned)

You will invite people into a **space**, give them a role (admin, writer, reader), see their cursors live, and remove them when they leave. Access will be enforced with keys and signatures, not by trusting a server.

## Runs everywhere, from one core

One Rust core, the same concepts on every platform.

| Platform | Package | State |
|---|---|---|
| JavaScript and TypeScript: browsers and Node | npm `cairndb` | alpha; Safari, mobile browsers and web views in apps are not tested yet |
| React | npm `@cairndb/react` | alpha |
| iOS and macOS | Swift package `CairnDB` | planned |
| Android | Maven `cairndb` | planned |
| Rust | crate `cairndb` | in this repository; not on crates.io yet |

<br />

## Quickstart

The first alpha is the local database for JavaScript and TypeScript, in browsers and Node 22.18 or later, with encryption at rest, attachments and sync. Sharing comes in a later phase.

#### Install

The alpha is not on npm yet: the install commands in this section work once it is published. Until then, build the packages from this repository, run `npm pack` in `bindings/js` (and `integrations/react`), and install the `.tgz` files in your app with `npm install <path to the .tgz>`.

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
if ((await db.collections.products.count().exec()) === 0) {
  await db.collections.products.insert({ id: "tea", name: "Green tea", stock: 12 });
  await db.collections.products.insert({ id: "matcha", name: "Matcha", stock: 3 });
}

// a sale: counters add, so sales on two devices both count
await db.collections.products.add("tea", "stock", -1);
```

Where the data lives: in browsers, the origin private file system (OPFS), so it is still there after a reload; in Node, memory, unless `path` names a file. With Vite, set `worker: { format: "es" }` in `vite.config.ts`: the database runs in a module Worker.

#### Query data once

```ts
const lowStock = await db.collections.products
  .find({ where: { stock: { $lt: 5 } }, sort: [{ name: "asc" }] })
  .exec();
```

#### Observe a query

```ts
const reorder = db.collections.products
  .find({ where: { stock: { $lt: 5 } } })
  .subscribe((products) => console.log("reorder:", products.map((p) => p.name)));

// when the list is no longer shown: reorder.unsubscribe();
```

#### Resolve a conflict

Two devices that change the same `keepBoth` field while apart both keep their value, and the record is in conflict until the app picks one. To see a conflict without a relay, `cairndb/testing` makes two devices in memory and syncs them in the same process (for tests and trying things only):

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
await laptop.collections.products.insert({ id: "tea", name: "Green tea" });
await sync(laptop, phone);

// both devices rename the tea while apart, then sync: name keeps both values
await laptop.collections.products.update("tea", { name: "Sencha" });
await phone.collections.products.update("tea", { name: "Loose green tea" });
await sync(laptop, phone);

const inConflict = await laptop.collections.products.find({ hasConflicts: true }).exec();
console.log("in conflict:", inConflict.map((p) => p.id));
for (const product of inConflict) {
  const conflict = product.conflicts.name;
  if (!conflict) continue;
  // conflict.base: the value before both edits; conflict.versions: each value, who made it, when
  const latest = conflict.versions.at(-1);
  if (latest) await product.resolve("name", latest.value);
}
await sync(laptop, phone); // the choice syncs like any other write

const left = await phone.collections.products.find({ hasConflicts: true }).exec();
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

More in the [documentation](site/docs/getting-started/overview.md), the package guides [`cairndb`](bindings/js/README.md) and [`@cairndb/react`](integrations/react/README.md), and a complete [to-do app](examples/react-todo/). A test runs this quickstart as written, in Node and in browsers ([`examples/readme`](examples/readme/)).

<br />

## Sync, and sharing next

Sync through a relay is in `0.1.0-alpha.1`: [Sync two devices](site/docs/sync/first-sync.md) goes through it step by step; a database that syncs is encrypted on disk too. Sharing is planned:

```ts
import { encryption } from "cairndb/encryption";
import { sync } from "cairndb/sync";

const db = await createDatabase({
  name: "shop",
  collections,
  encryption: encryption({ passphrase: await askPassphrase() }),
  sync: sync({ relay: "https://relay.example.com" }),
});
const { recoveryWords } = await db.sync.create();

// planned, not available yet; names may change:
const space = await db.createSpace({ name: "Shop team", collections: ["products"] });
const link  = await space.invite({ role: "writer", expiresIn: "7d" });
```

<br />

## Is CairnDB right for you?

**Yes**, for private data owned by people and teams that must keep working offline: notes and docs, tasks and projects, CRM, field work, clinics and legal records, personal finance, family apps, team chat.

**With care**: point of sale, inventory, small-team booking, invoicing. CairnDB gives counters and merge rules per field today; per-device numbering, checks after a merge and a trusted helper device are planned.

**No**, for public data, one central truth, or data too large for a device: social networks, marketplaces, payments and ledgers, search engines, fast multiplayer games.

The full test is in [ADR 0001](decisions/0001-scope.md).

<br />

## Get involved

- Read the [roadmap](ROADMAP.md) and the [decisions](decisions/).
- Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.
- Ask questions and share ideas in GitHub Discussions ([SUPPORT.md](SUPPORT.md)).
- Report security problems privately ([SECURITY.md](SECURITY.md)).
- Leave a star to follow along.

## Licence

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT), at your option. Unless you state otherwise, any contribution you submit for inclusion is dual licensed as above, without any additional terms or conditions.
