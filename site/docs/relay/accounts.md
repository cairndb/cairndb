---
title: Limit what an account stores
description: Set how much each of your users may store on your relay, read what they use, and delete their data.
---

# Limit what an account stores

Your app's server can tell the relay how much one **account** (one of your users) may store. It can also read what the account uses, and delete its data. Use it to sell storage, or to keep one user from taking too much of your disk.

One limit covers all the databases of an account together. Your server decides who gets how much, for example after a payment. The relay only keeps to the number.

It needs [admission by token](access.md#admission-by-token): the account is the **subject** your server puts in its tokens. A database created without a subject has no account, and only the limit of a database holds for it.

:::note[Not released yet]

Account limits come with the release after 0.1.0-alpha.1.

:::

## Turn it on

1. Make an **account key**: 32 random bytes, written as 64 hexadecimal digits. Do not use the admission key again.

   ```sh
   openssl rand -hex 32
   ```

2. Put it in a file that `CAIRNDB_RELAY_ACCOUNT_KEYS_FILE` names, as you did with [the admission key](access.md#2-give-it-to-the-relay). Give the key to your app's server too.
3. Set `CAIRNDB_RELAY_ACCOUNT_BYTES` to what an account may use until your server says otherwise. With `0`, only accounts your server gave a limit can store anything. Without it, they have no limit.
4. **Raise `CAIRNDB_RELAY_QUOTA_BYTES`** to at least the largest limit you will sell. Each database also has a limit of its own, 1 GiB by default, and the lower of the two holds. One file may have at most `CAIRNDB_RELAY_MAX_BLOB_BYTES`, also 1 GiB by default.
5. Set `CAIRNDB_RELAY_DATABASES_PER_SUBJECT`, for example to 10. The limit in bytes does not count [lists of devices](../sync/devices.md), so without this one a user could still fill your disk with empty databases.
6. Start the relay with the new settings: with Compose, `docker compose up -d`.

**On a relay already in use,** the default of step 3 also holds for accounts that have data. With `0` they could add nothing from that moment. So start with the key alone, set each account's limit, and only then set the default.

**Keep the key on your server.** Whoever holds it can delete every account's data on the relay. Never put it in an app or a web page. The relay refuses these requests from web pages, even with the right key. If your server connects to the relay directly, see [which addresses are safe](operate.md#use-another-proxy).

## Set, read and delete

In Node.js, on your server:

```ts file=samples/run/relay-accounts.ts region=calls
```

Each of these lines is for a different moment:

```ts file=samples/run/relay-accounts.ts region=use
```

- **Set the limit at any time**, also before the account has a database. The relay keeps it across restarts.
- **Keep the limit in your own database too.** If you restore a [backup of the relay](operate.md#back-up-the-store), you must set the limits again.
- **Set the limit again when you are not sure it arrived**: the same request twice does no harm.
- **`usedBytes`** counts what [the limit of a database](operate.md#quotas) counts: changes, keys, reports, snapshots and files, as stored on the relay. It is not the size of the data on a device.

## When the limit is reached

An account at or over its limit can **download everything and add nothing**. Nothing is deleted, however low you set the limit. So a limit of `0` means "read only".

People can go on writing on their devices. Their changes wait there.

**Deleting records or files does not make room.** A deletion is a change too, so at the limit it waits like the others, and the relay keeps a removed file for [30 days](operate.md#what-the-relay-deletes) by default. To let someone go on, raise the limit, at least for a while. It is better to tell people before they reach it: compare `usedBytes` with `limitBytes`.

A stolen or lost device can still be removed: the keys for that may use 1 MiB beyond the limit. If the stolen device used that up too, set a higher limit. The person cannot start over with a new database while the account is full.

### In your app

- **For changes,** the [status](../sync/options.md#status) shows the error `quotaExceeded`. It is the same error as for a full database. `retryAt` says when sync tries again.
- **For a file,** the status shows the notice [`attachmentNotUploaded`](../attachments/sync.md) with the reason `quotaExceeded`.

After you raise the limit, the waiting changes go by themselves. Sync tries again after a minute (`retryLater`), then after twice as long each time, up to an hour. So it can take up to an hour while the app is open and online. To send them at once, call `db.sync.syncNow()` on each device, for example when your app learns that the person paid. Files are tried again every minute by default.

Changes from the person's other devices still arrive while these wait.

## When someone stops paying

Set the limit to `0`. Their data stays, and all their devices can still fetch it. You decide how long to keep it.

## Delete an account

1. Stop making [admission tokens](access.md#3-make-tokens-on-your-server) for the account, and wait until the last one has expired. A valid token could create a database again.
2. Call `deleteAccount`.

This takes all the account's databases from the relay, and its limit. It cannot be undone. **A backup made before still holds the account**: if you restore one, delete the account again.

**Devices keep their data.** They stop syncing, and the status shows `unknownDatabase`. The person can go on using the app on each device. To sync again later, they [start over](../sync/devices.md#start-over) with a new database. Someone who has only the recovery words left, and no device, cannot get the data back.

The relay frees the space over the next seconds or minutes. The store's file does not shrink: SQLite uses the space again. If the relay keeps files in [object storage](object-storage.md), it answers your server before they are deleted there. While that storage is down, or if the relay's key may not delete, they stay there, and the relay keeps trying.

## The requests

For a server in another language. Each request needs the header `Authorization: Bearer <account key>`. `{account}` is the subject, percent-encoded.

| Request | Body | Answer |
|---|---|---|
| `GET /v1/accounts/{account}` | none | `200` with `usedBytes`, `limitBytes` and `databases`. `limitBytes` is `null` for no limit |
| `PUT /v1/accounts/{account}` | `{"limitBytes": 5368709120}`: a whole number, 0 or more. `{"limitBytes": null}` puts the account back on the relay's default | `200`, as for `GET` |
| `DELETE /v1/accounts/{account}` | none | `204` |

An account the relay has never seen is not an error: it uses 0 bytes.

| Refused with | Why |
|---|---|
| `400` | The account is over 64 bytes, or the body is not exactly as above |
| `401` | The key is missing or wrong |
| `403` | The request has an `Origin` header: it comes from a web page |
| `404` | The relay has no account key, or the path names no account: it is empty, or a `/` in it is not percent-encoded |
| `429` | Too many requests without the right key from one address. Requests with it are not limited |
| `500` | The relay's store failed. Try again |

Go by the status. Only `400`, `401` and `500` have a JSON body, such as `{"error": "malformed"}`.

## Change the key

Give the relay both keys, one per line, and restart it. Move your server to the new key. Then remove the old one and restart the relay again.

## Limits

- **The relay sends no message when an account is nearly full.** Read `usedBytes` when you need it.
- **There is no list of accounts.** The relay keeps only a SHA-256 of each subject, so your server must know its own accounts.
- **Traffic and the number of devices are not limited** per account.

## Learn more

- [Who may use your relay](access.md): admission by token
- [Relay options](options.md#accounts)
- [The protocol, section 10.4](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#104-accounts): the exact rules
- [Glossary](../getting-started/glossary.md)
