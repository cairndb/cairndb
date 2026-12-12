# Roadmap

Each phase ends with something that works. Dates are added when a phase starts.

| Phase | Result | State |
|---|---|---|
| 0. Design | The records-and-queries foundation chosen; the data model, merge rules and query format written in [`spec/`](spec/) | done |
| 1. Local database | Rust core on SQLite: collections, schemas, data migrations, indexes, queries, live queries, transactions, export and import; the JavaScript package and React hooks; the documentation site. **First alpha.** | built; alpha not yet published, documentation site not yet online |
| 2. Sync and encryption | Sync through a relay that sees only encrypted bytes, or through the developer's own server or storage; sync status for the app; encryption on disk; backup; storage connectors that keep request costs low (S3-compatible first); attachments (files kept with records: stored, synced and encrypted, in pluggable stores) | design started |
| 3. Direct sync | Devices sync directly when they can reach each other; the relay remains the fallback | — |
| 4. Collaboration | Shared spaces with their own keys; invites returned as data for the app to deliver; three roles (admin, writer, reader); removing a member; presence messages; collaborative text | — |
| 5. Mobile and release | Swift and Kotlin packages, React Native and Capacitor, full-text search, a data viewer, more examples, publishing | — |

1.0 follows once the API and wire format are stable.
