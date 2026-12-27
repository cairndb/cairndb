/**
 * `cairndb/sync`: the `sync` function, whose result `createDatabase` takes as `sync`. Its
 * import loads the build of CairnDB that syncs (the encryption build); apps that do not import
 * it never download it.
 */

import { InvalidValueError } from "./errors.ts";
import { address } from "./open.ts";
import { ADMISSION_TOKEN, type AdmissionTokenSource, SYNC, type Sync } from "./sync-data.ts";

export type {
  RemovedBy,
  SetAsideDevice,
  StartOverChoice,
  StartOverOptions,
  StartOverReport,
} from "./start-over.ts";
export type {
  CreateSyncOptions,
  DatabaseSync,
  FoundDatabase,
  PairingCode,
  PairingEvent,
  PendingChange,
  RecoveryEvent,
  SyncDevice,
  SyncNotice,
  SyncState,
  SyncStatus,
} from "./sync.ts";

/** The build that syncs, next to this module. */
const BUILD = {
  glue: new URL("./wasm/encryption/cairndb_wasm.js", import.meta.url).href,
  wasm: new URL("./wasm/encryption/cairndb_wasm_bg.wasm", import.meta.url).href,
};

export type { AdmissionTokenSource, Sync } from "./sync-data.ts";

/**
 * The sync options (`spec/sync.md` section 16). Each has a default; an option outside its
 * values makes `db.sync.create`, `pairWithCode` and every sync call of a database that synced
 * before fail with `invalidValue`, naming it.
 */
