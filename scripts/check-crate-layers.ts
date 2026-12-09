/**
 * Checks that crates depend only downwards (CONTRIBUTING.md section 5): a workspace crate may
 * depend only on workspace crates in lower layers of scripts/crate-layers.json.
 *
 * Run: node scripts/check-crate-layers.ts
 */
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";

interface Dependency {
  name: string;
  kind: string | null;
}
interface Package {
  name: string;
  id: string;
  dependencies: Dependency[];
}
interface Metadata {
  packages: Package[];
  workspace_members: string[];
}
interface LayerFile {
  layers: string[][];
}

const layerFile = JSON.parse(
  readFileSync(new URL("crate-layers.json", import.meta.url), "utf8"),
) as LayerFile;

const layerOf = new Map<string, number>();
layerFile.layers.forEach((layer, index) => {
  for (const crate of layer) layerOf.set(crate, index);
});

const metadata = JSON.parse(
  execFileSync("cargo", ["metadata", "--format-version", "1", "--no-deps"], {
    encoding: "utf8",
  }),
) as Metadata;

const members = new Set(metadata.workspace_members);
const workspaceCrates = metadata.packages.filter((p) => members.has(p.id));
const workspaceNames = new Set(workspaceCrates.map((p) => p.name));
const problems: string[] = [];

for (const crate of workspaceCrates) {
  const layer = layerOf.get(crate.name);
  if (layer === undefined) {
    problems.push(`${crate.name} is not listed in scripts/crate-layers.json`);
    continue;
  }
  for (const dependency of crate.dependencies) {
    if (!workspaceNames.has(dependency.name) || dependency.kind === "dev") continue;
    const dependencyLayer = layerOf.get(dependency.name);
    if (dependencyLayer !== undefined && dependencyLayer >= layer) {
      problems.push(
        `${crate.name} (layer ${layer}) depends on ${dependency.name} (layer ${dependencyLayer}): crates may depend only on lower layers`,
      );
    }
  }
}

for (const listed of layerOf.keys()) {
  if (!workspaceNames.has(listed)) {
    problems.push(`${listed} is listed in scripts/crate-layers.json but is not a workspace crate`);
  }
}

if (problems.length > 0) {
  for (const problem of problems) console.error(`crate layers: ${problem}`);
  process.exit(1);
}
console.log(`crate layers: ${workspaceCrates.length} crate(s) depend only downwards`);
