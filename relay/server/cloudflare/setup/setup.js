/** The steps of `setup`. What they need of the computer and of Cloudflare is in `tools.js`. */
import { NO_ORIGIN, originLine, projectFiles, SETTINGS } from "./project.js";

/** What went wrong, in words for the person who ran the command. */
export class SetupError extends Error {}

/** As Cloudflare names Workers, and short enough for a part of a host name. */
const NAME = /^[a-z0-9]([a-z0-9-]{0,52}[a-z0-9])?$/;
const HOST = /^([a-z0-9]([a-z0-9-]*[a-z0-9])?\.)+[a-z]([a-z0-9-]*[a-z0-9])$/;

function checked({
  folder = "cairndb-relay",
  apps = [],
  files,
  domain,
  account,
  isLocal,
  ...rest
}) {
  const name = rest.name ?? folder.split(/[\\/]/).filter(Boolean).at(-1) ?? "";
  if (!NAME.test(name)) {
    throw new SetupError(
      `"${name}" cannot be the Worker's name: use small letters, digits and "-", at most 54. Give one with --name.`,
    );
  }
  for (const app of apps) {
    if (!URL.canParse(app) || new URL(app).origin !== app) {
      throw new SetupError(
        `--app ${app}: give the address as the browser shows it, without a path, such as https://app.example.org`,
      );
    }
  }
  if (domain !== undefined && !HOST.test(domain)) {
    throw new SetupError(`--domain ${domain}: give a host name, such as relay.example.org`);
  }
  if (account !== undefined && !/^[0-9a-f]{32}$/.test(account)) {
    throw new SetupError("--account: the account's id is 32 digits and letters from a to f");
  }
  return {
    folder,
    name,
    apps,
    bucket: files ? `${name}-files` : undefined,
    domain,
    account,
    isLocal,
  };
}

/** Only a deploy shows an address on workers.dev, and the relay needs it to answer. */
const ADDRESS_LATER = `If CAIRNDB_RELAY_ORIGIN in ${SETTINGS} is empty, put the address that it shows there, and run it again.`;

export async function setup(options, tools) {
  const { say } = tools;
  const chosen = checked(options);
  const { folder, name, bucket, domain, isLocal } = chosen;
  if (tools.hasFiles(folder)) {
    throw new SetupError(
      `The folder ${folder} is there already, and is left as it is. To go on with a relay in it, run "npm run deploy" there. Else name another folder.`,
    );
  }
  if (domain && !isLocal && !tools.isAsked()) {
    throw new SetupError(
      "--domain needs a terminal, without a pipe: Cloudflare's tool asks there before it takes a host name that is in use, and takes it without a question elsewhere.",
    );
  }
  tools.write(folder, projectFiles({ ...chosen, key: tools.newKey() }));
  say(`Made the folder ${folder} with the relay's settings and a new admission key.`);
  if (isLocal) {
    say(byHand(chosen));
    return;
  }
  const progress = { isDeployed: false };
  try {
    say("Installing the relay and Cloudflare's tool...");
    if (!(await tools.install(folder))) {
      throw new SetupError(
        "The installation failed: see above. In a workspace of another npm project, choose a folder outside of it.",
      );
    }
    await online({ folder, name, bucket, domain, progress }, tools);
  } catch (error) {
    if (error instanceof SetupError) {
      error.message += progress.isDeployed
        ? `\nKeep the folder ${folder}: it has the only copy of the relay's key. To go on, run "npm run deploy" there. ${ADDRESS_LATER}`
        : `\nNothing was deployed. Delete the folder ${folder} before you run setup with it again.`;
    }
    throw error;
  }
}

/** The steps that are left when `setup` only makes the folder. */
function byHand({ name, bucket, domain }) {
  const steps = [
    "npm install",
    `npx wrangler deployments list --name ${name}   (an error must say that this Worker does not exist: a deploy replaces it)`,
    ...(bucket ? [`npx wrangler r2 bucket create ${bucket}`] : []),
    `npm run deploy${domain ? "" : `. ${ADDRESS_LATER}`}`,
  ];
  return `Next, in the folder:\n${steps.map((step, i) => `  ${i + 1}. ${step}`).join("\n")}`;
}

