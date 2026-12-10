/**
 * Runs the README's quickstart (`generated/quickstart.ts`, from `extract.ts`) in Node, as an app
 * would run it, and checks that it ends without an error and that its live query printed only
 * the product low on stock.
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
if (!run.stdout.split(/\r?\n/).includes("reorder: [ 'Matcha' ]")) {
  console.error("the quickstart's live query did not print `reorder: [ 'Matcha' ]`");
  process.exit(1);
}
console.log("the README quickstart ran in Node");
