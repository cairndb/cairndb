# bindings

The packages for other languages. Each is a thin layer that gives that language the API of the Rust core. Helpers for one framework, such as the React hooks, are built on these packages and live in [`integrations/`](../integrations/).

| Folder | Package |
|---|---|
| [`js/`](js/) | npm `cairndb`: the database for JavaScript and TypeScript, in browsers and Node |
| `swift/` | Swift package `CairnDB` (planned) |
| `kotlin/` | Maven `cairndb` (planned) |

Swift and Kotlin are planned for phase 5 ([roadmap](../ROADMAP.md)).
