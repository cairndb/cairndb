---
title: Who may use your relay
description: Admission by token, and a check of your app's own sign-in.
---

# Who may use your relay

A relay asks two questions. **Who may create a database on it?** That is its **admission**. **Who may connect at all?** By default, any device that belongs to a database there; you can add your app's own sign-in.

## Admission

`CAIRNDB_RELAY_ADMISSION` is one of:

- **`closed`**: no new database. Those already there keep working.
- **`open`**: any device that reaches the relay can create one, up to 10 a day from one address (`CAIRNDB_RELAY_DATABASES_PER_ADDRESS`; an IPv6 address counts by its /64 network). The relay counts this in memory, so a restart forgets it, and someone with many addresses gets past it.
- **`token`**: a device needs a token that your app's server made for that one database.

## Admission by token

Your app's server decides who may create a database, and the relay checks its decision. They share a secret key.

1. A signed-in person turns sync on, and CairnDB chooses a random **sync id** for the new database.
2. Your app sends that id to your server, which checks the person and returns a token for it.
3. CairnDB gives the token to the relay, which checks it and creates the database.

Only the first device needs a token. Devices that [pair](../sync/devices.md#add-a-device) or [recover](../sync/devices.md#recover-with-the-words) need none.

### 1. Make a key

32 random bytes, written as 64 hexadecimal digits:

```sh
openssl rand -hex 32
```

### 2. Give it to the relay

Set `CAIRNDB_RELAY_ADMISSION=token`, and put the key in a file, one key per line, that `CAIRNDB_RELAY_ADMISSION_KEYS_FILE` names. With Docker, mount it read-only, and let the image's user (65532) read it:

```sh
-v /etc/cairndb/admission-keys:/run/admission-keys:ro -e CAIRNDB_RELAY_ADMISSION_KEYS_FILE=/run/admission-keys
```

Also set `CAIRNDB_RELAY_DATABASES_PER_SUBJECT`, for example to 10: the number of databases one account may have. **Without it there is no limit**, and one signed-in account could fill your relay with empty databases. To limit the space an account may use as well, see [Limit what an account stores](accounts.md).

With the Compose file of [Run a relay](../relay.md), set these variables there, and add the key file under `volumes`.

On Linux, make the file readable by the relay's user only (`chmod 600`), or the relay warns at start.

The key can also be given in `CAIRNDB_RELAY_ADMISSION_KEYS`, but prefer the file. A variable shows in `docker inspect`, and the system shows a process's first environment to its own user and to root (on Linux, in `/proc/<pid>/environ`), although the relay removes the key from it once read. The relay never prints a key.

### 3. Make tokens on your server

Your app sends your server the sync id of the database it is about to create: 16 random bytes, as 32 hexadecimal digits ([step 4](#4-get-the-token-in-your-app)). Check that the person is signed in. Your server makes a token for it: the sync id, when the token expires, and your own id for the account (the **subject**), sealed with an HMAC (a keyed SHA-256 hash). In Node.js:

```ts file=samples/run/admission-token.ts region=token
```

Read the key from its hexadecimal form, and keep the token short-lived:

```ts file=samples/run/admission-token.ts region=use
```

- **Take the account's id from your own session,** never from the request. Take only the sync id from the request, and accept only 32 hexadecimal digits.
- **Limit how often one account may ask for a token.**
- **Answer with the token's bytes** as the body (`application/octet-stream`), not as JSON or text.
- **Treat a token like a session token.** Send it only over HTTPS and never log it. Anyone who holds a valid one can create that one database first, and the device must then start again with a new sync id. It gives no access to any other database.
- **Use an opaque id as the subject**, never an email address or a name: the relay keeps a SHA-256 of it. `CAIRNDB_RELAY_DATABASES_PER_SUBJECT` limits how many databases one subject may have; past it, the relay answers `quotaExceeded`. A token with an empty subject is not counted.

### 4. Get the token in your app

:::note

`admissionToken` comes with the release after 0.1.0-alpha.1. That version ignores it, and the relay answers `admissionRefused`.

:::

Give `sync` the option `admissionToken`, a function that asks your server:

```ts file=samples/types/sync.ts region=admission
```

On the first device, turn sync on with [`db.sync.create()`](../sync.md). CairnDB calls your function with the sync id, 32 hexadecimal digits, each time it is about to create the database on the relay. That can be later than `create`, for example when the device was offline. So give the option every time you open the database. The token is not kept on disk.

- **If your function fails, or takes more than 30 seconds,** sync tries again after a minute (`retryLater`). The status shows the error `admissionUnavailable`, and your function's own error goes to `onListenerError`. People can go on writing meanwhile.
- **If the relay refuses the token,** sync stops, and the status shows `admissionRefused` or `quotaExceeded`. Call `db.sync.syncNow()` to try again with a new token. `quotaExceeded` means that the account has as many databases as `CAIRNDB_RELAY_DATABASES_PER_SUBJECT` allows, or that its [space](accounts.md) is used up. First raise the one that applies.
- **In a browser,** each tab that has the database open may ask your server. Only one token is used.

### When the relay refuses a token

The relay answers `admissionRefused` to a missing or malformed token, one made with another key or for another database, one that has expired by the relay's clock, and one that expires more than an hour ahead (`CAIRNDB_RELAY_ADMISSION_TOKEN_MINUTES`). Keep the two clocks close, and make a new token when a device is refused. A token sent again finds its database already there (`databaseExists`).

The exact layout is in [the protocol, section 10.3](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#103-other-requests), with test values for code in another language.

### Change the key

1. Give the relay both keys (one per line in the file, or separated by commas in the variable) and restart it.
2. Move your server to the new key.
3. Wait until the tokens made with the old key have expired.
4. Remove the old key from the relay and restart it.

All of a relay's keys belong to one app's server: a subject counts the same whichever key made its tokens.

## Add your own sign-in

A relay can also check your app's own sign-in on every connection. This needs a Rust program that embeds the relay: see the [relay program's README](https://github.com/cairndb/cairndb/blob/main/relay/server/program/README.md). In the app, give the token as `appToken`:

```ts file=samples/types/sync.ts region=sign-in
```

CairnDB sends it in the header `cairndb-app-token` with each new connection and each download or upload, and never reads it. Call `setAppToken` when your sign-in refreshes the token. It holds [in every tab](../sync/options.md#sync-in-several-tabs); a connection that is already open goes on.

**In browsers, also set a cookie.** A browser cannot add a header to a WebSocket connection, so for one without the header the relay reads the cookie `cairndb-app-token` instead. Have your sign-in set it for the relay's address, with `SameSite=None; Secure` when the relay is on another site.

A relay that refuses the token shows as a connection that fails, in the [status](../sync/options.md#status)'s `state` and `error`.

## Learn more

- [Limit what an account stores](accounts.md)
- [Run a relay](../relay.md) and its [options](options.md#who-may-create-a-database)
- [Glossary](../getting-started/glossary.md)
