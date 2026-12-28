/**
 * The `setup` command, with a program in the place of Cloudflare's tool: it notes how it was
 * called and answers as `wrangler` 4.172 does. Nothing here talks to Cloudflare.
 */
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { type TestContext, test } from "node:test";
import { fileURLToPath } from "node:url";
import { SetupError, setup } from "../setup/setup.js";
import { tools } from "../setup/tools.js";

const WRANGLER = `
const { appendFileSync, readFileSync, writeFileSync } = require("node:fs");
const args = process.argv.slice(2);
const state = JSON.parse(readFileSync("state.json", "utf8"));
const origin = /"CAIRNDB_RELAY_ORIGIN": "(.*)"/.exec(readFileSync("wrangler.json", "utf8"))[1];
appendFileSync("calls.ndjson", JSON.stringify({ args, origin }) + "\\n");
const fail = (text) => { console.error(text); process.exit(1); };
if (args[0] === "whoami") console.log(state.isSignedOut ? "You are not authenticated. Please run \`wrangler login\`." : "You are logged in");
if (args[0] === "login" && state.isLoginRefused) fail("refused");
if (args[0] === "deployments" && state.list !== "there") fail(state.list ?? "This Worker does not exist on your account. [code: 10007]");
if (args[0] === "r2" && state.r2) fail(state.r2);
if (args[0] === "deploy") {
  if (state.refusedDeploys?.includes(origin ? 2 : 1)) fail("refused");
  appendFileSync(process.env.WRANGLER_OUTPUT_FILE_PATH, JSON.stringify({ type: "wrangler-session" }) + "\\n" + JSON.stringify({ type: "deploy", worker_name: state.worker ?? "shop", targets: state.targets ?? ["https://shop.someone.workers.dev"] }) + "\\n");
}
`;

interface Call {
  args: string[];
  origin: string;
}

/** Runs `setup` in a new folder named `shop`, with Cloudflare in `state`. */
function start(t: TestContext, state: object = {}, { isAnswering = true, isAsked = true } = {}) {
  const parent = mkdtempSync(join(tmpdir(), "cairndb-setup-test-"));
  t.after(() => rmSync(parent, { recursive: true, force: true }));
  const folder = join(parent, "shop");
  const said: string[] = [];
  const asked: string[] = [];
  const instead = {
    ...tools,
    say: (text: string) => said.push(text),
    async install() {
      const bin = join(folder, "node_modules", "wrangler", "bin");
      mkdirSync(bin, { recursive: true });
      writeFileSync(join(bin, "wrangler.js"), WRANGLER);
      writeFileSync(join(folder, "state.json"), JSON.stringify(state));
      return true;
    },
    async answers(url: string) {
      asked.push(url);
      return isAnswering;
    },
    isAsked: () => isAsked,
  };
  const read = (name: string) => readFileSync(join(folder, name), "utf8");
  return {
    folder,
    asked,
    said: () => said.join("\n"),
    run: (options: object = {}) => setup({ folder, ...options }, instead),
    read,
    calls: (): Call[] =>
      read("calls.ndjson")
        .trim()
        .split("\n")
        .map((line) => JSON.parse(line)),
  };
}

/** The commands without the settings' file, which every one of them names. */
function commands(calls: Call[]): string[] {
  return calls.map(({ args }) => {
    assert.deepEqual(args.slice(-2), ["--config", "wrangler.json"]);
    return args.slice(0, -2).join(" ");
  });
}
/** The settings, whose comments are whole lines. */
const settings = (text: string) => JSON.parse(text.replace(/^\s*\/\/.*$/gm, ""));

test("a relay is deployed, told its address and given its key", async (t) => {
  const relay = start(t);
  await relay.run({ apps: ["https://app.example.org", "http://localhost:5173"] });
  assert.deepEqual(commands(relay.calls()), [
    "whoami",
    "deployments list --name shop --json",
    "deploy --secrets-file secrets.json",
    "deploy --secrets-file secrets.json",
  ]);
  const origin = "https://shop.someone.workers.dev";
  assert.equal(relay.calls().at(-1)?.origin, origin);
  const { vars, ...rest } = settings(relay.read("wrangler.json"));
  assert.deepEqual(vars, {
    CAIRNDB_RELAY_ORIGIN: origin,
    CAIRNDB_RELAY_ADMISSION: "token",
    CAIRNDB_RELAY_DATABASES_PER_SUBJECT: "10",
    CAIRNDB_RELAY_ACCOUNT_BYTES: "100000000",
    CAIRNDB_RELAY_QUOTA_BYTES: "100000000",
    CAIRNDB_RELAY_ALLOWED_ORIGINS: "https://app.example.org,http://localhost:5173",
  });
  assert.equal(rest.name, "shop");
  assert.equal(rest.r2_buckets, undefined);
  assert.deepEqual(relay.asked, [`${origin}/v1/health`]);
  assert.match(relay.said(), /Your relay is online: https:\/\/shop\.someone\.workers\.dev/);
});

