/** What `setup` needs of the computer: files, npm, Cloudflare's tool and the network. */
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const WRANGLER = join("node_modules", "wrangler", "bin", "wrangler.js");

/** Runs a program in `cwd`: whether it ended well, and what it said unless it is shown. */
function run(command, args, { cwd, env = {}, isShown = false, isShell = false }) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, {
      cwd,
      env: { ...process.env, ...env },
      shell: isShell,
      stdio: isShown ? "inherit" : ["ignore", "pipe", "pipe"],
    });
    let text = "";
    for (const stream of [child.stdout, child.stderr]) {
      stream?.on("data", (data) => {
        text += data;
      });
    }
    child.once("error", reject);
    child.once("close", (status) => resolve({ isWell: status === 0, text }));
  });
}

export const tools = {
  say: (text) => console.log(text),
  newKey: () => randomBytes(32).toString("hex"),
  hasFiles: (folder) => existsSync(folder) && readdirSync(folder).length > 0,

  /** Writes new files only; those with a secret are for this user alone. */
  write(folder, files) {
    mkdirSync(folder, { recursive: true });
    for (const [name, text] of Object.entries(files)) {
      const mode = name === "secrets.json" ? 0o600 : 0o666;
      writeFileSync(join(folder, name), text, { flag: "wx", mode });
    }
  },

  edit(folder, name, from, to) {
    const file = join(folder, name);
    const text = readFileSync(file, "utf8");
    if (!text.includes(from)) throw new Error(`${file}: no line ${from}`);
    writeFileSync(
      file,
      text.replace(from, () => to),
    );
  },

  /** Whether Cloudflare's tool can ask the person: it asks nothing in a pipe or in CI. */
  isAsked: () => Boolean(process.stdin.isTTY && process.stdout.isTTY && !process.env.CI),

  /**
   * Installs what the folder's project asks for: whether all of it is there. Always with npm: pnpm
   * refuses the install scripts that `wrangler` brings. In a workspace, npm puts it elsewhere.
   */
  async install(folder) {
    const done = await run("npm install", [], { cwd: folder, isShown: true, isShell: true });
    const needed = [WRANGLER, join("node_modules", "@cairndb", "relay-cloudflare", "worker")];
    return done.isWell && needed.every((path) => existsSync(join(folder, path)));
  },

  /** Runs the folder's `wrangler`; also gives the Worker and the addresses that a deploy reports. */
  async wrangler(folder, args, { isShown = false } = {}) {
    const reports = mkdtempSync(join(tmpdir(), "cairndb-relay-setup-"));
    const report = join(reports, "report.ndjson");
    try {
      const env = { WRANGLER_OUTPUT_FILE_PATH: report };
      const done = await run(process.execPath, [WRANGLER, ...args], { cwd: folder, env, isShown });
      const lines = existsSync(report) ? readFileSync(report, "utf8").split("\n") : [];
      const entries = lines.filter(Boolean).map((line) => JSON.parse(line));
      const deployed = entries.findLast((entry) => entry.type === "deploy");
      return { ...done, worker: deployed?.worker_name, targets: deployed?.targets ?? [] };
    } finally {
      rmSync(reports, { recursive: true, force: true });
    }
  },

  /** Whether `url` answers well within two minutes. */
  async answers(url) {
    const end = Date.now() + 120_000;
    while (Date.now() < end) {
      const answer = await fetch(url, { signal: AbortSignal.timeout(10_000) }).catch(
        () => undefined,
      );
      if (answer?.ok) return true;
      await new Promise((resolve) => setTimeout(resolve, 2_000));
    }
    return false;
  },
};
