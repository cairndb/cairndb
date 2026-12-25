/**
 * Sync for the app (`spec/sync.md`): `db.sync`, the calls that turn sync on, pair devices and
 * read the status. Every call returns data or fails with a typed error; none decides what the
 * person sees (section 15). The work runs where the database's engine runs (`sync-driver.ts`).
 */

import type { Request, SyncCall } from "./protocol.ts";
import type { StartOverChoice, StartOverOptions, StartOverReport } from "./start-over.ts";

/** Where sync of the database is (`spec/sync.md` section 15). */
export type SyncState =
  | "off"
  | "joining"
  | "connecting"
  | "syncing"
  | "upToDate"
  | "waiting"
  | "stopped";

/** A notice for the app, until it clears it with `clearNotices` (`spec/sync.md` section 15).
 * `resetAdvised` stays until a reset ends its cause, and `onlyInThisCopy` until the changes it
 * tells of are sent. */
export interface SyncNotice {
  /** `deviceRemoved`, `needsReset`, `resetAdvised`, `reinstated`, `resetNotMade`,
   * `batchesLeftOut`, `onlyInThisCopy`, `removalUndone`, `snapshotOfRemovedDevice`, `batchConflict`, `equivocation`, `forkSuspected`, `keyNotRecovered`, `relayFault`,
   * `batchRefused`, `quarantined`, `invalidEntry`, `unsupportedVersion`, `snapshotNotTaken`,
   * `attachmentNotUploaded` or `attachmentNotDownloaded`. */
  kind: string;
  /** The notice's data, by its kind: `reason`, `deviceId`, `number`, `error`, `device`, `by`,
   * `transactions`, `batches`, `changes`, `hash`, `snapshot`, `epoch`, `attachments`. */
  [field: string]: unknown;
}

/** A device of the database's device list. */
export interface SyncDevice {
  /** The fingerprint of its keys for this database, 64 hex digits. */
  fingerprint: string;
  /** The device ids it writes under, 32 hex digits each. */
  deviceIds: string[];
  /** Whether it is this device. */
  thisDevice: boolean;
  /** Whether it is current; else removed. */
  current: boolean;
  /** For a removed device, the devices it added that stay current. */
  added: string[];
  /** For a removed device, when its remover's report says it was removed. */
  removedAt: number | null;
  /** The time of its latest report: up to `reportInterval` old while the device syncs. */
  reportTime: number | null;
  /** The schema version its latest report names. */
  reportSchema: number | null;
  /** These are this device's earlier keys, replaced after a copy or restore. */
  earlierKeysOfThisDevice: boolean;
  /** It has no settled report, so no new snapshot is made until it reports or is removed. */
  holdsBackSnapshots: boolean;
}

/** A removal, leave or reset that is asked for and not made yet (`spec/sync.md` section 7.7). */
export interface PendingChange {
  kind: "remove" | "leave" | "reset";
  /** Fingerprints of the devices to remove. Empty for a leave and a reset. */
  devices: string[];
  /** For a reset, fingerprints of the devices it keeps besides this one. Else empty. */
  keep: string[];
  /**
   * What it waits for:
   *
   * - `connection`: a connection to the relay.
   * - `words`: the recovery words again, after a restart (`sendReset`).
   * - `batches`: the last changes of the devices that go. It ends by itself: after two minutes
   *   online in which none came, the change goes on without them, or at once when asked again
   *   with `anyway`.
   * - `unproven`: a reset would leave out changes that a removal cut off, because this device
   *   cannot fetch or check them (`missing`). It does not end by itself, unless they come after
   *   all. Asking again with `anyway` goes on without them.
   * - `loading`: this device has not loaded the database yet, and the devices that go may be the
   *   only ones that can give it. It does not end by itself: bring another device online. Asking
   *   again with `anyway` can lose all records for good.
   * - `ownWrites`: this device's own changes, on their way to the relay. A removal or a reset
   *   goes on once none was sent for two minutes online. With `anyway`, a leave goes on once the
   *   number that waits has not gone down for two minutes online, also when the app writes new
   *   ones as fast as they are sent.
   * - `otherDevice`: another device's report that it holds everything this one holds. `leave`
   *   with `anyway` does not wait for it.
   * - `attachments`: before a leave, the files this device put and the relay does not hold yet.
   *   `pendingAttachments` counts them, and `notUploaded` names those the relay refused. `leave`
   *   with `anyway` leaves without them: the other devices never get them.
   * - `relay`: the relay's newest device list, or its answer.
   */
  waitsFor:
    | "connection"
    | "words"
    | "batches"
    | "unproven"
    | "loading"
    | "ownWrites"
    | "attachments"
    | "otherDevice"
    | "relay";
  /**
   * What a removal or a reset would leave out if it were made now, with `anyway`: for each device,
   * how many of the batches (groups of changes) the relay holds this device does not have yet.
   * While `waitsFor` is `batches`, they are on their way.
   */
  missing: { fingerprint: string; batches: number }[];
  /**
   * Before a leave, this device's files that the relay refused, or that are damaged or cannot be
   * read here, by the `reason` of the notice `attachmentNotUploaded`, such as `tooLarge`,
   * `quotaExceeded`, `tampered` or `storage`. Unlike the notice, they stay named while the leave
   * waits for them.
   */
  notUploaded: {
    attachments: { collection: string; key: string; id: string }[];
    reason: string;
  }[];
}

