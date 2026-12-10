/** The JavaScript API in Node: values, errors, transactions, live queries, conflicts and files. */
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, test } from "node:test";
import {
  CairnDBError,
  createDatabase,
  DatabaseClosedError,
  InvalidQueryError,
  InvalidSchemaError,
  InvalidValueError,
  NoIndexError,
  NotFoundError,
  RequiredError,
  type RuleInput,
  VERSION,
} from "../src/node.ts";
import { createTestDatabase, setTime, sync } from "../src/testing-node.ts";
import { wasmMissing } from "./wasm-available.ts";

const collections = {
  products: {
    schema: {
      primaryKey: "id",
      fields: {
        id: { type: "string" },
        name: { type: "string", required: true },
        category: { type: "string" },
        price: { type: "number" },
        stock: { type: "integer" },
        sold: { type: "counter" },
        revenue: { type: "counter", scale: 2 },
        tags: { type: "array", items: "string", conflicts: "set" },
        added: { type: "date" },
        photo: { type: "bytes" },
        best: { type: "integer", conflicts: "custom:max" },
      },
      indexes: [["category", "price"], ["name"]],
    },
  },
} as const;

const skip = wasmMissing();

/** Waits until queued engine work and its events have run. */
async function settle(db: { schemaVersion(): Promise<number> }): Promise<void> {
  await db.schemaVersion();
}

test("the version is the package's and the crates' (one version, ADR 0004)", () => {
  const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
  assert.equal(VERSION, JSON.parse(read("../package.json")).version);
  assert.match(
    read("../../../Cargo.toml"),
    new RegExp(`^version = "${VERSION.replaceAll(".", "\\.")}"$`, "m"),
  );
});

