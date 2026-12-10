/**
 * Runs the README's quickstart (`generated/quickstart.ts`, from `extract.ts`) in Node, as an app
 * would run it, and checks that it ends without an error, that its live query printed only the
 * product low on stock, and that its conflict arose and was resolved on both devices.
 *
 * Run: node scripts/run-node.ts
 */
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const script = fileURLToPath(new URL("../generated/quickstart.ts", import.meta.url));
const run = spawnSync(process.execPath, [script], { encoding: "utf8", timeout: 60_000 });
process.stdout.write(run.stdout);
process.stderr.write(run.stderr);
if (run.status !== 0) {
  console.error(`the quickstart failed in Node (exit ${run.status ?? run.signal})`);
  process.exit(1);
}
const lines = run.stdout.split(/\r?\n/);
const expected: [line: string, what: string][] = [
  ["reorder: [ 'Matcha' ]", "the live query"],
  ["in conflict: [ 'tea' ]", "the conflict"],
  ["still in conflict: []", "the resolved conflict"],
];
for (const [line, what] of expected) {
  if (!lines.includes(line)) {
    console.error(`the quickstart did not print \`${line}\` (${what})`);
    process.exit(1);
  }
}
console.log("the README quickstart ran in Node");
