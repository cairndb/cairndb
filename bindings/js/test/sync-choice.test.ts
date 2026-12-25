/**
 * What the sync driver keeps of the app's choices, and what it does when a broken host cannot be
 * made again, or a host cannot start when the database opens, against a stand-in host: `stop`, `start` and `setAppToken` hold when the host is
 * made again and in the next driver, and a host that cannot be made again is tried again later.
 */
import assert from "node:assert/strict";
import { mock, test } from "node:test";
import type { EngineEvent, SyncChoice, SyncWire } from "../src/protocol.ts";
import { SyncDriver, type WasmSync } from "../src/sync-driver.ts";

const NO_DISK = { code: "storage", message: "the disk is full" };
const WRONG_OPTION = { code: "invalidValue", message: "`batchWindow` is not a number" };

/** A database that synced before, over a stand-in host that breaks when `syncNow` is called. */
class Synced {
  /** Whether the database synced before. */
  synced = true;
  running = false;
  broken = false;
  /** Whether sync is on in the host. */
  on = false;
  /** How often the host was made, and whether making it fails, and with what. */
  made = 0;
  fails: boolean | object;
  /** Whether starting it fails, which breaks it. */
  startFails: boolean;
  /** The app token each new connection was opened with. */
  readonly tokens: (string | undefined)[] = [];
  readonly events: EngineEvent[] = [];
  /** The app's last choices, as the driver gave them. */
  choice: SyncChoice | undefined;
  readonly driver: SyncDriver;

  constructor(
    wire: Partial<SyncWire> = {},
    choice?: SyncChoice,
    { fails = false, startFails = false }: { fails?: boolean | object; startFails?: boolean } = {},
  ) {
    this.choice = choice;
    this.fails = fails;
    this.startFails = startFails;
    let transport: { connect(): void } | undefined;
    const world = this;
    const sync = {
      get running() {
        return world.running;
      },
      get broken() {
        return world.broken;
      },
      keysReady: true,
      resume(_db: unknown, config: { transport: typeof transport }) {
        world.made++;
        if (world.fails) throw world.fails === true ? NO_DISK : world.fails;
        transport = config.transport;
        world.running = world.synced;
        return world.synced;
      },
      create: () => "words",
      dropHost() {
        world.running = false;
        world.broken = false;
        world.on = false;
      },
      start() {
        if (!world.running) throw { code: "invalidValue", message: "the database does not sync" };
        if (world.startFails) {
          world.broken = true;
          throw NO_DISK;
        }
        if (!world.on) transport?.connect();
        world.on = true;
      },
      stop() {
        world.on = false;
      },
      syncNow() {
        world.broken = true;
        throw NO_DISK;
      },
      leave() {},
      status: () => ({ state: world.on ? "upToDate" : "off", pendingUp: 3, error: null }),
      wakesAt: () => undefined,
      sessionToken: () => undefined,
      flush() {},
      takeUpdates: () => [],
      free() {},
    } as unknown as WasmSync;
    this.driver = new SyncDriver(
      sync,
      { relay: "https://relay.example.org", build: { glue: "", wasm: "" }, ...wire },
      {
        database: () => ({}),
        run: (step) => step(),
        broadcast: (event) => this.events.push(event),
        openSocket: (_url, token) => {
          this.tokens.push(token);
          return {} as WebSocket;
        },
        choice,
        chosen: (made) => {
          this.choice = made;
        },
      },
    );
    this.driver.open();
  }

  /** The host breaks and is made again. */
  break(): void {
    assert.throws(() => this.driver.handle("syncNow", []), NO_DISK);
  }

  status() {
    return this.driver.handle("status", []) as {
      state: string;
      pendingUp: number;
      error: { name: string; retryAt: number } | null;
    };
  }
}

test("sync the app stopped stays off when its host is made again", () => {
  const db = new Synced();
  assert.equal(db.on, true);
  db.driver.handle("stop", []);
  db.break();
  assert.deepEqual([db.made, db.on], [2, false]);
});

test("sync the app started stays on when its host is made again, whatever `start` said", () => {
  for (const call of ["start", "create"] as const) {
    const db = new Synced({ start: false });
    assert.equal(db.on, false);
    db.driver.handle(call, []);
    db.break();
    assert.deepEqual([db.made, db.on], [2, true], call);
  }
});

test("the next leader goes on with the last choices of the app, not with its own options", async () => {
  const first = new Synced({ appToken: "first" });
  first.driver.handle("setAppToken", ["fresh"]);
  first.driver.handle("stop", []);
  const second = new Synced({ appToken: "of the second tab" }, first.choice);
  assert.equal(second.on, false);
  second.driver.handle("start", []);
  await Promise.resolve();
  assert.deepEqual(second.tokens, ["fresh"]);
  // Signed out: no token is a choice too.
  second.driver.handle("setAppToken", [undefined]);
  const third = new Synced({ start: false, appToken: "of the third tab" }, second.choice);
  await Promise.resolve();
  assert.equal(third.on, true);
  assert.deepEqual(third.tokens, [undefined]);
});

test("a choice that arrives late counts if it is newer", () => {
  const first = new Synced();
  first.driver.handle("stop", []);
  const second = new Synced();
  assert.equal(second.on, true);
  second.driver.adopt(first.choice as SyncChoice);
  assert.equal(second.on, false);
  second.driver.handle("start", []);
  second.driver.adopt(first.choice as SyncChoice);
  assert.equal(second.on, true);
});

