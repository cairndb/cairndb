---
title: Security
---

# Security

What the alpha protects, what it does not, and how to report a security problem.

## What the alpha protects

The alpha is a database on one device. It protects your data from mistakes, not from attackers:

- **Every write is checked** against the schema, so malformed data is refused before it is stored.
- **Changes are kept whole.** A transaction is stored completely or not at all, also when the app or the device stops in the middle.
- **A copied or restored database file is detected**, so it never reuses the numbers the original device gave its changes, which would make two devices' changes look the same.
- **Logs hold no record data** (no keys, no values) unless you turn it on. See [Events and logs](core/events-and-logs.md).

## What it does not protect yet

- **Data on disk is not encrypted unless you turn it on.** Anyone who can read the database file, or the browser profile, can read the records of a plain database. [Encryption at rest](encryption-at-rest.md) keeps the file unreadable without its secret; it has not been reviewed by an outside security expert.
- **Sync's encryption has not been reviewed** by an outside security expert. With [sync](sync.md), every change is encrypted on the device, with keys the relay never sees.
- **No access control.** Any code that runs in your app's process, or on your site's origin in a browser, can open the database.

The encryption, built and planned, is described in [ADR 0011](https://github.com/cairndb/cairndb/blob/main/decisions/0011-encryption.md) and a draft [threat model](https://github.com/cairndb/cairndb/blob/main/spec/threat-model.md): what it will protect, from whom, and what it will not. The parts not built yet are proposals and may change before they are. The encryption has not been reviewed by an outside security expert; its [specification](https://github.com/cairndb/cairndb/blob/main/spec/encryption.md) and [test vectors](https://github.com/cairndb/cairndb/tree/main/spec/vectors/encryption) are public, for anyone to check. See the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md).

## Report a vulnerability

Report security problems **privately**, through GitHub's "Report a vulnerability" button on the repository's Security tab. Do not open a public issue, discussion or pull request. Say what is affected, how to reproduce it, and what an attacker could do with it.

You will get an answer within 7 days. Once a fix is released, the report is published as a security advisory, with credit to you if you want it. The full policy, with what counts and which versions get fixes, is in [SECURITY.md](https://github.com/cairndb/cairndb/blob/main/SECURITY.md).