test("the key is new, never shown, and out of version control", async (t) => {
  const [one, two] = [start(t), start(t)];
  await Promise.all([one.run(), two.run()]);
  const key = (relay: typeof one) =>
    JSON.parse(relay.read("secrets.json")).CAIRNDB_RELAY_ADMISSION_KEYS as string;
  assert.match(key(one), /^[0-9a-f]{64}$/);
  assert.notEqual(key(one), key(two));
  assert.ok(!one.said().includes(key(one)));
  assert.ok(!one.read("calls.ndjson").includes(key(one)));
  assert.ok(!one.read("wrangler.json").includes(key(one)));
  assert.ok(one.read(".gitignore").split("\n").includes("secrets.json"));
});

test("the folder's project asks for this version of the relay", async (t) => {
  const relay = start(t);
  await relay.run({ isLocal: true });
  const own = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
  assert.ok(own.version);
  const { dependencies, scripts } = JSON.parse(relay.read("package.json"));
  assert.equal(dependencies[own.name], own.version);
  assert.match(dependencies.wrangler, /^\d+\.\d+\.\d+$/, "an exact version");
  assert.equal(
    scripts.deploy,
    "wrangler deploy --config wrangler.json --secrets-file secrets.json",
  );
  assert.ok(!existsSync(join(relay.folder, "node_modules")), "nothing is installed");
});

test("with a domain, one deploy is enough", async (t) => {
  const relay = start(t);
  await relay.run({ domain: "relay.example.org", account: "0123456789abcdef".repeat(2) });
  assert.deepEqual(commands(relay.calls()).slice(2), ["deploy --secrets-file secrets.json"]);
  const made = settings(relay.read("wrangler.json"));
  assert.deepEqual(made.routes, [{ pattern: "relay.example.org", custom_domain: true }]);
  assert.equal(made.workers_dev, false);
  assert.equal(made.account_id, "0123456789abcdef".repeat(2));
  assert.equal(made.vars.CAIRNDB_RELAY_ORIGIN, "https://relay.example.org");
});

test("with files, the bucket is made before the first deploy", async (t) => {
  const relay = start(t);
  await relay.run({ files: true });
  assert.equal(commands(relay.calls())[2], "r2 bucket create shop-files");
  assert.deepEqual(settings(relay.read("wrangler.json")).r2_buckets, [
    { binding: "CONTENT", bucket_name: "shop-files" },
  ]);
});

test("nothing is deployed when Cloudflare says no, or says nothing clear", async (t) => {
  const cases: [state: object, options: object, message: RegExp][] = [
    [{ list: "there" }, {}, /has a Worker named shop already/],
    [{ list: "Authentication error [code: 10000]" }, {}, /did not say whether.*code: 10000/s],
    [{ r2: "already exists [code: 10004]" }, { files: true }, /named shop-files already.*left/],
    [{ r2: "Please enable R2 [code: 10042]" }, { files: true }, /shop-files could not be made/],
    [{ isSignedOut: true, isLoginRefused: true }, {}, /not signed in/],
  ];
  for (const [state, options, message] of cases) {
    const relay = start(t, state);
    await assert.rejects(relay.run(options), (error) => {
      assert.ok(error instanceof SetupError);
      assert.match(error.message, message);
      assert.match(error.message, /Nothing was deployed\. Delete the folder/);
      return true;
    });
    assert.ok(!commands(relay.calls()).some((call) => call.startsWith("deploy ")));
  }
});

test("a person who is signed out is asked to sign in first", async (t) => {
  const relay = start(t, { isSignedOut: true });
  await relay.run();
  assert.deepEqual(commands(relay.calls()).slice(0, 2), ["whoami", "login"]);
});

