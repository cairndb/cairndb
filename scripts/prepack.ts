/**
 * The first step of each npm package's `prepack`: removes the package's `dist/` (the package
 * script then builds it again, so nothing stale is packed) and copies the repository's license
 * files in, so that every package carries them. The copies are not committed.
 *
 * Run (from a package's folder): node ../../scripts/prepack.ts
 */
import { copyFileSync, rmSync } from "node:fs";

rmSync("dist", { recursive: true, force: true });
for (const name of ["LICENSE-APACHE", "LICENSE-MIT"]) {
  copyFileSync(new URL(`../${name}`, import.meta.url), name);
}