describe("values", { skip }, () => {
  test("exact values round trip", async () => {
    const db = await createDatabase({ name: "values", collections });
    const added = new Date(Date.UTC(2026, 0, 2));
    await db.collections.products.insert({
      id: "tea",
      name: "Green tea",
      stock: 9_007_199_254_740_993n,
      price: 4.5,
      revenue: "12.30",
      tags: ["green"],
      added,
      photo: new Uint8Array([1, 2, 3]),
    });
    const tea = await db.collections.products.get("tea");
    assert.ok(tea);
    assert.equal(tea.stock, 9_007_199_254_740_993n);
    assert.equal(tea.price, 4.5);
    assert.equal(tea.sold, 0n);
    assert.equal(tea.revenue, "12.30");
    assert.equal(tea.added, BigInt(added.getTime()));
    assert.deepEqual(tea.photo, new Uint8Array([1, 2, 3]));
    assert.equal(tea.category, undefined);
    assert.equal(tea.inConflict, false);
    assert.deepEqual(Object.keys(tea).sort(), [
      "added",
      "id",
      "name",
      "photo",
      "price",
      "revenue",
      "sold",
      "stock",
      "tags",
    ]);
    await db.collections.products.add("tea", "sold", 3);
    await db.collections.products.add("tea", "revenue", "0.05");
    const after = await db.collections.products.get("tea");
    assert.equal(after?.sold, 3n);
    assert.equal(after?.revenue, "12.35");
    await db.close();
  });

  test("strings sort by code point", async () => {
    const db = await createDatabase({ name: "order", collections });
    for (const name of ["b", "a", "\u{1F600}", "\uFFFD", "B"]) {
      await db.collections.products.insert({ name });
    }
    const names = (await db.collections.products.find({ sort: [{ name: "asc" }] }).exec()).map(
      (r) => r.name,
    );
    assert.deepEqual(names, ["B", "a", "b", "\uFFFD", "\u{1F600}"]);
    await db.close();
  });

  test("objects that are not plain are refused", async () => {
    const db = await createDatabase({ name: "plain", collections });
    for (const tags of [new Map([["a", 1]]), new Set(["a"]), new (class Tag {})()]) {
      await assert.rejects(
        db.collections.products.insert({ name: "x", tags } as never),
        InvalidValueError,
      );
    }
    await db.close();
  });

  test("values nested too deep, or that contain themselves, are refused", async () => {
    const db = await createDatabase({ name: "deep", collections });
    let deep: unknown = "end";
    for (let i = 0; i < 50_000; i++) deep = i % 2 ? [deep] : { a: deep };
    const cycle: Record<string, unknown> = {};
    cycle.self = cycle;
    const list: unknown[] = [];
    list.push(list);
    for (const tags of [deep, cycle, list]) {
      await assert.rejects(
        db.collections.products.insert({ name: "x", tags } as never),
        (error: unknown) =>
          error instanceof InvalidValueError && /nested more than 64 levels/.test(error.message),
      );
    }
    // Arrays that hold the same array twice, 40 levels deep: small, but 2^40 values to walk.
    let shared: unknown = "x";
    for (let i = 0; i < 40; i++) shared = [shared, shared];
    const started = Date.now();
    await assert.rejects(
      db.collections.products.insert({ name: "x", tags: shared } as never),
      (error: unknown) =>
        error instanceof InvalidValueError && /1000000 values/.test(error.message),
    );
    await assert.rejects(
      db.collections.products.find({ where: { tags: shared } }).exec(),
      (error: unknown) =>
        error instanceof InvalidQueryError && /1000000 values/.test(error.message),
    );
    // A sparse array is counted by its length.
    await assert.rejects(
      db.collections.products.find({ where: { tags: { $in: new Array(4_000_000_000) } } }).exec(),
      (error: unknown) =>
        error instanceof InvalidQueryError && /1000000 values/.test(error.message),
    );
    // Holes count too, however the arrays are split.
    const holes = Array.from({ length: 50 }, () => new Array(999_000));
    await assert.rejects(
      db.collections.products.find({ where: { tags: { $in: holes } } }).exec(),
      (error: unknown) =>
        error instanceof InvalidQueryError && /1000000 values/.test(error.message),
    );
    // One write's values share the limit: many references to one large record.
    const big = { name: "x", tags: Array<string>(200_000).fill("x") };
    await assert.rejects(
      db.collections.products.bulkInsert(Array(10).fill(big)),
      (error: unknown) =>
        error instanceof InvalidValueError && /1000000 values/.test(error.message),
    );
    assert.ok(Date.now() - started < 20_000);
    // The database is still usable.
    await db.collections.products.insert({ id: "tea", name: "Tea" });
    assert.equal(await db.collections.products.count().exec(), 1);
    await db.close();
  });

  test("a value that throws when read fails the one write, and the database stays usable", async () => {
    const db = await createDatabase({ name: "proxies", collections });
    const products = db.collections.products;
    const throwing = (trap: keyof ProxyHandler<object>) =>
      new Proxy(
        {},
        {
          [trap]: () => {
            throw new Error(`${trap} throws`);
          },
        },
      );
    const revoked = Proxy.revocable({}, {});
    revoked.revoke();
    const values: unknown[] = [
      throwing("ownKeys"),
      throwing("getPrototypeOf"),
      throwing("get"),
      revoked.proxy,
      new Proxy([1, 2], {
        get: () => {
          throw new Error("get throws");
        },
      }),
      new Proxy(new Date(), {}),
      new Proxy(new Uint8Array(2), {}),
    ];
    for (const tags of values) {
      await assert.rejects(products.insert({ name: "x", tags } as never), InvalidValueError);
    }
    // An array whose `length` is huge is refused before its items are read.
    const huge: unknown[] = [];
    huge.length = 2 ** 32 - 1;
    const endless = new Proxy([], {
      get: (t, k) => (k === "length" ? Infinity : Reflect.get(t, k)),
    });
    for (const tags of [huge, endless]) {
      await assert.rejects(products.insert({ name: "x", tags } as never), InvalidValueError);
    }
    // In a query, the query's error.
    await assert.rejects(
      products.find({ where: { name: throwing("get") } } as never).exec(),
      (e: unknown) => e instanceof CairnDBError && e.code === "invalidQuery",
    );
    await assert.rejects(
      products.find(throwing("ownKeys") as never).exec(),
      (e: unknown) => e instanceof CairnDBError && e.code === "invalidQuery",
    );
    await products.insert({ id: "tea", name: "Tea" });
    assert.equal(await products.count().exec(), 1);
    await db.close();
  });

  test("insert makes a key when none is given", async () => {
    const db = await createDatabase({ name: "keys", collections });
    const key = await db.collections.products.insert({ name: "Black tea" });
    assert.match(key, /^[0-9A-Za-z_-]+$/);
    assert.equal((await db.collections.products.get(key))?.name, "Black tea");
    await db.close();
  });
});

