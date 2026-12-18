# cairndb-relay-server (Rust crate, program `cairndb-relay`)

The relay as a program: the relay's logic ([`cairndb-relay`](../README.md)) served over HTTP and WebSocket ([`spec/sync.md`](../../../spec/sync.md) section 4.1), with its store in one SQLite file.

**Not yet fit to face the internet directly:** it does not yet delete old batches, replaced snapshots or uploads left unfinished, so its store only grows. Until that lands, run it behind a reverse proxy on a private network, never with its port open to the public.

- **What it serves:** `GET /v1/sync` (WebSocket), the blob requests `PUT`, `HEAD`, `GET` and `DELETE /v1/blobs/{syncId}/{address}`, and `GET /v1/health` (`ok` while the relay's thread answers). `POST /v1/sync` (plain HTTPS requests, 4.3) answers 501 for now.
- **TLS** is ended in front of the relay, by a reverse proxy or the host's load balancer, which forwards plain HTTP and WebSocket to it. The relay itself serves plain HTTP only: keep its port off the public network. When the proxy sets the client's address in a header, name it in `CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER`, or every client counts as the proxy in the limits per address. The header is read only on connections from `CAIRNDB_RELAY_TRUSTED_PROXIES` (this host by default); any other connection counts by its own address, so a client that reaches the relay directly cannot choose one. Its last value counts, the one the proxy nearest the relay added, with or without a port; a request from a trusted proxy without the header (its own health check) counts as the proxy: behind two proxies, the nearer one must set the header itself. The program warns at start when these look wrong, and once if a connection that is not trusted sends the header.
- **Store:** one SQLite file, written ahead and synced at each commit; the write-ahead log is cut back to 64 MiB after each checkpoint. One relay process owns it: a second one started on the same file fails at once. Each request is one transaction.
- **How it runs:** one thread owns the relay and its store and takes requests one at a time; the network runs on an async runtime. If that thread panics, the process aborts, so a supervisor can start it again; if accepting a connection fails, it logs the error and tries again 100 ms later. It ticks the relay when the relay asks, and at least once a minute.
- **Limits of its own**, which protect memory and connections, not features. Four may be set (below): the connections open at once overall and per client address, the blob transfers in flight per client address, and the memory for bytes in flight (upload parts and WebSocket messages until the relay has handled them, download answers and WebSocket replies over 4 KiB until they are written; past it, requests wait, and a large reply with no memory left is answered `rateLimited`). An upload part takes its 4 MiB when its first bytes arrive, a download its 4 MiB once its token is checked; a WebSocket message is counted once its share is free. What the relay makes from a small request, a large reply, is thus inside the memory limit. Outside it, each WebSocket holds at most the bytes its client itself sends, up to about 12 MiB (6 MiB being read and one read message waiting for its share; before a login a message over 256 KiB is refused once read), and its small replies, up to 128 KiB (32 of 4 KiB). The rest are fixed:
  - connections per client address (32 by default), an IPv6 address counting by its /64 (through a proxy, WebSockets); the program warns once when an address reaches it;
  - 20 requests a second per client address on average, bursts of 200 (WebSocket messages count in the relay's own limits instead); past it, 429 `rateLimited` with the wait;
  - a client must send a request's headers within 10 seconds, and writing an answer to it may take at most a minute;
  - an upload that sends nothing for 30 seconds ends; each 4 MiB part takes its memory at once when its first bytes arrive, and has 10 seconds plus one for each 16 KiB; when that time is up, the upload sends nothing for 30 seconds, or the connection breaks, the bytes that came are stored and the relay stops reading (202, or a closed connection while the client is still sending), and the client asks `HEAD` and goes on from them (section 4.1); a client that does not read a WebSocket message for 30 seconds is dropped;
  - a WebSocket reads 16 KiB at a time; at most 32 of its requests wait for their replies (section 14): a request is read only once a place is free, and its place is given back once its reply is written;
  - a WebSocket with no login is closed a minute after it opened or had its last mailbox request answered, not refused for its rate (section 12.2); before a login, its messages may be at most 256 KiB (a `createDatabase` holds an entry of up to 64 KiB and its grants);
  - a blob request's token is checked before its body is read or memory is taken for it;
  - each session token has at most 2 blob uploads or downloads in flight (and each client address the number set below, an IPv6 address counting by its /56); past it, 429 `rateLimited` with a wait of a second;
  - while more than 8 MiB of replies to a WebSocket wait to be written, it reads no more requests.

  Uploads are stored 4 MiB at a time, and each blob's hash is carried from part to part; a download answers at most 4 MiB, with `Content-Range`, and the client asks again for the rest.

## Configuration

Environment variables. The origin and admission are required.

| Variable | What | Default |
|---|---|---|
| `CAIRNDB_RELAY_ORIGIN` | The relay's public origin, as devices configure it, for example `https://relay.example.org` | required |
| `CAIRNDB_RELAY_LISTEN` | Address and port to listen on | `127.0.0.1:8080` |
| `CAIRNDB_RELAY_STORE` | The store's file, relative to the working folder unless absolute | `cairndb-relay.sqlite3` |
| `CAIRNDB_RELAY_ADMISSION` | `open` (anyone may create a database) or `closed` (no new databases) | required |
| `CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER` | The header a proxy in front sets to the client's address (its last value counts) | none |
| `CAIRNDB_RELAY_TRUSTED_PROXIES` | The proxies whose header is read: addresses or networks, such as `10.0.0.0/8, fd00::1`, separated by commas | `127.0.0.0/8, ::1` |
| `CAIRNDB_RELAY_MAX_CONNECTIONS` | Connections open at once; keep it well under the process's limit of open files | 10000 |
| `CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS` | Connections one client address may hold open (through a proxy, WebSockets); raise it for many clients behind one address | 32 |
| `CAIRNDB_RELAY_TRANSFERS_PER_ADDRESS` | Blob uploads and downloads one client address may have in flight, an IPv6 address counting by its /56; each may hold 4 MiB of the memory below | 8 |
| `CAIRNDB_RELAY_BUFFER_BYTES` | Memory for bytes in flight, at least 20 MiB | 256 MiB |
| `CAIRNDB_RELAY_QUOTA_BYTES` | Bytes one database may use | 1 GiB |
| `CAIRNDB_RELAY_MAX_BLOB_BYTES` | The largest blob | 1 GiB |
| `CAIRNDB_RELAY_RACE_WINDOW_MS` | The race window of section 6.7, at most an hour | 600000 |
| `CAIRNDB_RELAY_ENTRIES_PER_DEVICE_PER_DAY`, `CAIRNDB_RELAY_ENTRIES_PER_DATABASE` | Device list entry limits | 100, 10000 |
| `CAIRNDB_RELAY_LOGINS_PER_MINUTE`, `CAIRNDB_RELAY_MAILBOX_REQUESTS_PER_MINUTE` | Per client address | 10, 60 |
| `CAIRNDB_RELAY_BATCHES_PER_SECOND`, `CAIRNDB_RELAY_BATCH_BURST` | Per device | 50, 500 |
| `CAIRNDB_RELAY_DEVICE_LIST_CACHE_BYTES` | Device list entries kept in memory, at least 1 MiB | 64 MiB |

The limits of section 14 may be lowered, never raised, and those that would stop the relay may not be 0: such a value stops the program at start. The largest blob may be at most 2^63 - 1 bytes. A file that is not a relay store, or a store of another format (an older development format 1 as well as a newer one), is refused.

- **Not yet:** admission by a token the operator checks (section 10.3: only `open` and `closed` for now, so there is no limit of databases per admission value); the app's access hook (an app token read from requests); allowed origins for browsers (CORS); the snapshot grace period and the deletion of old batches, replaced snapshots and partial uploads; plain HTTPS requests (4.3); `goodbye` when the relay stops; a Docker image and an operator guide on the site.

- **Depends on:** `cairndb-relay`, `cairndb-sync`, `cairndb-crypto` (the operating system's random bytes), `rusqlite`, `tokio`, `axum` with `hyper` and `tungstenite`, `http-body-util`, `base64`, `sha2`. It is the relay's program layer ([ARCHITECTURE.md](../../../ARCHITECTURE.md)): nothing depends on it.
- **Test:** `cargo test -p cairndb-relay-server`: the store, the configuration, the request parsing, the limits per address, the cutting and counting of upload parts and the write deadline; and, each running the program on localhost, `tests/sync.rs` (two devices syncing real databases through it, across a restart of the relay on the same store), `tests/blobs.rs` (blob transfers), `tests/hostile_http.rs` (hostile HTTP input) and `tests/limits.rs` (connections, requests per address with and without a trusted proxy, and requests waiting on a WebSocket), sharing `tests/common`.
