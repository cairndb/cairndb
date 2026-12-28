# Roadmap

Each phase ends with something that works. Dates are added when a phase starts.

| Phase | Result | State |
|---|---|---|
| 0. Design | The records-and-queries foundation chosen; the data model, merge rules and query format written in [`spec/`](spec/) | done |
| 1. Local database | Rust core on SQLite: collections, schemas, data migrations, indexes, queries, live queries, transactions, export and import; the JavaScript package and React hooks; the documentation site | built, in the first alpha |
| 2. Sync and encryption | Sync between the devices of one person through a relay that sees only encrypted bytes and metadata, and sync status for the app; encryption on disk; attachments (files kept with records, synced and encrypted); recovery from the recovery words alone; token admission, limits per account on the relay, and a relay that keeps attachment files in object storage (all three built since the first alpha). Then: sync and attachments through the developer's own server or storage, with connectors that keep request costs low (S3-compatible first); the same relay on Cloudflare, without a server to look after; backup | the first part is built, in the first alpha; the rest is planned |
| 3. Direct sync | Devices sync directly when they can reach each other; the relay remains the fallback | — |
| 4. Collaboration | Shared spaces with their own keys; invites returned as data for the app to deliver; three roles (admin, writer, reader); removing a member; presence messages; collaborative text | — |
| 5. Mobile and release | Swift and Kotlin packages, React Native and Capacitor, full-text search, a data viewer, more examples, publishing | — |

**The first alpha, `0.1.0-alpha.1`, is published on npm.** It holds phase 1 and the first part of phase 2, for JavaScript and TypeScript; the [changelog](CHANGELOG.md) lists what is in it and its limits. The [documentation site](https://cairndb.github.io/cairndb/) is online. The encryption has not been reviewed by an outside security expert, and no review is planned for now ([Security](site/docs/security.md)).

1.0 follows once the API and wire format are stable.