describe("errors", { skip }, () => {
  test("errors are typed classes with the spec's names", async () => {
    const db = await createDatabase({ name: "errors", collections });
    await assert.rejects(db.collections.products.insert({ id: "x" } as never), (e: unknown) => {
      assert.ok(e instanceof RequiredError);
      assert.ok(e instanceof CairnDBError);
      assert.equal(e.code, "required");
      assert.equal(e.name, "RequiredError");
      return true;
    });
    await assert.rejects(db.collections.products.update("missing", { name: "x" }), NotFoundError);
    await assert.rejects(db.collections.products.add("missing", "stock" as never, 1), CairnDBError);
    await assert.rejects(db.addCollections({ products: collections.products }), InvalidSchemaError);
    await db.setQueryOptions({ requireIndex: true });
    await assert.rejects(
      db.collections.products.find({ where: { stock: 1 } }).exec(),
      NoIndexError,
    );
    await db.close();
    await assert.rejects(db.collections.products.get("x"), CairnDBError);
  });

  test("a schema that is not JSON is invalidSchema, a query invalidQuery", async () => {
    const db = await createDatabase({ name: "json", collections });
    const odd = {
      schema: { primaryKey: "id", fields: { id: { type: "string" }, n: { default: Infinity } } },
    };
    await assert.rejects(db.addCollections({ odd } as never), InvalidSchemaError);
    const cycle: Record<string, unknown> = {};
    cycle.self = cycle;
    await assert.rejects(
      db.collections.products.find({ where: { price: Infinity } }).exec(),
      InvalidQueryError,
    );
    await assert.rejects(db.collections.products.find({ where: cycle }).exec(), InvalidQueryError);
    // Still open, with the collections it had.
    assert.equal(await db.collections.products.count().exec(), 0);
    await db.close();
  });
});

describe("history", { skip }, () => {
  test("a field is restored to the value a write in its history gave it", async () => {
    const db = await createDatabase({ name: "restore", collections });
    await db.collections.products.insert({ id: "tea", name: "Tea", price: 3 });
    await db.collections.products.update("tea", { price: 4 });
    await db.collections.products.update("tea", { price: 5 });
    const history = await db.collections.products.history("tea");
    const first = history[0];
    assert.ok(first);
    await db.collections.products.restore("tea", "price", first.write);
    assert.equal((await db.collections.products.get("tea"))?.price, 3);
    // In a transaction too, and the restore is itself in the history.
    const second = history[1];
    assert.ok(second);
    await db.transaction((tx) => [tx.products.restore("tea", "price", second.write)]);
    assert.equal((await db.collections.products.get("tea"))?.price, 4);
    assert.equal((await db.collections.products.history("tea")).length, 5);
    // A write that did not set the field: the update set only the price.
    await assert.rejects(
      db.collections.products.restore("tea", "name", second.write),
      NotFoundError,
    );
    await assert.rejects(
      db.collections.products.restore("tea", "price", { device: "00", number: 1 }),
      InvalidValueError,
    );
    await db.close();
  });
});

describe("closing", { skip }, () => {
  test("calls still running or made after closing fail with DatabaseClosedError", async () => {
    const db = await createDatabase({ name: "closing-calls", collections });
    const running = db.collections.products.get("x");
    await db.close();
    await assert.rejects(running, DatabaseClosedError);
    await assert.rejects(db.collections.products.get("x"), DatabaseClosedError);
  });

  test("live queries end with an error when their database closes", async () => {
    const db = await createDatabase({ name: "closing", collections });
    const ended: unknown[] = [];
    const first = new Promise<void>((resolve) => {
      db.collections.products.find().subscribe(
        () => resolve(),
        (e) => ended.push(e),
      );
    });
    await first;
    // A live query without an error listener ends quietly.
    db.collections.products.count().subscribe(() => {});
    await db.close();
    assert.equal(ended.length, 1);
    assert.ok(ended[0] instanceof DatabaseClosedError);
    assert.match((ended[0] as Error).message, /closed/);
  });
});

