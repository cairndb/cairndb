/** The app's answers when sync asks for the relay's admission token (option `admissionToken`). */
import { InvalidValueError } from "./errors.ts";
import type { Request } from "./protocol.ts";
import type { AdmissionTokenSource } from "./sync-data.ts";

/**
 * How long a call of the app's function counts as under way, in milliseconds: less than the 30
 * seconds after which sync gives up on it, so that a call that hangs never holds up the next.
 */
const PATIENCE = 25_000;

export class AdmissionAnswers {
  readonly #source: AdmissionTokenSource;
  readonly #request: (request: Request) => Promise<unknown>;
  readonly #report: (error: unknown) => void;
  /** The calls under way, by sync id, each with when it began. */
  readonly #calls = new Map<string, number>();

  constructor(
    source: AdmissionTokenSource,
    request: (request: Request) => Promise<unknown>,
    report: (error: unknown) => void,
  ) {
    this.#source = source;
    this.#request = request;
    this.#report = report;
  }

  /**
   * Sync asks for the token of the new database `syncId`. A call under way answers this too; one
   * that takes too long does not hold up the next.
   */
  asked(syncId: string): void {
    const began = this.#calls.get(syncId);
    const now = Date.now();
    if (began !== undefined && Math.abs(now - began) < PATIENCE) return;
    this.#calls.set(syncId, now);
    void this.#answer(syncId).finally(() => {
      if (this.#calls.get(syncId) === now) this.#calls.delete(syncId);
    });
  }

  /** An error of the app's function is reported; sync hears of no token, and asks again later. */
  async #answer(syncId: string): Promise<void> {
    let token: Uint8Array | undefined;
    try {
      const given: unknown = await this.#source(syncId);
      if (!(given instanceof Uint8Array) || given.length === 0) {
        throw new InvalidValueError(
          "invalidValue",
          "`admissionToken` must give the token's bytes, as a Uint8Array",
        );
      }
      token = given;
    } catch (error) {
      this.#report(error);
    }
    try {
      await this.#request({ op: "sync", call: "giveAdmission", args: [syncId, token] });
    } catch {
      // The database closed meanwhile.
    }
  }
}
