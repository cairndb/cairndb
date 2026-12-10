/** The lock file that keeps a database file in Node to one process at a time. */
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, describe, test } from "node:test";
import { fileURLToPath } from "node:url";
import { Worker } from "node:worker_threads";
import { DatabaseLockedError, StorageError } from "../src/errors.ts";
import { HOST, SPACE, takeLock } from "../src/lock-file.ts";
import { createDatabase } from "../src/node.ts";
import { deviceId } from "../src/testing-node.ts";
import { wasmMissing } from "./wasm-available.ts";

const dirs: string[] = [];
function tempDir(): string {
  const dir = mkdtempSync(join(tmpdir(), "cairndb-lock-"));
  dirs.push(dir);
  return dir;
}
after(() => {
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
});

/** The id of a process that has ended. */
function endedProcess(): number {
  const child = spawnSync(process.execPath, ["-e", "process.stdout.write(String(process.pid))"]);
  return Number(child.stdout.toString());
}

const TOKEN = "0123456789abcdef0123456789abcdef";

/** A lock's text, as process `pid` on this host writes it. */
function lockText(pid: number, host = HOST, space = SPACE): string {
  return `${pid}\n${TOKEN}\n${host}\n${space}\n`;
}

describe("lock files", () => {
  test("one holder at a time in a process, and released for the next", async () => {
    const path = join(tempDir(), "db");
    const lock = await takeLock(path);
    assert.match(
      readFileSync(lock.path, "utf8"),
      new RegExp(`^${process.pid}\\n[0-9a-f]{32}\\n[^\\n]+\\n[^\\n]+\\n$`),
    );
    await assert.rejects(
      takeLock(path),
      (e: unknown) => e instanceof DatabaseLockedError && /open in this process/.test(e.message),
    );
    lock.release();
    assert.equal(existsSync(lock.path), false);
    (await takeLock(path)).release();
  });

  test("a lock file that does not name a process is never taken over", async () => {
    const path = join(tempDir(), "db");
    for (const text of ["", "12", "not a lock", `12\n${TOKEN}\n`, `12\n${TOKEN}\n${HOST}\n`]) {
      writeFileSync(`${path}.lock`, text);
      await assert.rejects(
        takeLock(path),
        (e: unknown) =>
          e instanceof DatabaseLockedError && e.message.includes(`delete ${path}.lock`),
      );
      assert.equal(readFileSync(`${path}.lock`, "utf8"), text);
    }
  });

  test("a lock left by a process that ended is taken over", async () => {
    const path = join(tempDir(), "db");
    const left = lockText(endedProcess());
    writeFileSync(`${path}.lock`, left);
    const lock = await takeLock(path);
    assert.notEqual(readFileSync(lock.path, "utf8"), left);
    lock.release();
  });

  test("a lock with this process's id is never taken over", async () => {
    // A worker thread's lock, or one left by an earlier process with the same id.
    const path = join(tempDir(), "db");
    writeFileSync(`${path}.lock`, lockText(process.pid));
    await assert.rejects(
      takeLock(path),
      (e: unknown) =>
        e instanceof DatabaseLockedError &&
        /another worker thread/.test(e.message) &&
        e.message.includes(`delete ${path}.lock`),
    );
    assert.equal(readFileSync(`${path}.lock`, "utf8"), lockText(process.pid));
  });

  test("a worker thread cannot take a lock its process holds", async () => {
    const path = join(tempDir(), "db");
    const lock = await takeLock(path);
    try {
      const source = new URL("../src/lock-file.ts", import.meta.url).href;
      const worker = new Worker(
        `import { takeLock } from ${JSON.stringify(source)};
         import { parentPort, workerData } from "node:worker_threads";
         takeLock(workerData).then(
           () => parentPort.postMessage("taken"),
           (e) => parentPort.postMessage(e.code),
         );`,
        { eval: true, workerData: path },
      );
      const answer = await new Promise((resolve, reject) => {
        worker.once("message", resolve);
        worker.once("error", reject);
      });
      await worker.terminate();
      assert.equal(answer, "databaseLocked");
      assert.match(readFileSync(lock.path, "utf8"), new RegExp(`^${process.pid}\\n`));
    } finally {
      lock.release();
    }
  });

  test("a lock of another host or container is never taken over", async () => {
    // Its process id says nothing here: process 1 of another container, this one's included.
    const path = join(tempDir(), "db");
    const others = [
      lockText(process.pid, "another-host"),
      lockText(endedProcess(), "another-host"),
      // Same host name, another process-id namespace (host networking), or another start.
      lockText(endedProcess(), HOST, "pid:[4026532999] another-boot"),
    ];
    for (const text of others) {
      writeFileSync(`${path}.lock`, text);
      await assert.rejects(
        takeLock(path),
        (e: unknown) =>
          e instanceof DatabaseLockedError &&
          /another host, in another container/.test(e.message) &&
          e.message.includes(`delete ${path}.lock`),
      );
      assert.equal(readFileSync(`${path}.lock`, "utf8"), text);
    }
  });

  test("a take-over marker left by a process that ended is never removed automatically", async () => {
    const path = join(tempDir(), "db");
    const marker = `${path}.lock.break`;
    const left = lockText(endedProcess());
    writeFileSync(`${path}.lock`, left);
    writeFileSync(marker, TOKEN);
    // Old, or dated ahead (a clock set back): stale either way.
    for (const offset of [-60_000, 60_000]) {
      const time = new Date(Date.now() + offset);
      utimesSync(marker, time, time);
      await assert.rejects(
        takeLock(path),
        (e: unknown) =>
          e instanceof DatabaseLockedError &&
          e.message.includes(`delete ${path}.lock and ${marker}`),
      );
      assert.equal(readFileSync(marker, "utf8"), TOKEN);
      assert.equal(readFileSync(`${path}.lock`, "utf8"), left);
    }
    // A fresh marker means a take-over is under way: the lock is left alone meanwhile.
    const now = new Date();
    utimesSync(marker, now, now);
    await assert.rejects(takeLock(path), (e: unknown) => /kept changing/.test(String(e)));
    assert.equal(readFileSync(`${path}.lock`, "utf8"), left);
    // Deleted by hand, the left lock is taken over.
    rmSync(marker);
    (await takeLock(path)).release();
  });

  test("a running process's lock is refused with what to do", async () => {
    const path = join(tempDir(), "db");
    const child = spawn(process.execPath, ["-e", "setTimeout(() => {}, 60000)"]);
    try {
      writeFileSync(`${path}.lock`, lockText(child.pid ?? 0));
      await assert.rejects(
        takeLock(path),
        (e: unknown) =>
          e instanceof DatabaseLockedError &&
          e.message.includes(`process id ${child.pid}`) &&
          e.message.includes("close it there first"),
      );
    } finally {
      child.kill();
    }
  });

  test("on Windows, a lock file this account may not read is a storage error, not a race", {
    skip: process.platform !== "win32" && "Windows only",
  }, async () => {
    const dir = tempDir();
    const path = join(dir, "db");
    writeFileSync(`${path}.lock`, `${endedProcess()}\n${"0".repeat(32)}\n${HOST}\n${SPACE}\n`);
    const user = process.env.USERNAME ?? "";
    spawnSync("icacls", [`${path}.lock`, "/deny", `${user}:(R)`]);
    try {
      await assert.rejects(takeLock(path), (e: unknown) => e instanceof StorageError);
    } finally {
      spawnSync("icacls", [`${path}.lock`, "/remove:d", user]);
    }
  });

  test("processes racing for a left lock: exactly one takes it", async () => {
    const script = fileURLToPath(new URL("./take-lock.ts", import.meta.url));
    for (let round = 0; round < 3; round++) {
      const path = join(tempDir(), "db");
      writeFileSync(`${path}.lock`, lockText(endedProcess()));
      const start = Date.now() + 1500;
      const children = Array.from({ length: 6 }, () =>
        spawn(process.execPath, [script, path, String(start)]),
      );
      const closed = children.map((child) => new Promise((done) => child.on("close", done)));
      // Each answers once; the one that took the lock holds it until every one has answered.
      const results = await Promise.all(
        children.map(
          (child) =>
            new Promise<string>((resolve, reject) => {
              let out = "";
              child.stdout.on("data", (chunk) => {
                out += chunk;
                if (out.includes("\n")) resolve(out.trim());
              });
              child.on("error", reject);
              child.on("close", () => resolve(out.trim()));
            }),
        ),
      );
      for (const child of children) child.stdin.end();
      await Promise.all(closed);
      assert.equal(results.filter((r) => r === "taken").length, 1, results.join(", "));
      assert.equal(results.filter((r) => r === "locked").length, 5, results.join(", "));
    }
  });
});

describe("one database file, however it is spelled", { skip: wasmMissing() }, () => {
  test("a path through a link opens the same lock and the same device id", async () => {
    const dir = tempDir();
    const real = join(dir, "real");
    mkdirSync(real);
    const link = join(dir, "link");
    // A junction on Windows, which needs no special rights; a symbolic link elsewhere.
    symlinkSync(real, link, "junction");
    const deviceFolder = join(dir, "devices");
    const collections = {
      notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
    } as const;
    const db = await createDatabase({
      name: "notes",
      path: join(real, "notes.cairndb"),
      deviceFolder,
      collections,
    });
    const id = await deviceId(db);
    await assert.rejects(
      createDatabase({ name: "notes", path: join(link, "notes.cairndb"), deviceFolder }),
      DatabaseLockedError,
    );
    await db.close();
    const again = await createDatabase({
      name: "notes",
      path: join(link, ".", "notes.cairndb"),
      deviceFolder,
      collections,
    });
    assert.equal(await deviceId(again), id);
    await again.close();
  });
});
