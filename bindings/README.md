# bindings

The packages for other languages, and the helpers for frameworks built on them. A language package is a thin layer that gives that language the API of the Rust core; a framework package, such as the React hooks, is built on a language package and adds that framework's way of working.

| Folder | Package |
|---|---|
| [`js/`](js/) | npm `cairndb`: the database for JavaScript and TypeScript, in browsers and Node |
| [`react/`](react/) | npm `@cairndb/react`: React hooks over `cairndb` |
| `swift/` | Swift package `CairnDB` (planned) |
| `kotlin/` | Maven `cairndb` (planned) |

Swift and Kotlin are planned for phase 5 ([roadmap](../ROADMAP.md)).
