/**
 * What starting over takes and tells (`spec/sync.md` section 7.11), for `db.sync.previewStartOver`
 * and `db.sync.startOver`.
 */

import type { CreateSyncOptions } from "./sync.ts";

/** What `previewStartOver` takes. */
export interface StartOverChoice {
  /**
   * Fingerprints of the devices whose set-aside work stays out for good: what they wrote after
   * they were removed, and what builds on it. Default: the devices that this device removed
   * itself. `[]`: none, so everything comes back.
   *
   * It does not undo what these devices wrote before they were removed: that is in the records.
   * So naming a device that is not removed is an error, as nothing would be left out.
   *
   * If the preview has a `maybeOwn` above 0, `startOver` needs this option: ask the person.
   */
  leaveOut?: string[];
  /** Start over although this device has not loaded the whole database yet. */
  anyway?: boolean;
}

/** What `startOver` takes: the same choice as the preview the person agreed to. */
export interface StartOverOptions extends StartOverChoice, CreateSyncOptions {}

/**
 * Who removed a device: this device, someone with a copy of this device's keys, another device,
 * or someone with the recovery words.
 *
 * `keysOfThisDevice`: this device does not know that it did it. A copy of its files did, which a
 * thief may have, or this device did before its file was put back from a backup.
 */
export type RemovedBy =
  | { kind: "thisDevice" }
  | { kind: "keysOfThisDevice" }
  | { kind: "device"; fingerprint: string }
  | { kind: "recoveryWords" };

/** A device of the old database with changes that are set aside. */
export interface SetAsideDevice {
  /** What `leaveOut` takes, 64 hex digits; `null` if the device list does not name the device. */
  fingerprint: string | null;
  /** Whether it is this device, with the keys it has now. */
  thisDevice: boolean;
  /**
   * Whether it is this device's earlier keys. Someone with a copy of its files can write with
   * them too, and this device cannot always tell that work from its own: see `maybeOwn`.
   */
  earlierKeysOfThisDevice: boolean;
  /** Who removed it. Empty if its changes are set aside only because they build on others'. */
  removedBy: RemovedBy[];
  /** Whether `leaveOut` names it, or it is one of the default. */
  leftOut: boolean;
  /** How many of its transactions are set aside. */
  transactions: number;
  /** How many records they insert, change or delete. */
  records: number;
  /** How many of those records they delete. */
  deleted: number;
  /** When the first of these changes was made, by that device's clock, which may be wrong. */
  firstWrite: number;
  /** When the last of these changes was made. */
  lastWrite: number;
  /** How many of the transactions stay out for good. */
  staysOut: number;
  /**
   * How many of those stay out only because they build on others that stay out. This device's own
   * can be among them.
   */
  dependent: number;
  /**
   * How many of those that stay out this device may have written itself, with its earlier keys. A
   * copy of its files wrote them, or this device did before its file was put back from a backup:
   * it cannot tell which.
   */
  maybeOwn: number;
}

/** What starting over does with what this device holds. */
export interface StartOverReport {
  /** The devices with set-aside changes, and what happens to them. */
  setAside: SetAsideDevice[];
  /** How many files the records show whose content is not on this device: they stay unreadable. */
  missingAttachments: number;
  /**
   * How many batches (groups of changes) the old relay has that this device has not read: they do
   * not come along. `null`: not known, because there is no connection to the old relay.
   */
  unreadBatches: number | null;
  /** What `startOver` takes: it does what this report says, or fails. */
  token: string;
}
