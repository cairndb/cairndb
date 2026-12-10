/**
 * Writes sent again: in browsers a tab sends its writes to the tab holding the database, with a
 * request id, and sends them again to the next tab that holds it if no answer came. The database
 * remembers each request it stored, so none is stored twice. These tests send the requests
 * directly, as such a tab does.
 */
import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, describe, test } from "node:test";
import { internal } from "../src/internals.ts";
import { createDatabase, StorageFullError } from "../src/node.ts";
import type { WriteOp } from "../src/protocol.ts";
import { wasmMissing } from "./wasm-available.ts";

const dirs: string[] = [];
after(() => {
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
});

const collections = {
  notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
  drafts: { schema: { primaryKey: "id", local: true, fields: { id: { type: "string" } } } },
} as const;

/** Sends `ops` as the forwarded write `request`. */
function send(db: object, ops: WriteOp[], request: string): Promise<unknown> {
  return (db as { [internal]: { request(r: unknown): Promise<unknown> } })[internal].request({
    op: "write",
    ops,
    request,
  });
}

describe("writes sent again", { skip: wasmMissing() }, () => {
  test("a write to local-only collections only is stored once", async () => {
    const db = await createDatabase({ name: "resend", collections });
    const draft: WriteOp = { op: "insert", collection: "drafts", values: {} };
    const first = await send(db, [draft], "tab:1");
    const again = await send(db, [draft], "tab:1");
    assert.deepEqual(again, first);
    assert.equal(await db.collections.drafts.count().exec(), 1);
    // Another request is another write.
    await send(db, [draft], "tab:2");
    assert.equal(await db.collections.drafts.count().exec(), 2);
    await db.close();
  });

  test("a request whose commit failed is not answered from the record", async () => {
    const dir = mkdtempSync(join(tmpdir(), "cairndb-resend-"));
    dirs.push(dir);
    const path = join(dir, "resend.cairndb");
    const db = await createDatabase({
      name: "resend",
      path,
      deviceFolder: join(dir, "devices"),
      collections,
    });
    await db.collections.notes.insert({ id: "first" });
    // The database file fails its writes, as on a full disk; the write-number record does not.
    const fs = (
      globalThis as unknown as {
        __cairndbNodeFs: {
          open: (path: string, ...rest: unknown[]) => number;
          write: (fd: number, ...rest: unknown[]) => number;
        };
      }
    ).__cairndbNodeFs;
    const { open, write } = fs;
    const databaseFds = new Set<number>();
    fs.open = (file, ...rest) => {
      const fd = open(file, ...rest);
      if (file.startsWith(path)) databaseFds.add(fd);
      return fd;
    };
    await db.close();
    const reopened = await createDatabase({
      name: "resend",
      path,
      deviceFolder: join(dir, "devices"),
      collections,
    });
    fs.write = (fd, ...rest) => (databaseFds.has(fd) ? 2 : write(fd, ...rest));
    try {
      await assert.rejects(
        send(reopened, [{ op: "insert", collection: "notes", values: { id: "lost" } }], "tab:9"),
        StorageFullError,
      );
    } finally {
      fs.write = write;
      fs.open = open;
    }
    // The next write takes the write numbers given back.
    await reopened.collections.notes.insert({ id: "next" });
    // Sent again, the failed request is stored now, not answered from the record.
    await send(reopened, [{ op: "insert", collection: "notes", values: { id: "lost" } }], "tab:9");
    assert.ok(await reopened.collections.notes.get("lost"));
    await reopened.close();
  });
});
