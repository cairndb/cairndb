---
title: Sync two devices
description: A step-by-step first sync, with a relay on your own computer and two databases that pair and merge.
---

# Sync two devices

By the end of this page, two databases on your computer sync through a relay that you started yourself. One plays a laptop and one a phone. It takes about ten minutes, most of it building the relay.

You need Node 22.18 or later, Docker (or Rust), and the `cairndb` package ([install it](../getting-started/quickstart.md#1-install)).

## 1. Start a relay

A **relay** is the small server that carries changes between devices. It has no published image yet, so build it from a copy of the [repository](https://github.com/cairndb/cairndb), in its root folder:

<tabs>
<tab label="Docker">

```sh
docker build -f relay/server/program/Dockerfile -t cairndb-relay .
docker run --rm -p 127.0.0.1:8080:8080 -e CAIRNDB_RELAY_ORIGIN=http://127.0.0.1:8080 -e CAIRNDB_RELAY_ADMISSION=open cairndb-relay
```

</tab>
<tab label="Rust">

```sh
cargo build --locked --release -p cairndb-relay-server
CAIRNDB_RELAY_ORIGIN=http://127.0.0.1:8080 CAIRNDB_RELAY_ADMISSION=open target/release/cairndb-relay
```

This is for a Unix shell. In PowerShell, set the two variables first, with `$env:CAIRNDB_RELAY_ORIGIN = "http://127.0.0.1:8080"` and `$env:CAIRNDB_RELAY_ADMISSION = "open"`, then run `target/release/cairndb-relay`.

</tab>
</tabs>

Leave it running. `open` lets anyone who reaches the relay create a database on it. That is fine here, because only your own computer reaches it. A relay on the internet needs [more care](../relay.md).

To check it, open `http://127.0.0.1:8080/v1/health` in a browser: it says `ok`.

## 2. Open a database on each device

Make a file `first-sync.ts`:

```ts file=../examples/sync-notes/src/first-sync.ts region=open
```

Two options are new here:

- `sync` says which relay to use.
- `encryption` keeps the database file encrypted. A database that syncs needs it, or `encryption: false` to say that you want a plain file.

## 3. Start syncing on the laptop

```ts file=../examples/sync-notes/src/first-sync.ts region=create
```

`create` puts the laptop's database on the relay, encrypted. It gives back the **recovery words**, 24 words for the person to write down. [Devices](devices.md#recovery-words) explains what they can do, and what they cannot do yet.

## 4. Pair the phone

The phone joins by **pairing**: it reads a code that the laptop makes, and a person checks that both screens show the same digits. First say what happens when the digits arrive:

```ts file=../examples/sync-notes/src/first-sync.ts region=confirm
```

Then make the code and type it in:

```ts file=../examples/sync-notes/src/first-sync.ts region=pair
```

The comparison is what keeps a dishonest relay out, so a real app must wait for a person. This program confirms by itself only because both devices are yours, on one computer.

## 5. Write on both

```ts file=../examples/sync-notes/src/first-sync.ts region=watch
```

```ts file=../examples/sync-notes/src/first-sync.ts region=sell
```

Finally, wait until both sales have arrived everywhere, and close:

```ts file=../examples/sync-notes/src/first-sync.ts region=end
```

## 6. Run it

```sh
node first-sync.ts
```

The order of the lines can differ, but it ends like this:

```text
laptop shows 866979
phone shows 866979
phone: Green tea, 12 in stock
laptop: Green tea, 11 in stock
phone: Green tea, 11 in stock
phone: Green tea, 10 in stock
laptop: Green tea, 10 in stock
```

Both devices sold one, and both sales count. No server decided that: each device merged the changes itself.

Node also prints a warning, `CAIRNDB_UNSEALED_DEVICE_KEYS`. It says that anyone who can read the device folder can use this device's keys. For a real app, [give `deviceKeysKey`](devices.md#protect-a-devices-keys).

To run it again from the start, delete the files and folders whose names begin with `laptop` and `phone`.

## Next steps

- [Sync](../sync.md): the options to choose, the status to show, and the limits.
- [Devices](devices.md): pair with a QR code, name devices, remove one.
- [Run a relay](../relay.md): on the internet, behind HTTPS.
