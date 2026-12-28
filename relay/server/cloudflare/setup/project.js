/** The files of a relay's folder: a small npm project that `wrangler` deploys. */
import { readFileSync } from "node:fs";

const { version } = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
/** The Cloudflare tool that this version was tried with: it runs beside the person's sign-in. */
const WRANGLER = "4.172.1";
/** The runtime's behaviour that the relay was tested with: `test/host.js` has the same. */
const COMPATIBILITY_DATE = "2026-08-01";

/**
 * The settings' file. `wrangler` also takes comments in this one, and looks for it in every folder
 * above before it looks for `wrangler.jsonc`: another project's would win over that name.
 */
export const SETTINGS = "wrangler.json";
/** What puts the settings and the keys online, also after a setup that stopped half-way. */
const DEPLOY = `wrangler deploy --config ${SETTINGS} --secrets-file secrets.json`;

/** The line of the settings that waits for the relay's address. */
export const NO_ORIGIN = '"CAIRNDB_RELAY_ORIGIN": ""';
export const originLine = (origin) => `"CAIRNDB_RELAY_ORIGIN": ${JSON.stringify(origin)}`;

/** The files by name, with a secret of its own for `key`. */
export function projectFiles({ name, apps, bucket, domain, account, key }) {
  const text = JSON.stringify;
  const settings = [
    "{",
    "  // The relay's settings. After a change: npm run deploy",
    `  "name": ${text(name)},`,
    ...(account ? [`  "account_id": ${text(account)},`] : []),
    '  "main": "node_modules/@cairndb/relay-cloudflare/worker/index.js",',
    `  "compatibility_date": ${text(COMPATIBILITY_DATE)},`,
    ...(domain
      ? [
          `  "routes": [{ "pattern": ${text(domain)}, "custom_domain": true }],`,
          '  "workers_dev": false,',
        ]
      : ['  "workers_dev": true,']),
    // Each preview would be a relay with an address that is not its own.
    '  "preview_urls": false,',
    "  // The relay and its data. Never change these two: a new name is a new, empty relay.",
    '  "durable_objects": { "bindings": [{ "name": "RELAY", "class_name": "Relay" }] },',
    '  "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Relay"] }],',
    ...(bucket
      ? [
          "  // Attachment files. Once some are there, the relay needs this bucket.",
          `  "r2_buckets": [{ "binding": "CONTENT", "bucket_name": ${text(bucket)} }],`,
        ]
      : []),
    '  "vars": {',
    "    // The address that devices use. Devices of one relay must all use the same.",
    `    ${domain ? originLine(`https://${domain}`) : NO_ORIGIN},`,
    "    // Who may create a database: a device with a token from your app's server.",
    '    "CAIRNDB_RELAY_ADMISSION": "token",',
    "    // The databases that one account of your app may have.",
    '    "CAIRNDB_RELAY_DATABASES_PER_SUBJECT": "10",',
    "    // The bytes that one account, and one database, may store. The relay has 10 GB for everyone,",
    "    // or 1 GB on Cloudflare's free plan.",
    '    "CAIRNDB_RELAY_ACCOUNT_BYTES": "100000000",',
    '    "CAIRNDB_RELAY_QUOTA_BYTES": "100000000",',
    "    // The web apps that may sync, separated by commas.",
    `    "CAIRNDB_RELAY_ALLOWED_ORIGINS": ${text(apps.join(","))}`,
    "  }",
    "}",
    "",
  ];
  const project = {
    name,
    private: true,
    scripts: { deploy: DEPLOY, logs: `wrangler tail --config ${SETTINGS}` },
    dependencies: { "@cairndb/relay-cloudflare": version, wrangler: WRANGLER },
  };
  return {
    "package.json": `${JSON.stringify(project, null, 2)}\n`,
    [SETTINGS]: settings.join("\n"),
    ".gitignore": "node_modules/\n.wrangler/\nsecrets.json\n",
    "secrets.json": `${JSON.stringify({ CAIRNDB_RELAY_ADMISSION_KEYS: key }, null, 2)}\n`,
  };
}
