/**
 * Installs the packages as users get them and runs the README's quickstart against them:
 *
 * 1. `npm pack` packs `cairndb` and `@cairndb/react` (their `prepack` builds them again; the
 *    `cairndb` one needs the wasm build).
 * 2. A new project outside the repository installs the two tarballs, with React, its types and
 *    TypeScript at the exact versions `examples/readme` uses, and with install scripts off: no
 *    package's own code runs while installing. Only these direct dependencies are exact; with no
 *    lockfile, their own dependencies take the newest version their ranges allow. This step needs the npm registry, or an npm cache
 *    that holds those packages.
 * 3. The project type-checks the quickstart and the React example (strict, the packages' own
 *    `.d.ts` files checked too) with `nodenext` and with `bundler` module resolution, then runs
 *    the quickstart in Node and checks what it prints, as `examples/readme` does.
 * 4. `@cairndb/relay-cloudflare`, packed too, makes a relay's folder with its command, and
 *    `wrangler` bundles the Worker there without deploying it. It needs `worker/pkg/`
 *    (`relay/server/cloudflare/scripts/build.ts`).
 *
 * The project is removed at the end unless `KEEP_PACKED_INSTALL` is set. `scripts/check.sh` runs
 * this only when `PACKED_INSTALL` is set, because it needs the network.
 *
 * Run: node scripts/packed-install.ts
 */
import { spawnSync } from "node:child_process";
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));

/** Runs a command; throws if it fails, else returns what it printed. */
function run(command: string, args: string[], cwd: string): string {
  console.log(`> ${command} ${args.join(" ")}  (in ${cwd})`);
  // npm is a .cmd file on Windows, which only a shell starts; its arguments here have no spaces.
  const result = spawnSync(command, args, {
    cwd,
    encoding: "utf8",
    shell: command === "npm" && process.platform === "win32",
    timeout: 600_000,
  });
  process.stdout.write(result.stdout ?? "");
  process.stderr.write(result.stderr ?? "");
  if (result.status !== 0) {
    throw new Error(
      `failed: ${command} ${args.join(" ")} (exit ${result.status ?? result.signal})`,
    );
  }
  return result.stdout ?? "";
}

const project = mkdtempSync(join(tmpdir(), "cairndb-packed-"));
try {
  if (/\s/.test(project)) {
    throw new Error(
      `the temporary folder's path has a space, which this script cannot pass: ${project}`,
    );
  }
  // 1. The tarballs, as `npm publish` would upload them.
  const packs = join(project, "packs");
  mkdirSync(packs);
  for (const pkg of ["bindings/js", "integrations/react", "relay/server/cloudflare"]) {
    run("npm", ["pack", "--pack-destination", packs], join(root, pkg));
  }
  const tarballs = readdirSync(packs).filter((name) => name.endsWith(".tgz"));
  const tarball = (prefix: string) => {
    // The name, then the version: `cairndb-` alone would match `cairndb-react-` too.
    const found = tarballs.find(
      (name) => name.startsWith(prefix) && /^\d/.test(name.slice(prefix.length)),
    );
    if (!found) throw new Error(`no tarball of ${prefix}<version> in ${tarballs.join(", ")}`);
    return `file:packs/${found}`;
  };

  // 2. A project that installs them, with the versions the README example uses.
  const example = JSON.parse(readFileSync(join(root, "examples/readme/package.json"), "utf8")) as {
    dependencies: Record<string, string>;
    devDependencies: Record<string, string>;
  };
  const version = (name: string) => {
    const found = example.dependencies[name] ?? example.devDependencies[name];
    if (!found) throw new Error(`examples/readme/package.json has no version of ${name}`);
    if (!/^\d+\.\d+\.\d+$/.test(found)) {
      throw new Error(
        `examples/readme/package.json gives ${name} as ${found}: pin it to an exact version, such as 1.2.3`,
      );
    }
    return found;
  };
  writeFileSync(
    join(project, "package.json"),
    `${JSON.stringify(
      {
        name: "cairndb-packed-install",
        private: true,
        type: "module",
        dependencies: {
          cairndb: tarball("cairndb-"),
          "@cairndb/react": tarball("cairndb-react-"),
          react: version("react"),
          "react-dom": version("react-dom"),
        },
        devDependencies: {
          "@types/react": version("@types/react"),
          "@types/react-dom": version("@types/react-dom"),
          typescript: version("typescript"),
        },
      },
      null,
      2,
    )}\n`,
  );
  run(
    "npm",
    ["install", "--ignore-scripts", "--no-audit", "--no-fund", "--prefer-offline"],
    project,
  );

  // 3. The README's code, taken out as the README test takes it.
  run(process.execPath, ["examples/readme/scripts/extract.ts"], root);
  for (const file of ["quickstart.ts", "app.tsx"]) {
    copyFileSync(join(root, "examples/readme/generated", file), join(project, file));
  }
  const compilerOptions = {
    strict: true,
    noEmit: true,
    skipLibCheck: false,
    target: "es2022",
    lib: ["es2023", "dom", "dom.iterable"],
    jsx: "react-jsx",
  };
  for (const resolution of ["nodenext", "bundler"]) {
    const config = `tsconfig.${resolution}.json`;
    writeFileSync(
      join(project, config),
      JSON.stringify({
        compilerOptions: {
          ...compilerOptions,
          module: resolution === "nodenext" ? "nodenext" : "esnext",
          moduleResolution: resolution,
        },
        files: ["quickstart.ts", "app.tsx"],
      }),
    );
    run("npm", ["exec", "--", "tsc", "-p", config], project);
  }
  const printed = run(process.execPath, ["quickstart.ts"], project).split(/\r?\n/);
  for (const line of ["reorder: [ 'Matcha' ]", "in conflict: [ 'tea' ]", "still in conflict: []"]) {
    if (!printed.includes(line)) throw new Error(`the quickstart did not print \`${line}\``);
  }
  console.log("the packed packages install, type-check and run the README quickstart");

  // 4. A relay's folder made by the packed command, bundled as a deploy would, and not deployed.
  const relay = "@cairndb/relay-cloudflare";
  const packed = join(project, tarball("cairndb-relay-cloudflare-").slice("file:".length));
  const command = ["exec", "--yes", `--package=${packed}`, "--", "cairndb-relay-cloudflare"];
  run("npm", [...command, "setup", "shop-relay", "--no-deploy"], project);
  const folder = join(project, "shop-relay");
  const manifest = join(folder, "package.json");
  const made = JSON.parse(readFileSync(manifest, "utf8"));
  if (!made.dependencies[relay]) throw new Error(`the relay's folder does not ask for ${relay}`);
  made.dependencies[relay] = `file:${packed}`;
  writeFileSync(manifest, JSON.stringify(made));
  run(
    "npm",
    ["install", "--ignore-scripts", "--no-audit", "--no-fund", "--prefer-offline"],
    folder,
  );
  // Settings of another Worker in a folder above must not win over the relay's.
  writeFileSync(join(project, "wrangler.json"), JSON.stringify({ name: "other", main: "no.js" }));
  const bundled = run("npm", ["run", "deploy", "--", "--dry-run"], folder);
  if (!/env\.RELAY/.test(bundled)) throw new Error(`no relay in the Worker:\n${bundled}`);
  console.log("the packed relay sets up a folder that wrangler bundles");
} catch (error) {
  console.error(error instanceof Error ? error.message : error);
  process.exitCode = 1;
} finally {
  if (process.env.KEEP_PACKED_INSTALL) console.log(`kept ${project}`);
  else rmSync(project, { recursive: true, force: true });
}
