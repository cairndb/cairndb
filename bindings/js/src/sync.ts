/**
 * Sync for the app (`spec/sync.md`): `db.sync`, the calls that turn sync on, pair devices and
 * read the status. Every call returns data or fails with a typed error; none decides what the
 * person sees (section 15). The work runs where the database's engine runs (`sync-driver.ts`).
 */

import type { Request, SyncCall } from "./protocol.ts";

/** Where sync of the database is (`spec/sync.md` section 15). */
export type SyncState =
  | "off"
  | "joining"
  | "connecting"
  | "syncing"
  | "upToDate"
  | "waiting"
  | "stopped";

/** A notice for the app, until it clears it with `clearNotices` (`spec/sync.md` section 15). */
export interface SyncNotice {
  /** `deviceRemoved`, `needsReset`, `resetAdvised`, `reinstated`, `resetNotMade`,
   * `batchConflict`, `equivocation`, `forkSuspected`, `relayFault`, `batchRefused`,
   * `quarantined`, `invalidEntry`, `unsupportedVersion`, `snapshotNotTaken`,
   * `attachmentNotUploaded` or `attachmentNotDownloaded`. */
  kind: string;
  /** The notice's data, by its kind: `reason`, `deviceId`, `number`, `error`, `device`,
   * `transactions`, `hash`, `snapshot`, `attachments`. */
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
  /** It has no settled report, so nothing more becomes stable until it reports or is removed. */
  blocksCompaction: boolean;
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
  /** A reset waits and needs the recovery words again: call `sendReset`. */
  identityNeeded: boolean;
  /** This device leaves once what it wrote is sent. */
  leaving: boolean;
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
   * On a device that still holds the database, they reset its device list, when a device is
   * lost and no other can remove it, or when this one was removed (`reset`). They cannot yet
   * bring the database back on a new device: if every device is lost, so is the data, even
   * with the words. Sync starts at once.
   */
  async create(options: CreateSyncOptions = {}): Promise<{ recoveryWords: string }> {
    return (await this.#call("create", options.admission, options.words)) as {
      recoveryWords: string;
    };
  }

  /** Turns sync on: the device connects to the relay and sends what it has not sent. */
  async start(): Promise<void> {
    await this.#call("start");
  }

  /** Turns sync off until `start`. */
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
   * refreshed. In browsers the WebSocket cannot carry it: the relay reads a cookie instead.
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

  /** Removes current devices, by their fingerprints. */
  async removeDevices(fingerprints: string[]): Promise<void> {
    await this.#call("removeDevices", [...fingerprints]);
  }

  /** This device leaves the database, once what it wrote is sent. */
  async leave(): Promise<void> {
    await this.#call("leave");
  }

  /**
   * A reset with the recovery words (`spec/sync.md` section 7.8): every device not in `keep`
   * (fingerprints) is removed, and those kept go on.
   */
  async reset(recoveryWords: string, keep: string[]): Promise<void> {
    await this.#call("reset", recoveryWords, [...keep]);
  }

  /** The recovery words again, when the status says `identityNeeded`. */
  async sendReset(recoveryWords: string): Promise<void> {
    await this.#call("sendReset", recoveryWords);
  }
}
