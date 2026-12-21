// Attachments in a browser and with sync (docs: attachments).
import { AttachmentUnavailableError, createDatabase } from "cairndb";
import { attachments } from "cairndb/attachments";
import { encryption } from "cairndb/encryption";
import { sync } from "cairndb/sync";

declare const passphrase: string;
declare const input: HTMLInputElement;
declare const image: HTMLImageElement;

const products = {
  schema: { primaryKey: "id", attachments: true, fields: { id: { type: "string" } } },
} as const;

// #region sync
const db = await createDatabase({
  name: "shop",
  collections: { products },
  attachments: attachments(),
  encryption: encryption({ passphrase }),
  sync: sync({
    relay: "https://relay.example.org",
    attachmentDownload: { upTo: 1_000_000 },
  }),
});
// #endregion sync

// #region browser
input.addEventListener("change", async () => {
  const file = input.files?.[0];
  if (!file) return;
  await db.collections.products.putAttachment("tea", "photo", file);
  const blob = await db.collections.products.readAttachment("tea", "photo", { as: "blob" });
  const url = URL.createObjectURL(blob);
  image.onload = () => URL.revokeObjectURL(url);
  image.src = url;
});
// #endregion browser

// #region wait
try {
  const signal = AbortSignal.timeout(30_000);
  const products = db.collections.products;
  image.src = URL.createObjectURL(
    await products.readAttachment("tea", "photo", { as: "blob", signal }),
  );
} catch (error) {
  if (error instanceof AttachmentUnavailableError) {
    console.log(error.reason); // "offline", "notFound" or "noStore"
  } else {
    throw error; // the signal's TimeoutError after 30 seconds, for example
  }
}

db.on("attachmentDownloaded", ({ attachments }) => {
  for (const { collection, key, id } of attachments) console.log(collection, key, id);
});
// #endregion wait

// #region release
await db.collections.products.releaseAttachment("tea", "photo"); // true if it removed the copy
// #endregion release