describe("query options", { skip }, () => {
  test("requireIndex given when opening applies to the very first read", async () => {
    const unindexed = { where: { stock: 1 } };
    const live = await createDatabase({ name: "first-live", collections, requireIndex: true });
    const failed = await new Promise<unknown>((resolve) => {
      live.collections.products.find(unindexed).subscribe(() => resolve("started"), resolve);
    });
    assert.ok(failed instanceof NoIndexError);
    await live.close();
    const once = await createDatabase({ name: "first-find", collections, requireIndex: true });
    await assert.rejects(once.collections.products.find(unindexed).exec(), NoIndexError);
    await once.close();
  });

  test("an option left out keeps its value, and each read carries the options", async () => {
    const warnings: string[] = [];
    const db = await createDatabase({
      name: "options",
      collections,
      requireIndex: true,
      on: { slowQuery: (w) => warnings.push(w.collection) },
    });
    const unindexed = { where: { stock: 1 } };
    await assert.rejects(db.collections.products.count(unindexed).exec(), NoIndexError);
    // Turning on development mode leaves requireIndex on.
    await db.setQueryOptions({ development: true });
    await assert.rejects(db.collections.products.find(unindexed).exec(), NoIndexError);
    await db.setQueryOptions({ requireIndex: false });
    assert.equal(await db.collections.products.count(unindexed).exec(), 0);
    assert.deepEqual(warnings, ["products"]);
    // A live query started under requireIndex is refused; turning it off lets the next start.
    await db.setQueryOptions({ requireIndex: true });
    const failed = await new Promise<unknown>((resolve) => {
      db.collections.products.find(unindexed).subscribe(() => resolve("started"), resolve);
    });
    assert.ok(failed instanceof NoIndexError);
    await db.setQueryOptions({ requireIndex: false });
    const started = await new Promise<unknown>((resolve) => {
      db.collections.products.find(unindexed).subscribe(() => resolve("started"), resolve);
    });
    assert.equal(started, "started");
    // Turned on again, requireIndex leaves the running live query alone, after any read.
    let ended: unknown;
    let updates = 0;
    db.collections.products.find(unindexed).subscribe(
      () => updates++,
      (e) => {
        ended = e;
      },
    );
    await settle(db);
    await db.setQueryOptions({ requireIndex: true });
    await assert.rejects(db.collections.products.find(unindexed).exec(), NoIndexError);
    await db.collections.products.insert({ id: "tea", name: "Tea", stock: 1 });
    await settle(db);
    assert.equal(ended, undefined);
    assert.equal(updates, 2);
    // A schema move re-runs it too.
    await assert.rejects(db.collections.products.find(unindexed).exec(), NoIndexError);
    await db.addCollections({
      other: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
    });
    await settle(db);
    assert.equal(ended, undefined);
    await db.close();
  });
});

describe("transactions", { skip }, () => {
  test("all writes commit together, or none", async () => {
    const db = await createDatabase({ name: "tx", collections });
    const keys = await db.transaction((tx) => {
      tx.products.insert({ id: "a", name: "A" });
      tx.products.insert({ id: "b", name: "B" });
      tx.products.update("a", { price: 2 });
    });
    assert.deepEqual(keys, ["a", "b", undefined]);
    assert.equal(await db.collections.products.count().exec(), 2);
    await assert.rejects(
      db.transaction((tx) => {
        tx.products.insert({ id: "c", name: "C" });
        tx.products.update("missing", { price: 1 });
      }),
      NotFoundError,
    );
    assert.equal(await db.collections.products.get("c"), undefined);
    await assert.rejects(db.transaction((async () => {}) as never), InvalidValueError);

    // A body that returns a list of its writes gets just their results, in the list's order.
    const [updated, inserted] = await db.transaction((tx) => {
      const insert = tx.products.insert({ id: "d", name: "D" });
      tx.products.insert({ id: "e", name: "E" });
      return [tx.products.update("d", { price: 3 }), insert];
    });
    assert.equal(updated, undefined);
    assert.equal(inserted, "d");
    assert.equal((await db.collections.products.get("e"))?.name, "E");
    // A list with no write in it is ignored: every write's result, as with no list.
    const all = await db.transaction((tx) =>
      // biome-ignore lint/suspicious/useIterableCallbackReturn: a body that returns no writes.
      ["g", "h"].map((id) => {
        tx.products.insert({ id, name: id });
      }),
    );
    assert.deepEqual(all, ["g", "h"]);
    await db.collections.products.bulkDelete(["g", "h"]);
    // A list of writes holding anything else, or another transaction's write, is refused
    // before writing.
    let other: unknown;
    await db.transaction((tx) => {
      other = tx.products.delete("e");
    });
    for (const returned of [[1], [other]]) {
      await assert.rejects(
        db.transaction((tx) => [tx.products.insert({ id: "f", name: "F" }), ...returned] as never),
        InvalidValueError,
      );
    }
    assert.equal(await db.collections.products.get("f"), undefined);
    assert.equal(await db.collections.products.count().exec(), 3);
    await db.close();
  });
});

