/**
 * Checks the Rust workspace against ARCHITECTURE.md section 1:
 *
 * - every workspace crate is listed in scripts/crate-layers.json, and every listed crate exists;
 * - a crate depends only on crates in lower layers, or, in a layer marked `ordered` (the
 *   add-ons), also on the crates listed before it in that layer;
 * - every crate has a README.md (ADR 0002).
 *
 * Run: node scripts/check-crate-layers.ts
 */
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

export interface Layer {
  name: string;
  /** Whether a crate may depend on the crates listed before it in this layer. */
  ordered?: boolean;
  crates: string[];
}

/** A workspace crate, as the check needs it. */
export interface Crate {
  name: string;
  /** The names of the crates it depends on, development dependencies left out. */
  dependencies: string[];
  hasReadme: boolean;
}

interface Position {
  layer: number;
  /** The place in an ordered layer; undefined in other layers. */
  order: number | undefined;
}

/** Everything wrong with the crates against the layers, as one message per problem. */
export function layerProblems(layers: Layer[], crates: Crate[]): string[] {
  const positions = new Map<string, Position>();
  const problems: string[] = [];
  layers.forEach((layer, index) => {
    layer.crates.forEach((crate, order) => {
      if (positions.has(crate))
        problems.push(`${crate} is listed twice in scripts/crate-layers.json`);
      positions.set(crate, { layer: index, order: layer.ordered ? order : undefined });
    });
  });
  const names = new Set(crates.map((crate) => crate.name));

  for (const crate of crates) {
    if (!crate.hasReadme) problems.push(`${crate.name} has no README.md`);
    const position = positions.get(crate.name);
    if (position === undefined) {
      problems.push(`${crate.name} is not listed in scripts/crate-layers.json`);
      continue;
    }
    for (const dependency of crate.dependencies) {
      const target = positions.get(dependency);
      if (!names.has(dependency) || target === undefined || mayDepend(position, target)) continue;
      problems.push(
        `${crate.name} (layer ${position.layer}, ${layers[position.layer]?.name}) depends on ` +
          `${dependency} (layer ${target.layer}, ${layers[target.layer]?.name}): ` +
          "crates may depend only on lower layers, and add-ons only on add-ons listed before them",
      );
    }
  }
  for (const listed of positions.keys()) {
    if (!names.has(listed)) {
      problems.push(
        `${listed} is listed in scripts/crate-layers.json but is not a workspace crate`,
      );
    }
  }
  return problems;
}

function mayDepend(from: Position, to: Position): boolean {
  if (to.layer < from.layer) return true;
  return (
    to.layer === from.layer &&
    from.order !== undefined &&
    to.order !== undefined &&
    to.order < from.order
  );
}

interface Metadata {
  packages: {
    name: string;
    id: string;
    manifest_path: string;
    dependencies: { name: string; kind: string | null }[];
  }[];
  workspace_members: string[];
}

/** The workspace crates, from `cargo metadata`. */
function workspaceCrates(): Crate[] {
  const metadata = JSON.parse(
    execFileSync("cargo", ["metadata", "--format-version", "1", "--no-deps"], {
      encoding: "utf8",
    }),
  ) as Metadata;
  const members = new Set(metadata.workspace_members);
  return metadata.packages
    .filter((p) => members.has(p.id))
    .map((p) => ({
      name: p.name,
      dependencies: p.dependencies.filter((d) => d.kind !== "dev").map((d) => d.name),
      hasReadme: existsSync(join(dirname(p.manifest_path), "README.md")),
    }));
}

function main(): void {
  const { layers } = JSON.parse(
    readFileSync(new URL("crate-layers.json", import.meta.url), "utf8"),
  ) as { layers: Layer[] };
  const crates = workspaceCrates();
  const problems = layerProblems(layers, crates);
  if (problems.length > 0) {
    for (const problem of problems) console.error(`crate layers: ${problem}`);
    process.exit(1);
  }
  console.log(`crate layers: ${crates.length} crate(s) depend only downwards, each with a README`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main();