export interface SyncTuning {
  /** When exchanges run: on the relay's pushes (`live`, default), on a timer, or when asked. */
  when?: "live" | "interval" | "manual";
  /** Milliseconds between exchanges in `interval` mode. Default 30,000; at least 1,000. */
  interval?: number;
  /**
   * Milliseconds writes gather after a send, to go together. The first write after a pause goes
   * at once. Default 2,000; 0 makes none wait.
   */
  batchWindow?: number;
  /**
   * The same after 5 sends in a row, so that long editing uses less data. Default 10,000; one
   * below `batchWindow` counts as that.
   */
  steadyBatchWindow?: number;
  /** Bytes of writes per batch, from 64 KiB to 4 MiB. Default 1 MiB. */
  maxBatchBytes?: number;
  /** Bytes of fetched batches held while waiting for others. Default 64 MiB; at least 8 MiB. */
  catchUpMemory?: number;
  /**
   * Milliseconds between reports of which changes this device holds. Default 3,600,000; at least
   * 10,000. A report that other devices wait for goes after 60,000.
   */
  reportInterval?: number;
  /** Milliseconds a fetched batch waits before it is fetched again. Default 600,000. */
  waitingBatchAge?: number;
  /**
   * Stable transactions before a device makes a snapshot, once they take as much room as the
   * last one. Default 10,000.
   */
  snapshotTransactions?: number;
  /** Sealed bytes before a device makes a snapshot. Default 64 MiB. */
  snapshotBytes?: number;
  /**
   * The largest snapshot a joining device opens, and that this device makes. Default 1 GiB, also
   * the most; at least 1 MiB.
   */
  maxSnapshotBytes?: number;
  /** Milliseconds without sending before a ping, from 5,000 to 60,000. Default 25,000. */
  keepAlive?: number;
  /**
   * Milliseconds without a message before the connection is dead. Default 60,000. Up to 384,000
   * for a large message that did not come in time before, on a slow connection.
   */
  deadAfter?: number;
  /**
   * Milliseconds a request waits for its reply once those before it are answered, longer for a
   * large message as for `deadAfter`; and a connection to open, which gets at least 30,000.
   * Default 60,000.
   */
  replyTimeout?: number;
  /** The wait before connecting again, doubling from `first` to `max` milliseconds. */
  reconnect?: { first: number; max: number };
  /** The wait before a joining device that is not added yet logs in again. */
  joinRetry?: { first: number; max: number };
  /**
   * Milliseconds before a refused request is tried again, from 1,000 to 24 hours. Default 60,000.
   * When the relay has no room (`quotaExceeded`), this is the first wait, and each is twice the
   * last, up to an hour.
   */
  retryLater?: number;
  /** Milliseconds a pairing lasts, from 60,000 to 600,000. Default 600,000. */
  pairingLifetime?: number;
  /**
   * Milliseconds a request that moves up to 1 MiB of a file waits for its answer before it is
   * tried again later, from 10,000 to 24 hours. Default 300,000: a link slower than about
   * 4 KB/s needs more. The copy of the database that a joining device downloads gets this
   * long for each MiB of a request too. A request ends a tenth earlier, to report its failure
   * in time.
   */
  transferTimeout?: number;
  /**
   * When the content of attachments is downloaded without a read: `"onDemand"` (the default)
   * never, `"all"` always, `{ upTo: bytes }` for files of at most that size. It downloads what
   * the other devices put, however large, so `"all"` needs the storage for it.
   */
  attachmentDownload?: "onDemand" | "all" | { upTo: number };
  /**
   * The most milliseconds before a file that `attachmentDownload` wants, and the relay does not
   * have, is asked for again without a read, from 1,000 to 24 hours. Default 3,600,000: a file
   * uploaded late arrives on its own within about an hour. The first wait is `retryLater`, and
   * each is twice the last up to this. When the relay sent wrong bytes, the first wait is this,
   * and each is twice the last: only a read asks sooner.
   */
  attachmentRetryMax?: number;
  /**
   * Where the content of attachments goes: `"sync"` (the default) to the relay, encrypted, or
   * `"none"` nowhere: it stays on the device that put it, and other devices show the attachment
   * as `unavailable` (`noStore`). Every device of a database gives the same.
   */
  attachmentStore?: "sync" | "none";
  /**
   * The smallest size, in bytes, that what is sent is padded to: a power of two from 4,096 to
   * 1,048,576. Default 4,096. A larger one hides more about the sizes of writes and files.
   */
  paddingMinimum?: number;
  /**
   * Whether this device compresses what it sends before it encrypts it. Default `true`: less to
   * send and to store. The size of what is sent then also depends on how much the text in it
   * repeats itself. Give `false`, on every device, when records hold both secrets and text that
   * other people can choose, such as messages from outside: someone who sees the sizes could
   * learn about the secrets from them. Every device reads both, whatever it gives here. Files
   * are never compressed.
   */
  compressBeforeEncryption?: boolean;
}

/** What {@link sync} takes. */
export interface SyncOptions extends SyncTuning {
  /**
   * The relay's origin, such as `https://relay.example.org`: scheme, host and port, no path.
   * Every device of a database gives the same one.
   */
  relay: string | URL;
  /**
   * Whether a database that synced before starts syncing when it opens. Default `true`. A tab
   * that opens a database another tab has open changes nothing: sync stays on or off as it is.
   * Once the app has called `start` or `stop`, or turned sync on, that counts until no tab has the
   * database open.
   */
  start?: boolean;
  /**
   * The app's own sign-in token, if the relay's operator checks one. The tab that holds the
   * database sends its own, until the app calls `setAppToken` in any tab.
   */
  appToken?: string;
  /**
   * For a relay with token admission: gets the token for a new database from your app's server.
   * CairnDB calls it with the database's sync id (32 hex digits) each time it is about to create
   * the database on the relay, so give it at every open. Other devices need no token. When it
   * fails, or takes more than 30 seconds, sync tries again after `retryLater`; its error goes to
   * `onListenerError`. Several tabs may each call it.
   */
  admissionToken?: AdmissionTokenSource;
  /**
   * 32 bytes that seal this device's sync keys where CairnDB keeps them, for example a key your
   * app's key management gives. Give the same bytes at every open. In Node the keys are kept
   * unsealed without it, and Node warns once; `false` keeps them unsealed on purpose, with no
   * warning. In browsers the default, and `false`, is a key the browser keeps for your site.
   */
  deviceKeysKey?: Uint8Array | false;
  /** The address of the build's wasm file, if the app serves it elsewhere. */
  wasmUrl?: URL | string;
}

