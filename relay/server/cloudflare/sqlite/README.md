# cairndb-durable-sqlite

What the relay's store uses of `rusqlite`, over the SQL API of a Cloudflare Durable Object. It lets the relay keep its data on Cloudflare with the same store as in a file.

- **Depends on:** `wasm-bindgen` and `js-sys`.
- **Test:** the tests of the Worker run it in Cloudflare's own runtime: `node ../scripts/test.ts`.

It is a part of [the relay on Cloudflare](../README.md), not a library to use by itself.
