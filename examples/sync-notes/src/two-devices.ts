/**
 * Notes on two devices, a laptop and a phone, that sync through a relay. The laptop starts
 * syncing and makes a typed pairing code; the phone types it in; both show the same comparison
 * code, and the person confirms on both. Then each device's notes reach the other.
 *
 * Both devices run in this one process here, each with its own database file and device
 * folder, as they would on two machines. Run: node src/two-devices.ts http://127.0.0.1:8080
 */
import { randomBytes } from "node:crypto";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { createDatabase } from "cairndb";
import { encryption } from "cairndb/encryption";
import { type PairingEvent, sync } from "cairndb/sync";

const collections = {
  notes: {
    schema: {
      primaryKey: "id",
      fields: { id: { type: "string" }, text: { type: "string", required: true } },
    },
  },
} as const;

/**
 * One device: its own database file, encrypted, and device folder. A real app keeps the two
 * keys in the system's keychain, and gives the same ones at every open; this example opens
 * each database once.
 */
function device(relay: string, name: string) {
  const folder = mkdtempSync(join(tmpdir(), `notes-${name}-`));
  return createDatabase({
    name: "notes",
    path: join(folder, "notes.cairndb"),
    deviceFolder: join(folder, "device"),
    collections,
    encryption: encryption({ key: randomBytes(32) }),
    sync: sync({ relay, batchWindow: 0, deviceKeysKey: randomBytes(32) }),
  });
}

/** Waits until `check` is true, for up to a minute. */
async function until(what: string, check: () => Promise<boolean>): Promise<void> {
  const end = Date.now() + 60_000;
  while (!(await check())) {
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

type Device = Awaited<ReturnType<typeof device>>;

/** The pairing events of `db`, as they come. */
function pairingEvents(db: Device): PairingEvent[] {
  const events: PairingEvent[] = [];
  db.on("pairing", (event) => events.push(event));
  return events;
}

/** What the run ends with: each device's notes, and their fingerprints. */
export interface Result {
  laptop: string[];
  phone: string[];
  devices: number;
}

export async function twoDevices(relay: string): Promise<Result> {
  const laptop = await device(relay, "laptop");
  const phone = await device(relay, "phone");
  try {
    await laptop.collections.notes.insert({ id: "1", text: "written on the laptop" });
    const { recoveryWords } = await laptop.sync.create();
    console.log(
      `laptop: syncing; recovery words (shown once): ${recoveryWords.split(" ").length} words`,
    );
    await until("the laptop to be up to date", async () => {
      return (await laptop.sync.status())?.state === "upToDate";
    });

    // The laptop makes a typed code; the phone types it in.
    const onLaptop = pairingEvents(laptop);
    const onPhone = pairingEvents(phone);
    const { code } = await laptop.sync.pairingCode("typed");
    console.log(`laptop: pairing code ${String(code)}`);
    const pairing = phone.sync.pairWithCode(code);

    // Both screens show a comparison code; the person checks they match and confirms on both.
    await until("both devices to show a comparison code", async () => {
      return (
        onLaptop.some((e) => e.kind === "asksToJoin") && onPhone.some((e) => e.kind === "compare")
      );
    });
    const asks = onLaptop.find((e) => e.kind === "asksToJoin");
    const compare = onPhone.find((e) => e.kind === "compare");
    if (asks?.kind !== "asksToJoin" || compare?.kind !== "compare") throw new Error("no pairing");
    console.log(`laptop shows ${asks.comparison}, phone shows ${compare.comparison}`);
    if (asks.comparison !== compare.comparison) throw new Error("the codes differ: cancel");
    await phone.sync.confirmPairing(compare.pairing);
    await laptop.sync.confirmPairing(asks.pairing);
    await pairing;
    await until("the phone to join", async () => onPhone.some((e) => e.kind === "joining"));

    // Notes go both ways.
    await until("the phone to hold the laptop's note", async () => {
      return (await phone.collections.notes.get("1")) !== undefined;
    });
    await phone.collections.notes.insert({ id: "2", text: "written on the phone" });
    await until("the laptop to hold the phone's note", async () => {
      return (await laptop.collections.notes.get("2")) !== undefined;
    });
    const texts = async (db: Device) =>
      (await db.collections.notes.find().exec()).map((note) => note.text).sort();
    const status = await laptop.sync.status();
    return {
      laptop: await texts(laptop),
      phone: await texts(phone),
      devices: status?.devices.filter((d) => d.current).length ?? 0,
    };
  } finally {
    await laptop.close();
    await phone.close();
  }
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  const relay = process.argv[2];
  if (!relay) throw new Error("give the relay's origin, such as http://127.0.0.1:8080");
  console.log(await twoDevices(relay));
}
