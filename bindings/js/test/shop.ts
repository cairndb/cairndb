/** The `products` collection most Node tests use, and reading an export back as text. */

/** A `products` collection with a field of most types. */
export const shop = {
  products: {
    schema: {
      primaryKey: "id",
      fields: {
        id: { type: "string" },
        name: { type: "string", required: true },
        price: { type: "number" },
        stock: { type: "integer" },
        sold: { type: "counter" },
        revenue: { type: "counter", scale: 2 },
        tags: { type: "array", items: "string", conflicts: "set" },
        photo: { type: "bytes" },
        size: { type: "object", fields: { w: { type: "integer" }, h: { type: "integer" } } },
      },
    },
  },
} as const;

/** The whole text of an export. */
export async function exportText(stream: ReadableStream<Uint8Array>): Promise<string> {
  return new Response(stream).text();
}