test("a host that cannot be made again shows in the status and is tried again, later each time", () => {
  mock.timers.enable({ apis: ["setTimeout", "Date"], now: 1_000_000 });
  try {
    const db = new Synced();
    db.fails = true;
    db.break();
    const statuses = () => db.events.filter((event) => event.type === "syncStatus");
    for (const [tries, wait] of [1_000, 2_000, 4_000].entries()) {
      const { state, pendingUp, error } = db.status();
      assert.deepEqual({ state, pendingUp }, { state: "waiting", pendingUp: 3 });
      assert.deepEqual(error, { name: "storage", relayCode: null, retryAt: Date.now() + wait });
      assert.deepEqual(
        { ...statuses().at(-1), type: undefined },
        { ...db.status(), type: undefined },
      );
      assert.equal(db.made, 2 + tries);
      mock.timers.tick(wait - 1);
      assert.equal(db.made, 2 + tries);
      mock.timers.tick(1);
    }
    db.fails = false;
    mock.timers.tick(8_000);
    assert.deepEqual([db.on, db.status().state, db.status().error], [true, "upToDate", null]);
    assert.equal((statuses().at(-1) as { state?: string }).state, "upToDate");
    mock.timers.tick(1_000_000);
    assert.equal(db.made, 6);
    // The wait starts from the shortest again. Never longer than a minute.
    db.fails = true;
    db.break();
    assert.equal(db.status().error?.retryAt, Date.now() + 1_000);
    for (let second = 0; second < 600; second++) mock.timers.tick(1_000);
    assert.equal(db.made, 7 + 6 + 8);
    db.driver.close();
    mock.timers.tick(10 * 60_000);
    assert.equal(db.made, 7 + 6 + 8);
  } finally {
    mock.timers.reset();
  }
});

test("a host made again that cannot start is tried again too", () => {
  mock.timers.enable({ apis: ["setTimeout", "Date"], now: 1_000_000 });
  try {
    const db = new Synced();
    db.startFails = true;
    db.break();
    assert.equal(db.status().state, "waiting");
    db.startFails = false;
    mock.timers.tick(1_000);
    assert.equal(db.on, true);
  } finally {
    mock.timers.reset();
  }
});

test("a call of the app makes the host again at once, or fails with the reason", () => {
  mock.timers.enable({ apis: ["setTimeout", "Date"], now: 1_000_000 });
  try {
    const db = new Synced();
    db.fails = true;
    db.break();
    assert.throws(() => db.driver.handle("leave", [false]), NO_DISK);
    // Stopping needs no host, and holds once there is one.
    db.driver.handle("stop", []);
    assert.equal(db.status().state, "off");
    db.fails = false;
    db.driver.handle("leave", [false]);
    assert.deepEqual([db.running, db.on, db.status().error], [true, false, null]);
    const made = db.made;
    mock.timers.tick(1_000_000);
    assert.equal(db.made, made);
  } finally {
    mock.timers.reset();
  }
});

for (const at of ["fails", "startFails"] as const) {
  const step = at === "fails" ? "made" : "started";

  test(`a host that cannot be ${step} as the database opens is tried again`, () => {
    mock.timers.enable({ apis: ["setTimeout", "Date"], now: 1_000_000 });
    try {
      const db = new Synced({ appToken: "old" }, undefined, { [at]: true });
      const { state, error } = db.status();
      assert.equal(state, "waiting");
      assert.deepEqual(error, { name: "storage", relayCode: null, retryAt: 1_001_000 });
      db.driver.handle("setAppToken", ["fresh"]);
      assert.deepEqual(db.choice?.appToken, { token: "fresh" });
      db[at] = false;
      mock.timers.tick(1_000);
      assert.deepEqual([db.on, db.status().state, db.status().error], [true, "upToDate", null]);
    } finally {
      mock.timers.reset();
    }
  });

  test(`sync stops while its host cannot be ${step} as the database opens`, () => {
    mock.timers.enable({ apis: ["setTimeout", "Date"], now: 1_000_000 });
    try {
      const db = new Synced({}, undefined, { [at]: true });
      db.driver.handle("stop", []);
      assert.equal(db.status().state, "off");
      assert.equal(db.choice?.start, false);
      db[at] = false;
      mock.timers.tick(1_000);
      assert.deepEqual([db.running, db.on, db.status().error], [true, false, null]);
    } finally {
      mock.timers.reset();
    }
  });
}

test("an error that trying again cannot cure stays, and `stop` still works", () => {
  mock.timers.enable({ apis: ["setTimeout", "Date"], now: 1_000_000 });
  try {
    const db = new Synced({}, undefined, { fails: WRONG_OPTION });
    assert.throws(() => db.status(), WRONG_OPTION);
    db.driver.handle("stop", []);
    assert.equal(db.choice?.start, false);
    mock.timers.tick(1_000_000);
    assert.equal(db.made, 1);
    assert.throws(() => db.driver.handle("start", []), WRONG_OPTION);
  } finally {
    mock.timers.reset();
  }
});

test("a database that never synced shows `off` once that can be read", () => {
  mock.timers.enable({ apis: ["setTimeout", "Date"], now: 1_000_000 });
  try {
    const db = new Synced({}, undefined, { fails: true });
    db.synced = false;
    db.fails = false;
    mock.timers.tick(1_000);
    const last = db.events.at(-1) as { state?: string; error?: unknown };
    assert.deepEqual([db.running, last.state, last.error], [false, "off", null]);
  } finally {
    mock.timers.reset();
  }
});