/** The sync status of the database (`spec/sync.md` section 15). */
export interface SyncStatus {
  state: SyncState;
  /** Own transactions the relay has not acknowledged yet. */
  pendingUp: number;
  /** Batches the relay announced that this device does not hold yet. */
  pendingDown: number;
  /** Device list entries this device sends that the relay has not stored yet. */
  pendingEntries: number;
  /** Files this device put that the relay does not hold yet: how many, and their bytes
   * once encrypted and padded. */
  pendingAttachments: { streams: number; bytes: number };
  /** The removal, leave or reset that is asked for and not made yet. */
  change: PendingChange | null;
  /** Whether a recovery waits for the recovery words again, after a restart (`recover`). */
  needsWords: boolean;
  /** The relay's current snapshot, 32 hex digits, if any. */
  snapshot: string | null;
  /** Transactions held back, and the device ids they wait for. */
  waitingFor: { transactions: number; deviceIds: string[] };
  /** When the last exchange succeeded, in milliseconds since 1970. */
  lastExchange: number | null;
  /** The last error: its name, the relay's code if the relay gave it, and when sync tries again. */
  error: { name: string; relayCode: string | null; retryAt: number | null } | null;
  notices: SyncNotice[];
  devices: SyncDevice[];
}

/** A pairing code for the new device: bytes to show as a QR code, or twelve characters to type. */
export type PairingCode =
  | { pairing: number; kind: "scanned"; code: Uint8Array }
  | { pairing: number; kind: "typed"; code: string };

/** A step of a pairing, from the `pairing` event (`spec/sync.md` section 9). */
export type PairingEvent =
  /** On the current device: a device asks to join. Show part of its fingerprint (and the
   * comparison code, with a typed code), then call `confirmPairing` or `cancelPairing`. */
  | { pairing: number; kind: "asksToJoin"; fingerprint: string; comparison: string | null }
  /** On the new device, with a typed code: show the comparison code, then confirm or cancel. */
  | { pairing: number; kind: "compare"; comparison: string }
  /** On the current device: the new device is added; the pairing is over. */
  | { pairing: number; kind: "added"; fingerprint: string }
  /** On the new device: the database joins, and syncs from now on. */
  | { pairing: number; kind: "joining"; syncId: string }
  /** The pairing failed (`pairingFailed`); `added` names a device added before it failed. */
  | {
      pairing: number;
      kind: "failed";
      error: { code: "pairingFailed"; reason: string };
      added: string | null;
    };

/** One of several databases that the same recovery words made. */
export interface FoundDatabase {
  /** What `recover` takes to choose it, 32 hex digits. */
  syncId: string;
}

/** A step of a recovery with the recovery words, from the `recovery` event. */
export type RecoveryEvent =
  /** The database is found: it joins, and syncs from now on. The status is `joining` until the
   * records are here. */
  | { kind: "joining"; syncId: string }
  /** The words made several databases: let the person choose, and call `recover` again with the
   * `syncId` chosen. Nothing was changed. */
  | { kind: "several"; databases: FoundDatabase[] }
  /** The recovery ended and changed nothing; call `recover` again to try again. `notFound`: the
   * relay has no database of these words. `offline`: the relay could not be reached. Else the name
   * of the relay's error, for example `rateLimited`. */
  | { kind: "failed"; reason: string };

/** What `create` takes. */
export interface CreateSyncOptions {
  /**
   * The value the relay's admission policy asks of a new database, sent as it is. The
   * open-source relay's admission tokens do not work here yet: a token names the database's
   * sync id, `create` chooses that id itself, and `syncId` gives it only afterwards, when a
   * token can no longer be given. Use this only with a relay whose policy needs no sync id.
   */
  admission?: Uint8Array;
  /** How many recovery words: 12 or 24. Default 24. */
  words?: 12 | 24;
}

