# cairndb-relay-server (Rust crate, program `cairndb-relay`)

The relay as a program: the relay's logic ([`cairndb-relay`](../README.md)) served over HTTP and WebSocket ([`spec/sync.md`](../../../spec/sync.md) section 4.1), with its store in one SQLite file.

**Not yet fit to face the internet directly:** until its hardening lands, run it behind a reverse proxy on a private network, never with its port open to the public.

- **What it serves:** `GET /v1/sync` (WebSocket), the blob requests `PUT`, `HEAD`, `GET` and `DELETE /v1/blobs/{syncId}/{address}`, and `GET /v1/health` (`ok` while the relay's thread answers). `POST /v1/sync` (plain HTTPS requests, 4.3) answers 501 for now.
- **TLS** is ended in front of the relay, by a reverse proxy or the host's load balancer, which forwards plain HTTP and WebSocket to it. The relay itself serves plain HTTP only: keep its port off the public network. When the proxy sets the client's address in a header, name it in `CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER`, or every client counts as the proxy in the rate limits. Its last value counts, the one the proxy nearest the relay added: behind two proxies, the nearer one must set the header itself.
- **Store:** one SQLite file, written ahead and synced at each commit; the write-ahead log is cut back to 64 MiB after each checkpoint. One relay process owns it: a second one started on the same file fails at once. Each request is one transaction.
- **How it runs:** one thread owns the relay and its store and takes requests one at a time; the network runs on an async runtime. If that thread panics, the process aborts, so a supervisor can start it again; if accepting a connection fails, it logs the error and tries again 100 ms later. It ticks the relay when the relay asks, and at least once a minute.
- **Limits of its own**, fixed because they protect memory and connections, not features: a client must send a request's headers within 10 seconds; an upload that sends nothing for 30 seconds ends, and a client that does not read for 30 seconds is dropped; at most 32 requests of one WebSocket wait for their replies (section 14), past which the relay reads no more from it until it answers one; a blob request's token is checked before its body is read. Uploads are stored 4 MiB at a time; a download answers at most 4 MiB, with `Content-Range`, and the client asks again for the rest.

## Configuration

Environment variables. The origin and admission are required.

| Variable | What | Default |
|---|---|---|
| `CAIRNDB_RELAY_ORIGIN` | The relay's public origin, as devices configure it, for example `https://relay.example.org` | required |
| `CAIRNDB_RELAY_LISTEN` | Address and port to listen on | `127.0.0.1:8080` |
| `CAIRNDB_RELAY_STORE` | The store's file, relative to the working folder unless absolute | `cairndb-relay.sqlite3` |
| `CAIRNDB_RELAY_ADMISSION` | `open` (anyone may create a database) or `closed` (no new databases) | required |
| `CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER` | The header a proxy in front sets to the client's address (its last value counts) | none |
| `CAIRNDB_RELAY_QUOTA_BYTES` | Bytes one database may use | 1 GiB |
| `CAIRNDB_RELAY_MAX_BLOB_BYTES` | The largest blob | 1 GiB |
| `CAIRNDB_RELAY_RACE_WINDOW_MS` | The race window of section 6.7, at most an hour | 600000 |
| `CAIRNDB_RELAY_ENTRIES_PER_DEVICE_PER_DAY`, `CAIRNDB_RELAY_ENTRIES_PER_DATABASE` | Device list entry limits | 100, 10000 |
| `CAIRNDB_RELAY_LOGINS_PER_MINUTE`, `CAIRNDB_RELAY_MAILBOX_REQUESTS_PER_MINUTE` | Per client address | 10, 60 |
| `CAIRNDB_RELAY_BATCHES_PER_SECOND`, `CAIRNDB_RELAY_BATCH_BURST` | Per device | 50, 500 |
| `CAIRNDB_RELAY_DEVICE_LIST_CACHE_BYTES` | Device list entries kept in memory, at least 1 MiB | 64 MiB |

The limits of section 14 may be lowered, never raised, and those that would stop the relay may not be 0: such a value stops the program at start. The largest blob may be at most 2^63 - 1 bytes. A file that is not a relay store, or a store of a newer format, is refused.

- **Not yet:** admission by a token the operator checks (section 10.3: only `open` and `closed` for now, so there is no limit of databases per admission value); the app's access hook (an app token read from requests); allowed origins for browsers (CORS); the snapshot grace period and the deletion of old batches, replaced snapshots and partial uploads; plain HTTPS requests (4.3); a limit on connections; `goodbye` when the relay stops; a Docker image and an operator guide on the site.

- **Depends on:** `cairndb-relay`, `cairndb-sync`, `cairndb-crypto` (the operating system's random bytes), `rusqlite`, `tokio`, `axum` with `hyper` and `tungstenite`, `http-body-util`, `base64`, `sha2`. It is the relay's program layer ([ARCHITECTURE.md](../../../ARCHITECTURE.md)): nothing depends on it.
- **Test:** `cargo test -p cairndb-relay-server`: the store, the configuration and the request parsing; and `tests/end_to_end.rs`, which runs the program on localhost with two devices syncing real databases through it, across a restart of the relay on the same store, and sends it hostile HTTP input.
