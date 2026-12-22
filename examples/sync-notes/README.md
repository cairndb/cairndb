# sync-notes

Notes on two devices, a laptop and a phone, that sync through the relay program. It shows the few calls an app makes to turn sync on and add a device: see [Sync](../../site/docs/sync.md).

- `src/two-devices.ts`: the laptop starts syncing (`db.sync.create()`) and makes a typed pairing code; the phone types it in (`pairWithCode`); both show the same comparison code and the person confirms on both (`confirmPairing`). Then a note written on each device reaches the other. Both devices run in one process here, each with its own database file and device folder.
- `src/first-sync.ts`: the program of the documentation's step-by-step guide, [Sync two devices](../../site/docs/sync/first-sync.md).
- `pnpm run start <relay origin>` runs it against a relay you run, such as `http://127.0.0.1:8080`.
- `pnpm run test:node` type-checks it, starts the workspace's relay program on localhost (`cargo build -p cairndb-relay-server` builds it), runs the example, checks that both devices end with both notes, and runs `src/first-sync.ts` too.

`scripts/check.sh` runs the test after building the packages.