describe("live queries", { skip }, () => {
  test("one update per transaction, with its changes", async () => {
    const db = await createDatabase({ name: "live", collections });
    const updates: { names: string[]; changes: { type: string; index?: number }[] }[] = [];
    const counts: number[] = [];
    const subscription = db.collections.products
      .find({ where: { category: "tea" }, sort: [{ price: "asc" }] })
      .subscribe((records, changes) =>
        updates.push({
          names: records.map((r) => r.name),
          changes: changes as { type: string; index?: number }[],
        }),
      );
    db.collections.products.count({ where: { category: "tea" } }).subscribe((n) => counts.push(n));
    await settle(db);
    assert.deepEqual([...updates], [{ names: [], changes: [] }]);
    await db.transaction((tx) => {
      tx.products.insert({ id: "a", name: "A", category: "tea", price: 2 });
      tx.products.insert({ id: "b", name: "B", category: "tea", price: 1 });
    });
    await settle(db);
    assert.equal(updates.length, 2);
    assert.deepEqual(updates[1]?.names, ["B", "A"]);
    assert.deepEqual(
      updates[1]?.changes.map((c) => [c.type, c.index]),
      [
        ["added", 0],
        ["added", 1],
      ],
    );
    await db.collections.products.update("a", { price: 0.5 });
    await settle(db);
    assert.deepEqual(updates[2]?.names, ["A", "B"]);
    // A write that leaves the result unchanged gives no update.
    await db.collections.products.insert({ id: "c", name: "C", category: "coffee" });
    await settle(db);
    assert.equal(updates.length, 3);
    subscription.unsubscribe();
    await db.collections.products.delete("a");
    await settle(db);
    assert.equal(updates.length, 3);
    assert.deepEqual(counts, [0, 2, 1]);
    await db.close();
  });

  test("findOne gives the record or undefined", async () => {
    const db = await createDatabase({ name: "one", collections });
    const seen: (string | undefined)[] = [];
    db.collections.products.findOne({ where: { id: "x" } }).subscribe((r) => seen.push(r?.name));
    await settle(db);
    await db.collections.products.insert({ id: "x", name: "X" });
    await settle(db);
    await db.collections.products.delete("x");
    await settle(db);
    assert.deepEqual(seen, [undefined, "X", undefined]);
    await db.close();
  });
});

describe("paging", { skip }, () => {
  test("a cursor continues after the last record", async () => {
    const db = await createDatabase({ name: "paging", collections });
    for (let i = 0; i < 5; i++)
      await db.collections.products.insert({ id: `p${i}`, name: `N${i}` });
    const first = await db.collections.products.find({ sort: [{ name: "asc" }], limit: 2 }).exec();
    assert.deepEqual(
      first.map((r) => r.id),
      ["p0", "p1"],
    );
    assert.equal(Object.keys(first).includes("cursor"), false);
    const next = await db.collections.products
      .find({ sort: [{ name: "asc" }], limit: 2, after: first.cursor })
      .exec();
    assert.deepEqual(
      next.map((r) => r.id),
      ["p2", "p3"],
    );
    await db.close();
  });
});