test("once a deploy has started, the person is told to keep the key and how to go on", async (t) => {
  const cases: [relay: ReturnType<typeof start>, message: RegExp, deploys: number][] = [
    [start(t, { refusedDeploys: [1] }), /did not take the relay/, 1],
    [start(t, { refusedDeploys: [2] }), /did not take the relay/, 2],
    [start(t, { targets: [] }), /did not say the relay's address/, 1],
    [start(t, { worker: "other" }), /deployed other, not shop/, 1],
    [start(t, {}, { isAnswering: false }), /does not answer yet/, 2],
  ];
  for (const [relay, message, deploys] of cases) {
    await assert.rejects(relay.run(), (error) => {
      assert.ok(error instanceof SetupError);
      assert.match(error.message, message);
      assert.match(error.message, /Keep the folder .*npm run deploy.*address that it shows/);
      assert.doesNotMatch(error.message, /Delete/);
      return true;
    });
    const made = commands(relay.calls()).filter((call) => call.startsWith("deploy "));
    assert.equal(made.length, deploys);
  }
});

test("a host name is not taken where Cloudflare's tool would not ask", async (t) => {
  const relay = start(t, {}, { isAsked: false });
  await assert.rejects(relay.run({ domain: "www.example.org" }), /needs a terminal/);
  assert.ok(!existsSync(relay.folder));
  await relay.run({ domain: "relay.xn--p1ai", isLocal: true });
});

test("the steps by hand check the name and make the bucket", async (t) => {
  const relay = start(t);
  await relay.run({ isLocal: true, files: true });
  assert.match(
    relay.said(),
    /deployments list --name shop .*r2 bucket create shop-files.*npm run deploy/s,
  );
});

test("npm installs in the folder, and what a workspace takes away is noticed", async (t) => {
  // Without the network.
  for (const name of ["npm_config_offline", "npm_config_audit"]) {
    const before = process.env[name];
    process.env[name] = name === "npm_config_offline" ? "true" : "false";
    t.after(() => {
      if (before === undefined) delete process.env[name];
      else process.env[name] = before;
    });
  }
  const { folder } = start(t);
  const put = (at: string, name: string, more: object = {}) => {
    mkdirSync(at, { recursive: true });
    writeFileSync(join(at, "package.json"), JSON.stringify({ name, version: "1.0.0", ...more }));
  };
  const [tool, relay] = [join(folder, "..", "tool"), join(folder, "..", "relay")];
  put(join(tool, "bin"), "unused");
  put(tool, "wrangler");
  writeFileSync(join(tool, "bin", "wrangler.js"), "");
  put(join(relay, "worker"), "unused");
  put(relay, "@cairndb/relay-cloudflare");
  const dependencies = { wrangler: "file:../tool", "@cairndb/relay-cloudflare": "file:../relay" };
  put(folder, "shop", { dependencies });
  assert.equal(await tools.install(folder), true);

  rmSync(join(folder, "node_modules"), { recursive: true });
  put(join(folder, ".."), "monorepo", { private: true, workspaces: ["shop"] });
  assert.equal(await tools.install(folder), false);
});

test("the relay runs with the settings and the key that setup writes", async (t) => {
  const relay = start(t);
  await relay.run();
  const { vars } = settings(relay.read("wrangler.json"));
  const port = await new Promise<number>((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const { port } = server.address() as { port: number };
      server.close(() => resolve(port));
    });
  });
  const child = spawn(process.execPath, [fileURLToPath(new URL("host.js", import.meta.url))], {
    stdio: "ignore",
    env: {
      ...process.env,
      ...vars,
      ...JSON.parse(relay.read("secrets.json")),
      CAIRNDB_RELAY_LISTEN: `127.0.0.1:${port}`,
      CAIRNDB_RELAY_STORE: join(relay.folder, "store"),
    },
  });
  t.after(() => child.kill());
  assert.ok(await tools.answers(`http://127.0.0.1:${port}/v1/health`));
});

test("a folder with files is left as it is", async (t) => {
  const relay = start(t);
  mkdirSync(relay.folder);
  writeFileSync(join(relay.folder, "notes.txt"), "mine");
  await assert.rejects(relay.run(), /is there already/);
  assert.ok(!existsSync(join(relay.folder, "wrangler.json")));
  assert.equal(relay.read("notes.txt"), "mine");
});

test("options that Cloudflare or the relay would refuse are refused first", async (t) => {
  const cases: [options: object, message: RegExp][] = [
    [{ name: "Shop" }, /cannot be the Worker's name/],
    [{ name: "a".repeat(55) }, /at most 54/],
    [{ apps: ["https://app.example.org/"] }, /without a path/],
    [{ apps: ["app.example.org"] }, /without a path/],
    [{ domain: "https://relay.example.org" }, /give a host name/],
    [{ account: "mine" }, /32 digits/],
  ];
  for (const [options, message] of cases) {
    const relay = start(t);
    await assert.rejects(relay.run(options), message);
    assert.ok(!existsSync(relay.folder), basename(relay.folder));
  }
});
