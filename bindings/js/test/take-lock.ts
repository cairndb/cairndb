/**
 * A process for `lock-file.test.ts`: waits until the time given, takes the lock of the database
 * file given, prints `taken` or `locked`, and keeps the lock until its input ends, so the others
 * see it however late they start.
 *
 * Usage: node take-lock.ts <path> <start time in ms>
 */
import { DatabaseLockedError } from "../src/errors.ts";
import { takeLock } from "../src/lock-file.ts";

const [path, start] = process.argv.slice(2);
while (Date.now() < Number(start)) {
  // Start together with the other processes.
}
try {
  const lock = await takeLock(path as string);
  process.stdout.write("taken\n");
  process.stdin.resume();
  await new Promise((resolve) => process.stdin.on("end", resolve));
  lock.release();
} catch (error) {
  process.stdout.write(error instanceof DatabaseLockedError ? "locked\n" : `${String(error)}\n`);
}
