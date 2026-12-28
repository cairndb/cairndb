---
title: Run a relay on Cloudflare
description: Put your own relay on Cloudflare with one command, without a server to look after.
---

# Run a relay on Cloudflare

The [relay](../relay.md) can run on Cloudflare as a Cloudflare **Worker**: a program that Cloudflare starts when a request comes. You rent no server, and Cloudflare holds the certificate and restarts the relay when needed. For devices it is the same relay, with the same encryption, so Cloudflare sees only [what a relay sees](../relay.md#what-the-relay-sees).

:::note[From 0.1.0-alpha.2]

The package `@cairndb/relay-cloudflare` comes with that version. If npm does not find it, the version is not on npm yet: see [Releases](../releases.md).

:::

## Set it up

You need Node.js 22.18 or later, a [Cloudflare account](https://dash.cloudflare.com/sign-up), and a server for your app that can [make admission tokens](access.md#admission-by-token).

```sh
npx @cairndb/relay-cloudflare@alpha setup shop-relay --app https://app.example.org --app http://localhost:5173
```

`shop-relay` names the folder and the Worker. Each `--app` names a web app that may sync: give the address you develop at too. The command:

1. makes the folder, with the relay's settings and a new admission key;
2. asks you to sign in to Cloudflare, if you are not signed in on this computer;
3. deploys the relay and says its address, such as `https://shop-relay.<your subdomain>.workers.dev`.

On a new account, Cloudflare first asks you to choose your subdomain of `workers.dev`. Say yes, and choose a name that you can keep: it is a part of the relay's address.

The command stops when the folder has files or your account has a Worker of that name, and changes neither.

**If it stops half-way,** it says what to do. Once it has started to deploy, keep the folder, since it has the only copy of the relay's key, and run `npm run deploy` there to go on. If `CAIRNDB_RELAY_ORIGIN` in `wrangler.json` is empty, put the address that the deploy shows there, and run it again.

Then connect your app:

- **In the app,** give `sync` the address and your function that gets a token: `sync({ relay: "https://…", admissionToken })`.
- **On your server,** make the tokens with the key in `shop-relay/secrets.json`: see [Admission by token](access.md#3-make-tokens-on-your-server).

:::warning[Keep the key secret, and keep a copy]

Whoever has the key can create databases on your relay. `secrets.json` is listed in the folder's `.gitignore`. Cloudflare does not show the key again, and each deploy needs the file.

:::

### Options

| Name | Type | Default | What it does |
|---|---|---|---|
| `--name` | text | the folder's name | The Worker's name, and the first part of its address |
| `--app` | web address | none | A web app that may sync, exactly as the browser shows its address. Repeat it for more. Apps that are not web pages need none |
| `--domain` | host name | an address on `workers.dev` | A host name of your own, such as `relay.example.org`. Its domain must be on the same Cloudflare account. **Use a name that nothing else uses:** Cloudflare's tool asks before it takes one from a site of yours, and its suggested answer is yes |
| `--files` | flag | off | Keeps attachment files in an R2 bucket: see [below](#keep-attachment-files-in-r2) |
| `--account` | account id | the only account | The Cloudflare account, if you have more than one |
| `--no-deploy` | flag | off | Only makes the folder, and says what to run next. One of the steps checks that your account has no Worker of that name: a deploy would replace it |

**Choose the address before you have users.** Devices are set up with it, and a relay answers at one address only.

## Change a setting

The settings are under `"vars"` in `wrangler.json`, with the names of the [relay's options](options.md). The keys are in `secrets.json`. After a change in either, run this in the folder:

```sh
npm run deploy
```

- **To let another web app in,** add its address to `CAIRNDB_RELAY_ALLOWED_ORIGINS`: see [Let web apps in](../relay.md#let-web-apps-in).
- **One account of your app** may have 10 databases and store 100 MB, and one database may store 100 MB. Setup chooses these limits, because everyone shares the relay's space. Past them, the relay answers `quotaExceeded`. Change `CAIRNDB_RELAY_DATABASES_PER_SUBJECT`, `CAIRNDB_RELAY_ACCOUNT_BYTES` and `CAIRNDB_RELAY_QUOTA_BYTES` to suit your app.
- **To give accounts [limits of their own](accounts.md),** add the account key to `secrets.json` as `CAIRNDB_RELAY_ACCOUNT_KEYS`.
- **To [change the admission key](access.md#change-the-key),** put both keys in `secrets.json`, separated by a comma, while tokens of the old one are in use.

**Three options stop the relay here:** `CAIRNDB_RELAY_ADMISSION_KEYS_FILE`, `CAIRNDB_RELAY_ACCOUNT_KEYS_FILE` and `CAIRNDB_RELAY_DATABASES_PER_ADDRESS`. Other pages name them for the relay's program.

If the relay answers every request with status 500, a setting is wrong or missing. Run `npm run logs`, open `https://<your relay>/v1/health`, and read the reason.

### Let no new database in

1. In `wrangler.json`, set `CAIRNDB_RELAY_ADMISSION` to `closed`, and take out `CAIRNDB_RELAY_DATABASES_PER_SUBJECT`, `CAIRNDB_RELAY_ACCOUNT_BYTES` and, if you set it, `CAIRNDB_RELAY_ADMISSION_TOKEN_MINUTES`.
2. Move the keys from `secrets.json` to a safe place, and leave `{}` in it.
3. Run `npm run deploy`, then `npx wrangler secret delete CAIRNDB_RELAY_ADMISSION_KEYS`. If you set an account key, delete `CAIRNDB_RELAY_ACCOUNT_KEYS` in the same way.

Between the two commands of step 3 the relay answers with errors, because it refuses settings that are only for `token`. Devices connect again by themselves.

Afterwards, accounts have no limit of their own, only each database has: lower `CAIRNDB_RELAY_QUOTA_BYTES` if the relay's space could run out. Your server can no longer manage accounts either, for example delete one.

## Upgrade

In the folder:

```sh
npm install @cairndb/relay-cloudflare@alpha
npm run deploy
```

Devices lose their connection for a moment and connect again by themselves. An older version may refuse a store that a newer one has written.

## Keep attachment files in R2

Without `--files`, attachments are kept in the relay's own store and use up its space. With it, they move to a bucket in **R2**, Cloudflare's storage for files. Turn R2 on in Cloudflare's dashboard first. That goes through a checkout, although a part is free, and Cloudflare may ask for a payment card.

For a relay that is set up already, make a bucket with `npx wrangler r2 bucket create shop-relay-files`, add this before `"vars"` in `wrangler.json`, and run `npm run deploy`. When the first command offers to add the bucket for you, answer no: the binding must be named `CONTENT`.

```json
"r2_buckets": [{ "binding": "CONTENT", "bucket_name": "shop-relay-files" }],
```

**You cannot turn it off again.** Once files have moved, the relay needs its bucket. This has been tested in Cloudflare's runtime on a computer, **not yet with R2 itself**.

## What it costs

Cloudflare has a free plan and a paid one. These numbers decide which one you need (as of December 2026; see Cloudflare's [prices](https://developers.cloudflare.com/durable-objects/platform/pricing/) and [limits](https://developers.cloudflare.com/durable-objects/platform/limits/)):

| | Free plan | Paid plan |
|---|---|---|
| Price | none | from $5 a month for the account |
| Space for one relay | 1 GB at most | 10 GB at most |
| Space for the account | 5 GB at most | 5 GB included, then $0.20 a month for each GB |
| Requests | 100,000 a day | 1 million a month included, then charged |
| Rows written to the store | 100,000 a day | 50 million a month included, then charged |
| Rows read from the store | 5 million a day | 25 billion a month included, then charged |
| Time awake | 13,000 GB-seconds a day | 400,000 GB-seconds a month included, then charged |
| Files in R2 | 10 GB included, then charged | the same |

These are for the whole account: other programs on it that use Durable Objects, the kind of storage the relay uses, take from the same amounts.

- **Past one of the daily limits of the free plan,** Cloudflare refuses requests until midnight UTC. Devices go on working offline, and sync when the relay answers again.
- **When the space is used up,** the relay cannot store new changes. Count the accounts you expect against the 100 MB that each may store.
- **Anyone who knows the address can use up requests.** It is in every web app that syncs. The relay refuses strangers, but Cloudflare counts their requests, so someone could stop a relay on the free plan until midnight, or raise the bill of a paid one.
- **An alert only tells you.** On the paid plan, set a budget alert in Cloudflare's dashboard. Cloudflare also has a spending limit for Durable Objects, which stops the relay when it is reached.
- **We have not measured** how many people a plan serves. Watch the numbers in the dashboard.

## Limits

- **There is no backup yet.** Each device keeps its own full copy of the records, but not of every attachment. If you need backups of the relay, [run the program](../relay.md) instead.
- **Deleting the Worker deletes its data.** So does giving it a new name: the new Worker starts empty. In `wrangler.json`, leave `name`, `durable_objects` and `migrations` as they are.
- **One Worker is one relay,** in one place in the world, with at most 4,000 connections by default. For more, set up another relay with its own databases.
- **Admission is `token` or [`closed`](#let-no-new-database-in).** `open` works only on your own computer.
- **Your app's own sign-in** ([`appToken`](access.md#add-your-own-sign-in)) is not checked.
- Some options of the program do nothing here, such as those about proxies and memory. The [Worker's README](https://github.com/cairndb/cairndb/blob/main/relay/server/cloudflare/README.md#what-differs-from-the-program) lists every difference.

## Learn more

- [Who may use your relay](access.md)
- [Run a relay](../relay.md) on a server of your own, and [Relay options](options.md)
- [Security](../security.md)
- [Glossary](../getting-started/glossary.md)