async function online({ folder, name, bucket, domain, progress }, tools) {
  const { say } = tools;
  const wrangler = (args, more) => tools.wrangler(folder, [...args, "--config", SETTINGS], more);
  const who = await wrangler(["whoami"]);
  if (/not authenticated|not logged in/i.test(who.text)) {
    say("Sign in to Cloudflare in the browser window that opens now.");
    if (!(await wrangler(["login"], { isShown: true })).isWell) {
      throw new SetupError("You are not signed in to Cloudflare.");
    }
  }

  // A deploy would replace a Worker of the same name without a question.
  const there = await wrangler(["deployments", "list", "--name", name, "--json"]);
  if (there.isWell) {
    throw new SetupError(
      `Your Cloudflare account has a Worker named ${name} already, and it is left as it is. Choose another name with --name.`,
    );
  }
  if (!/\b10007\b|does not exist/i.test(there.text)) {
    throw new SetupError(
      `Cloudflare did not say whether a Worker named ${name} is there. If you have more than one account, choose one with --account. It said:\n${there.text.trim()}`,
    );
  }

  if (bucket) await makeBucket(bucket, wrangler);

  const deploy = async () => {
    // Even a deploy that fails may have put something online.
    progress.isDeployed = true;
    const done = await wrangler(["deploy", "--secrets-file", "secrets.json"], { isShown: true });
    if (!done.isWell) throw new SetupError("Cloudflare did not take the relay: see above.");
    if (done.worker !== name) {
      throw new SetupError(
        `Cloudflare's tool deployed ${done.worker}, not ${name}: look at it now.`,
      );
    }
    return done.targets;
  };
  let origin = domain && `https://${domain}`;
  if (!origin) {
    // Only Cloudflare knows the address, and the relay must be told it: so it is deployed twice.
    // Without an address it answers nothing but errors.
    say("Deploying, to learn the relay's address...");
    const target = (await deploy()).find((at) => /^(https:\/\/)?[^/]+\.workers\.dev$/.test(at));
    if (!target) throw new SetupError("Cloudflare did not say the relay's address.");
    origin = target.startsWith("https://") ? target : `https://${target}`;
    tools.edit(folder, SETTINGS, NO_ORIGIN, originLine(origin));
  }
  say("Deploying the relay with its address...");
  await deploy();

  say("Waiting for the relay to answer...");
  if (!(await tools.answers(`${origin}/v1/health`))) {
    throw new SetupError(
      `The relay is deployed at ${origin} but does not answer yet. A new address can take some minutes: open ${origin}/v1/health. If it goes on, run "npm run logs" in the folder and open it again.`,
    );
  }
  say(`
Your relay is online: ${origin}

In your app:     sync({ relay: "${origin}", admissionToken })
On your server:  make the admission tokens with the key in ${folder}/secrets.json
                 https://cairndb.github.io/cairndb/relay/access#admission-by-token

Keep a copy of secrets.json, and keep it out of version control: Cloudflare does not show the key again.`);
}

async function makeBucket(bucket, wrangler) {
  const made = await wrangler(["r2", "bucket", "create", bucket]);
  if (made.isWell) return;
  if (/already exists|\b10004\b/i.test(made.text)) {
    throw new SetupError(
      `Your Cloudflare account has an R2 bucket named ${bucket} already, and it is left as it is. Choose another name with --name. If an earlier setup made it and it is empty, you can delete it: npx wrangler r2 bucket delete ${bucket}`,
    );
  }
  throw new SetupError(
    `The R2 bucket ${bucket} could not be made. If R2 is not turned on, do that in Cloudflare's dashboard first, or leave out --files: attachments then stay in the relay's own store. Cloudflare said:\n${made.text.trim()}`,
  );
}