const TUNING = [
  "when",
  "interval",
  "batchWindow",
  "steadyBatchWindow",
  "maxBatchBytes",
  "catchUpMemory",
  "reportInterval",
  "waitingBatchAge",
  "snapshotTransactions",
  "snapshotBytes",
  "maxSnapshotBytes",
  "keepAlive",
  "deadAfter",
  "replyTimeout",
  "reconnect",
  "joinRetry",
  "retryLater",
  "pairingLifetime",
  "transferTimeout",
  "attachmentDownload",
  "attachmentRetryMax",
  "attachmentStore",
  "paddingMinimum",
  "compressBeforeEncryption",
] as const;

/**
 * Sync for a database, to give `createDatabase` as `sync`:
 *
 * ```ts
 * import { sync } from "cairndb/sync";
 * const db = await createDatabase({ name: "notes", sync: sync({ relay: "https://relay.example.org" }) });
 * ```
 *
 * Then `db.sync` turns it on: `create` on the first device, `pairWithCode` on the others, `recover`
 * when every device is lost.
 */
export function sync(options: SyncOptions): Sync {
  if (typeof options !== "object" || options === null) {
    throw new InvalidValueError("invalidValue", "`sync` takes an object with `relay`");
  }
  const relay = relayOrigin(options.relay);
  if (options.appToken !== undefined && typeof options.appToken !== "string") {
    throw new InvalidValueError("invalidValue", "`appToken` must be a string");
  }
  if (options.admissionToken !== undefined && typeof options.admissionToken !== "function") {
    throw new InvalidValueError("invalidValue", "`admissionToken` must be a function");
  }
  const key = options.deviceKeysKey === false ? undefined : options.deviceKeysKey;
  if (key !== undefined && (!(key instanceof Uint8Array) || key.length !== 32)) {
    throw new InvalidValueError(
      "invalidValue",
      "`deviceKeysKey` must be a Uint8Array of 32 bytes, or `false`",
    );
  }
  const tuning: Record<string, unknown> = {};
  for (const name of TUNING) {
    if (options[name] !== undefined) tuning[name] = options[name];
  }
  if (options.admissionToken) tuning.askAdmission = true;
  return {
    [ADMISSION_TOKEN]: options.admissionToken,
    [SYNC]: {
      relay,
      options: tuning,
      start: options.start ?? true,
      appToken: options.appToken,
      keyWrap: key && new Uint8Array(key),
      unsealed: options.deviceKeysKey === false,
      build: { glue: BUILD.glue, wasm: address("wasmUrl", options.wasmUrl) ?? BUILD.wasm },
    },
  };
}

function loopback(host: string): boolean {
  return host === "localhost" || host === "[::1]" || /^127\.\d+\.\d+\.\d+$/.test(host);
}

/** The relay's origin as `https://host[:port]`, or `invalidValue`. */
function relayOrigin(relay: unknown): string {
  let url: URL | undefined;
  try {
    url = new URL(relay instanceof URL ? relay.href : String(relay));
  } catch {
    // Refused below.
  }
  if (
    !url ||
    // The relay is reached over TLS (`spec/sync.md` section 4.1); plain `http:` only on this
    // machine, for a relay run while developing or testing.
    !(url.protocol === "https:" || (url.protocol === "http:" && loopback(url.hostname))) ||
    url.username ||
    url.password ||
    (url.pathname !== "/" && url.pathname !== "") ||
    url.search ||
    url.hash
  ) {
    throw new InvalidValueError(
      "invalidValue",
      "`relay` must be the relay's origin, such as https://relay.example.org (http: only for localhost): no path, query or user",
    );
  }
  return url.origin;
}
