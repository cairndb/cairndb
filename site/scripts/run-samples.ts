/**
 * Runs every sample in `samples/run/` in Node, each in a new empty folder that is removed after,
 * and fails if any ends with an error. The samples check their own results with `assert` (lines
 * marked `// hide`, which the pages leave out). `samples/types/` is only type-checked, by the
 * build.
 *
 * Needs the built `cairndb` package with its wasm file. Run: node scripts/run-samples.ts
 */
import { spawnSync } from "node:child_process";
import { mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const folder = fileURLToPath(new URL("../samples/run/", import.meta.url));
const samples = readdirSync(folder).filter((f) => f.endsWith(".ts"));
if (samples.length === 0) {
  console.log(`FAILED  no samples found in ${folder}`);
  process.exit(1);
}
const failed: string[] = [];
for (const sample of samples) {
  const cwd = mkdtempSync(join(tmpdir(), "cairndb-sample-"));
  try {
    const run = spawnSync(process.execPath, [join(folder, sample)], {
      cwd,
      encoding: "utf8",
      timeout: 60_000,
    });
    if (run.status === 0) {
      console.log(`ok      ${sample}`);
    } else {
      failed.push(sample);
      console.log(`FAILED  ${sample} (exit ${run.status ?? run.signal})`);
      process.stdout.write(run.stdout);
      process.stdout.write(run.stderr);
    }
  } finally {
    rmSync(cwd, { recursive: true, force: true });
  }
}
console.log(`${samples.length - failed.length} of ${samples.length} samples ran`);
if (failed.length > 0) process.exit(1);
