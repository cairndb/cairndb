/**
 * Checks every test vector in spec/vectors/ against its JSON schema: a vector in
 * `spec/vectors/<area>/` (sub-folders included) against `spec/vectors/<area>.schema.json`. Fails
 * if a vector does not match, a file is not valid JSON, an area has no schema, or a schema has no
 * area (so a schema added ahead of its vectors is still compiled).
 *
 * Run: node scripts/check-vectors.ts
 */
import { readdirSync, readFileSync } from "node:fs";
import { join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { Ajv2020 } from "ajv/dist/2020.js";

const root = fileURLToPath(new URL("../", import.meta.url));
const vectors = join(root, "spec", "vectors");

/** The `.json` files under a folder, at any depth. */
function jsonFiles(folder: string): string[] {
  return readdirSync(folder, { recursive: true, encoding: "utf8" })
    .filter((name) => name.endsWith(".json"))
    .map((name) => join(folder, name))
    .sort();
}

function readJson(file: string): unknown {
  return JSON.parse(readFileSync(file, "utf8"));
}

// Strict mode stays on (an unknown keyword is an error), except Ajv's own style rule on types:
// the schemas are valid JSON Schema 2020-12 that leave `type` out where `properties` says enough.
const ajv = new Ajv2020({ allErrors: true, strictTypes: false });
const problems: string[] = [];
let checked = 0;

const areas = readdirSync(vectors, { withFileTypes: true })
  .filter((entry) => entry.isDirectory())
  .map((entry) => entry.name)
  .sort();

const schemaAreas = readdirSync(vectors)
  .filter((name) => name.endsWith(".schema.json"))
  .map((name) => name.slice(0, -".schema.json".length));
for (const area of schemaAreas) {
  if (!areas.includes(area)) {
    problems.push(`spec/vectors/${area}.schema.json has no folder spec/vectors/${area}/: add one`);
  }
}

for (const area of areas) {
  const schemaFile = join(vectors, `${area}.schema.json`);
  if (!schemaAreas.includes(area)) {
    problems.push(`spec/vectors/${area}/ has no schema: add spec/vectors/${area}.schema.json`);
    continue;
  }
  let validate: ReturnType<typeof ajv.compile>;
  try {
    validate = ajv.compile(readJson(schemaFile) as object);
  } catch (error) {
    problems.push(`spec/vectors/${area}.schema.json: ${(error as Error).message}`);
    continue;
  }
  for (const file of jsonFiles(join(vectors, area))) {
    const name = relative(root, file).replaceAll("\\", "/");
    checked += 1;
    let vector: unknown;
    try {
      vector = readJson(file);
    } catch (error) {
      problems.push(`${name}: not valid JSON: ${(error as Error).message}`);
      continue;
    }
    if (!validate(vector)) {
      for (const e of validate.errors ?? []) {
        problems.push(`${name}: ${e.instancePath || "/"} ${e.message ?? "does not match"}`);
      }
    }
  }
}

if (problems.length > 0) {
  for (const problem of problems) console.error(`vectors: ${problem}`);
  process.exit(1);
}
console.log(`vectors: ${checked} file(s) in ${areas.length} area(s) match their schemas`);