/**
 * The sync of one database: `db.sync`. The database must be opened with `sync` from
 * `cairndb/sync`; otherwise every call fails with `invalidValue`.
 */
export class DatabaseSync {
  readonly #request: (request: Request) => Promise<unknown>;

  /** @internal Made by the database. */
  constructor(request: (request: Request) => Promise<unknown>) {
    this.#request = request;
  }

  #call(call: SyncCall, ...args: unknown[]): Promise<unknown> {
    return this.#request({ op: "sync", call, args });
  }

  /**
   * Starts syncing this database, which has never synced, as the first device. Returns the
   * recovery words: show them to the person once, to write down; CairnDB does not keep them.
   * They bring the database back on a new device when every device is lost (`recover`), and
   * they reset the device list when a thief keeps adding devices (`reset`). Anyone who has them
   * can do the same. Sync starts at once.
   */
  async create(options: CreateSyncOptions = {}): Promise<{ recoveryWords: string }> {
    return (await this.#call("create", options.admission, options.words)) as {
      recoveryWords: string;
    };
  }

  /**
   * Turns sync on: the device connects to the relay and sends what it has not sent. Like `stop`,
   * it holds in every tab until the last one closes the database, whatever the option `start`
   * says. The next time the database is opened, the option counts again.
   */
  async start(): Promise<void> {
    await this.#call("start");
  }

  /**
   * Turns sync off until `start`, in every tab, also when another tab takes over the database. A
   * database that no tab had open starts as the option `start` says.
   */
  async stop(): Promise<void> {
    await this.#call("stop");
  }

  /** Asks for an exchange with the relay now. */
  async syncNow(): Promise<void> {
    await this.#call("syncNow");
  }

  /** Ends the batching window now: the writes made since are sealed and sent. */
  async flush(): Promise<void> {
    await this.#call("flush");
  }

  /** The status, or `undefined` while the database does not sync. */
  async status(): Promise<SyncStatus | undefined> {
    return (await this.#call("status")) as SyncStatus | undefined;
  }

  /** The fingerprint of this device's keys for the database, 64 hex digits, once it syncs. */
  async fingerprint(): Promise<string | undefined> {
    return (await this.#call("fingerprint")) as string | undefined;
  }

  /** The database's sync id, 32 hex digits, once it syncs. */
  async syncId(): Promise<string | undefined> {
    return (await this.#call("syncId")) as string | undefined;
  }

  /**
   * Sets the app's own sign-in token, sent to the relay with each new connection and blob
   * request, for an access check the relay's operator adds. Call it again when the token is
   * refreshed. It holds in every tab until the last one closes the database, in place of the
   * option `appToken`; `undefined` takes the token back. It is kept in memory only. In browsers
   * the WebSocket cannot carry it: the relay reads a cookie instead.
   */
  async setAppToken(token: string | undefined): Promise<void> {
    await this.#call("setAppToken", token);
  }

  /** Clears the status's notices, once the app has read them. */
  async clearNotices(): Promise<void> {
    await this.#call("clearNotices");
  }

  /** On a device that syncs: makes a pairing code for a new device to read. */
  async pairingCode(kind: "scanned" | "typed"): Promise<PairingCode> {
    return (await this.#call("startPairing", kind)) as PairingCode;
  }

  /**
   * On the new device, whose database is empty: reads a pairing code (the scanned bytes, or
   * the typed text) and asks to join. Returns the pairing and this device's fingerprint, which
   * both apps show. Then follow the `pairing` events.
   */
  async pairWithCode(code: Uint8Array | string): Promise<{ pairing: number; fingerprint: string }> {
    return (await this.#call("pairWithCode", code)) as { pairing: number; fingerprint: string };
  }

  /**
   * On a new device, whose database is empty: brings the database back with the recovery words,
   * when no other device is at hand to pair with. Follow the `recovery` events, then the status.
   *
   * The words may have made several databases; without `syncId`, the event `several` then names
   * them. The app gives the words again if the status shows `needsWords`: it was closed before
   * the relay had this device. What a lost device had not sent cannot come back.
   *
   * The lost devices stay in the device list until they are removed: offer that at once. If one
   * may be stolen, use `reset` with the same words: it also undoes what a thief's device removed.
   * If they were only mislaid, `removeDevices` is enough.
   *
   * @throws {InvalidValueError} if the words do not read, if this database syncs already, or if a
   * recovery goes on after a restart and these are not the words it began with (`invalidValue`).
   * @throws {DatabaseNotEmptyError} if this database holds records (`databaseNotEmpty`).
   */
  async recover(recoveryWords: string, options: { syncId?: string } = {}): Promise<void> {
    await this.#call("recover", recoveryWords, options.syncId);
  }

  /** The person saw the same on both screens: the pairing goes on. */
  async confirmPairing(pairing: number): Promise<void> {
    await this.#call("confirmPairing", pairing);
  }

  /**
   * Ends a pairing that is still going. Returns the fingerprint of a device it already added,
   * which stays added: the app may offer to remove it.
   */
  async cancelPairing(pairing: number): Promise<string | undefined> {
    return ((await this.#call("cancelPairing", pairing)) as string | null) ?? undefined;
  }

  /**
   * Removes current devices, by their fingerprints. The removal is kept at once, also offline and
   * across restarts, and made once this device is connected and holds what the relay has from
   * them; until then the status shows it as `change`. Devices of
   * several calls add up, each with its own `anyway`.
   *
   * With `anyway` it waits neither for their last changes nor until this device has loaded the
   * database. Changes of theirs that this device does not hold yet are set aside everywhere. **If
   * this device has not loaded the database and no other device holds the records, all records
   * are lost for good.**
   */
  async removeDevices(fingerprints: string[], options: { anyway?: boolean } = {}): Promise<void> {
    await this.#call("removeDevices", [...fingerprints], options.anyway === true);
  }

  /**
   * This device leaves the database, once what it wrote is sent, the files it put too, and
   * another device has reported that it holds everything this one holds. Until then the status
   * shows it as `change`. With `anyway` it leaves without that report and those files, and once
   * the number of unsent changes has not gone down for two minutes online, also without sending
   * the rest: what only this device holds is lost to the others.
   */
  async leave(options: { anyway?: boolean } = {}): Promise<void> {
    await this.#call("leave", options.anyway === true);
  }

  /**
   * Gives up the removal, leave or reset that waits (`change`), unless it is on its way. If a
   * reset took the place of a removal, that removal waits again: call this again to give it up.
   */
  async cancelChange(): Promise<void> {
    await this.#call("cancelChange");
  }

  /**
   * A reset with the recovery words (`spec/sync.md` section 7.8): every device not in `keep`
   * (fingerprints) is removed, and those kept go on. This device and all of `keep` must be
   * current: a removed device is paired again as a new one (`deviceRemoved`). `anyway` is as for
   * `removeDevices`, with the same loss. A removal that waits is replaced; if the reset is not
   * made, it waits again.
   */
  async reset(
    recoveryWords: string,
    keep: string[],
    options: { anyway?: boolean } = {},
  ): Promise<void> {
    await this.#call("reset", recoveryWords, [...keep], options.anyway === true);
  }

  /**
   * What `startOver` would do now, for the person to read and agree to. Changes nothing.
   *
   * @throws {InvalidValueError} if the database does not sync, or still loads and `anyway` is not
   * given, or if `leaveOut` names this device or one the database does not know (`invalidValue`).
   */
  async previewStartOver(options: StartOverChoice = {}): Promise<StartOverReport> {
    return (await this.#call("previewStartOver", { ...options })) as StartOverReport;
  }

  /**
   * Makes this device the first of a **new** database, with all its records, for when the recovery
   * words are lost or someone else has them, or the relay is gone or cannot be trusted. Returns
   * new recovery words: show them to the person once, to write down.
   *
   * `token` is of the `previewStartOver` the person agreed to; give the same `leaveOut` and
   * `anyway`. No other device follows: pair each one again, with an empty database, once
   * `pendingUp` is 0. The relay is the one the database was opened with. The event
   * `startOverProgress` tells how far a large database is.
   *
   * @throws {InvalidValueError} if what the preview showed no longer holds (`invalidValue`): show
   * a new one. Also if that preview has a `maybeOwn` above 0 and `leaveOut` is not given: ask the
   * person, and show a preview with their choice. Nothing is changed then.
   */
  async startOver(
    token: string,
    options: StartOverOptions = {},
  ): Promise<{ recoveryWords: string; report: StartOverReport }> {
    return (await this.#call("startOver", { ...options, token })) as {
      recoveryWords: string;
      report: StartOverReport;
    };
  }

  /** The recovery words again, when `change` waits for `words` (`syncIdentityNeeded`). */
  async sendReset(recoveryWords: string): Promise<void> {
    await this.#call("sendReset", recoveryWords);
  }
}
