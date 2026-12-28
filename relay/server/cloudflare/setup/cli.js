#!/usr/bin/env node
/** The command of the package: `npx @cairndb/relay-cloudflare setup`. */
import { parseArgs } from "node:util";
import { SetupError, setup } from "./setup.js";
import { tools } from "./tools.js";

const HELP = `Puts a CairnDB relay of your own on Cloudflare.

  npx @cairndb/relay-cloudflare setup [folder] [options]

It makes the folder (cairndb-relay by default) with the relay's settings and a new admission key,
asks you to sign in to Cloudflare if you are not, deploys the relay and says its address.

  --name <name>       The Worker's name, and the first part of its address. The folder's name by default
  --app <origin>      A web app that may sync through the relay, such as https://app.example.org.
                      Repeat it for more
  --files             Keep attachment files in an R2 bucket. Cloudflare may ask for a payment card
  --domain <host>     A host name of a domain that is on your Cloudflare account, in place of the
                      address on workers.dev
  --account <id>      The Cloudflare account, if you have more than one
  --no-deploy         Only make the folder
`;

try {
  const { values, positionals } = parseArgs({
    allowPositionals: true,
    options: {
      name: { type: "string" },
      app: { type: "string", multiple: true },
      files: { type: "boolean" },
      domain: { type: "string" },
      account: { type: "string" },
      "no-deploy": { type: "boolean" },
      help: { type: "boolean", short: "h" },
    },
  });
  const [command, folder, ...more] = positionals;
  if (values.help || command !== "setup" || more.length > 0) {
    console.log(HELP);
    process.exitCode = values.help ? 0 : 1;
  } else {
    await setup({ ...values, folder, apps: values.app, isLocal: values["no-deploy"] }, tools);
  }
} catch (error) {
  // What the person can act on, without a stack.
  const isExpected = error instanceof SetupError || error?.code?.startsWith?.("ERR_PARSE_ARGS");
  console.error(isExpected ? `\n${error.message}` : error);
  process.exitCode = 1;
}
