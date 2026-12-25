// Samples of the pages "Sync" (docs/sync.md) and "Who may use your relay" (docs/relay/access.md). Type-checked by the site's build; two devices
// syncing through the relay program are tested in bindings/js (test/sync.test.ts).
import { createDatabase } from "cairndb";

declare const collections: NonNullable<Parameters<typeof createDatabase>[0]["collections"]>;
declare function showOnce(words: string): void;
declare function showQrCode(bytes: Uint8Array): void;
declare function scanQrCode(): Promise<Uint8Array>;
declare function askPerson(question: string): Promise<boolean>;
declare function signInToken(): Promise<string>;
declare function askForWords(): Promise<string>;
declare function chooseDatabase(databases: { syncId: string }[]): void;
declare function saveDevice(fingerprint: string): void;
declare function keyFromYourServer(): Promise<Uint8Array>;

// #region open
import { encryption } from "cairndb/encryption";
import { sync } from "cairndb/sync";

const db = await createDatabase({
  name: "shop",
  collections,
  // a database that syncs is encrypted on disk: here with a key your server keeps
  encryption: encryption({ key: await keyFromYourServer() }),
  sync: sync({ relay: "https://relay.example.org" }),
});
// #endregion open

// #region admission
const shop = await createDatabase({
  name: "shop",
  collections,
  encryption: encryption({ key: await keyFromYourServer() }),
  sync: sync({ relay: "https://relay.example.org", admissionToken }),
});

/** Asks your own server, which checks who is signed in. */
async function admissionToken(syncId: string): Promise<Uint8Array> {
  const response = await fetch("/api/admission-token", { method: "POST", body: syncId });
  if (!response.ok) throw new Error(`no admission token: ${response.status}`);
  return new Uint8Array(await response.arrayBuffer());
}

// #endregion admission
export { shop };

// #region create
// on the first device, once: the database starts syncing
const { recoveryWords } = await db.sync.create();
showOnce(recoveryWords); // the person writes the 24 words down; CairnDB keeps no copy
// #endregion create

// #region pair-current
// on the laptop, which syncs: make a code for the phone
db.on("pairing", async (event) => {
  if (event.kind === "asksToJoin") {
    // both screens show the start of the phone's fingerprint
    const same = await askPerson(`Is the phone showing ${event.fingerprint.slice(0, 16)}?`);
    if (same) await db.sync.confirmPairing(event.pairing);
    else await db.sync.cancelPairing(event.pairing);
  }
});
const code = await db.sync.pairingCode("scanned");
if (code.kind === "scanned") showQrCode(code.code);
// #endregion pair-current

// #region pair-new
// on the phone, whose database is empty
const phone = await createDatabase({
  name: "shop",
  collections,
  encryption: encryption({ key: await keyFromYourServer() }),
  sync: sync({ relay: "https://relay.example.org" }),
});
const { fingerprint } = await phone.sync.pairWithCode(await scanQrCode());
// show fingerprint.slice(0, 16); the phone syncs once the laptop confirms
phone.on("pairing", (event) => {
  if (event.kind === "joining") console.log("joined", event.syncId);
});
// #endregion pair-new
console.log(fingerprint);

// #region status
db.on("syncStatus", (status) => {
  console.log(status.state, status.pendingUp); // "upToDate" 0
  for (const device of status.devices) console.log(device.fingerprint, device.current);
});
const status = await db.sync.status(); // undefined while the database does not sync
// #endregion status
console.log(status);

// #region device
// this device's fingerprint: 64 hex digits, the same for as long as it keeps its keys
const mine = await db.sync.fingerprint();
if (mine) saveDevice(mine);
// #endregion device

// #region sign-in
const signed = await createDatabase({
  name: "shop",
  collections,
  encryption: encryption({ key: await keyFromYourServer() }),
  sync: sync({ relay: "https://relay.example.org", appToken: await signInToken() }),
});
// when your sign-in is refreshed, give the new token: the next connection carries it
await signed.sync.setAppToken(await signInToken());
// #endregion sign-in

// #region recover
// on a new device, whose database is empty, when every other device is lost
db.on("recovery", (event) => {
  if (event.kind === "joining") console.log("found; the records are on their way");
  if (event.kind === "several") chooseDatabase(event.databases);
  if (event.kind === "failed") console.log("nothing was changed:", event.reason);
});
await db.sync.recover(await askForWords());
// #endregion recover

// #region start-over
// on the one device whose records the person chose to keep
const preview = await db.sync.previewStartOver();
for (const device of preview.setAside) {
  console.log(device.fingerprint, device.removedBy, device.records, device.staysOut);
}
if (await askPerson("Make a new database with these records?")) {
  const made = await db.sync.startOver(preview.token);
  showOnce(made.recoveryWords); // new words: the old ones do not open the new database
}
// #endregion start-over

// #region remove
await db.sync.removeDevices(["0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0"]);
// #endregion remove
