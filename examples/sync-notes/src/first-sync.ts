/**
 * The program of the documentation's page "Sync two devices" (site/docs/sync/first-sync.md),
 * which shows it part by part: a laptop and a phone sync through a relay on this computer.
 *
 * Run: node src/first-sync.ts, with a relay at http://127.0.0.1:8080 (or give another address).
 */
// #region open
import { createDatabase } from "cairndb";
import { encryption } from "cairndb/encryption";
import { sync } from "cairndb/sync";

const relay = process.argv[2] ?? "http://127.0.0.1:8080";

const collections = {
  products: {
    schema: {
      primaryKey: "id",
      fields: { id: { type: "string" }, name: { type: "string" }, stock: { type: "counter" } },
    },
  },
} as const;

// each device has its own file and its own folder for its keys
const openDevice = (name: string) =>
  createDatabase({
    name: "shop",
    path: `${name}.cairndb`,
    deviceFolder: `${name}-device`,
    collections,
    encryption: encryption({ passphrase: "only for trying this out" }),
    sync: sync({ relay }),
  });

const laptop = await openDevice("laptop");
const phone = await openDevice("phone");
// #endregion open

// #region create
await laptop.collections.products.insert({ id: "tea", name: "Green tea", stock: 12 });

const { recoveryWords } = await laptop.sync.create();
console.log("write these down:", recoveryWords);
// #endregion create

// #region confirm
// a real app shows the code on both screens and waits for the person to press "Same"
laptop.on("pairing", async (event) => {
  if (event.kind !== "asksToJoin") return;
  console.log("laptop shows", event.comparison);
  await laptop.sync.confirmPairing(event.pairing);
});
phone.on("pairing", async (event) => {
  if (event.kind !== "compare") return;
  console.log("phone shows", event.comparison);
  await phone.sync.confirmPairing(event.pairing);
});
// #endregion confirm

// #region pair
const { code } = await laptop.sync.pairingCode("typed");
await phone.sync.pairWithCode(code);
// #endregion pair

// #region watch
phone.collections.products.find().subscribe((products) => {
  for (const { name, stock } of products) console.log(`phone: ${name}, ${stock} in stock`);
});
laptop.collections.products.find().subscribe((products) => {
  for (const { name, stock } of products) console.log(`laptop: ${name}, ${stock} in stock`);
});
// #endregion watch

// #region sell
// wait until the phone has the tea, then sell one on each device
while (!(await phone.collections.products.get("tea"))) {
  await new Promise((resolve) => setTimeout(resolve, 100));
}
await laptop.collections.products.add("tea", "stock", -1);
await phone.collections.products.add("tea", "stock", -1);
// #endregion sell

// #region end
// both devices count both sales: 12 - 1 - 1
while ((await laptop.collections.products.get("tea"))?.stock !== 10n) {
  await new Promise((resolve) => setTimeout(resolve, 100));
}
while ((await phone.collections.products.get("tea"))?.stock !== 10n) {
  await new Promise((resolve) => setTimeout(resolve, 100));
}
await laptop.close();
await phone.close();
// #endregion end