describe("conflicts and sync", { skip }, () => {
  test("concurrent edits conflict, and resolving ends the conflict on both", async () => {
    const a = await createTestDatabase({ device: "A", collections, time: 1000 });
    const b = await createTestDatabase({ device: "B", collections, time: 1000 });
    await a.collections.products.insert({ id: "tea", name: "Tea", price: 1 });
    await sync(a, b);
    await setTime(a, 2000);
    await setTime(b, 2000);
    await a.collections.products.update("tea", { price: 2 });
    await b.collections.products.update("tea", { price: 3 });
    await a.collections.products.add("tea", "sold", 1);
    await b.collections.products.add("tea", "sold", 2);
    await sync(a, b);
    const tea = await a.collections.products.get("tea");
    assert.ok(tea);
    assert.equal(tea.inConflict, true);
    assert.equal(tea.sold, 3n);
    const conflict = tea.conflicts.price;
    assert.ok(conflict);
    assert.equal(conflict.base, 1);
    assert.deepEqual(conflict.versions.map((v) => v.value).sort(), [2, 3]);
    assert.equal(tea.price, 3, "the provisional value is the later device's");
    assert.deepEqual(
      (await a.collections.products.find({ hasConflicts: true }).exec()).map((r) => r.id),
      ["tea"],
    );
    await tea.resolve("price", 2.5);
    await sync(a, b);
    for (const db of [a, b]) {
      const resolved = await db.collections.products.get("tea");
      assert.equal(resolved?.price, 2.5);
      assert.equal(resolved?.inConflict, false);
    }
    const history = await a.collections.products.history("tea");
    assert.equal(history[0]?.kind, "insert");
    assert.equal(history.at(-1)?.kind, "resolve");
    await a.close();
    await b.close();
  });

  test("a custom merge rule written in JavaScript", async () => {
    const seen: RuleInput["versions"] = [];
    const rules = {
      // The greatest value. Values are bigint, which Math.max does not take.
      max: ({ versions }: RuleInput) => {
        seen.push(...versions);
        let best = BigInt(versions[0]?.value as bigint);
        for (const { value } of versions) if ((value as bigint) > best) best = value as bigint;
        return best;
      },
    };
    const a = await createTestDatabase({ device: "A", collections, rules });
    const b = await createTestDatabase({ device: "B", collections, rules });
    await a.collections.products.insert({ id: "x", name: "X", best: 1 });
    await sync(a, b);
    await a.collections.products.update("x", { best: 7 });
    await b.collections.products.update("x", { best: 4 });
    await sync(a, b);
    for (const db of [a, b]) {
      const x = await db.collections.products.get("x");
      assert.equal(x?.best, 7n);
      assert.equal(x?.inConflict, false);
    }
    // Each version says who wrote it, and with which write.
    assert.ok(seen.length > 0);
    for (const version of seen) {
      assert.ok("author" in version);
      assert.equal(typeof version.write.number, "number");
      assert.equal(version.write.device, version.device);
    }
    await a.close();
    await b.close();
  });

  test("a rule that throws keeps the conflict and reports it", async () => {
    const rules = {
      max: () => {
        throw new Error("no");
      },
    };
    const a = await createTestDatabase({ device: "A", collections, rules });
    const b = await createTestDatabase({ device: "B", collections, rules });
    const failures: string[] = [];
    a.on("ruleFailure", (f) => failures.push(`${f.key}.${f.field}`));
    await a.collections.products.insert({ id: "x", name: "X", best: 1 });
    await sync(a, b);
    await a.collections.products.update("x", { best: 7 });
    await b.collections.products.update("x", { best: 4 });
    await sync(a, b);
    assert.equal((await a.collections.products.get("x"))?.inConflict, true);
    assert.deepEqual(failures, ["x.best"]);
    await a.close();
    await b.close();
  });
});

describe("files", { skip }, () => {
  test("a file database keeps its records, and a second copy is refused", async () => {
    const dir = mkdtempSync(join(tmpdir(), "cairndb-test-"));
    try {
      const path = join(dir, "shop.cairndb");
      const options = { name: "shop", path, deviceFolder: join(dir, "devices"), collections };
      const db = await createDatabase(options);
      await db.collections.products.insert({ id: "tea", name: "Tea", sold: 2 });
      await assert.rejects(createDatabase(options), CairnDBError);
      await db.close();
      const again = await createDatabase(options);
      assert.equal((await again.collections.products.get("tea"))?.sold, 2n);
      await again.collections.products.add("tea", "sold", 1);
      assert.equal((await again.collections.products.get("tea"))?.sold, 3n);
      await again.close();
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
