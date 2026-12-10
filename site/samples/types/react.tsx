// Samples of the page "React" (docs/integrations/react.md). Type-checked by the site's build;
// the hooks themselves are tested in integrations/react and run in examples/react-todo.

// #region setup
// database.ts
import { createHooks } from "@cairndb/react";
import { createDatabase } from "cairndb";

const openShop = () =>
  createDatabase({
    name: "shop",
    collections: {
      products: {
        schema: {
          primaryKey: "id",
          fields: {
            id: { type: "string" },
            name: { type: "string", required: true },
            stock: { type: "counter" },
          },
          indexes: [["name"], ["stock"]],
        },
      },
    },
  });

// opened once, outside any component
export const shop = openShop();

// hooks typed by the schema: collection names are checked, records have their fields
export const { CairnDBProvider, useQuery, useRecord, useCount, useConflicts, useDatabase } =
  createHooks<Awaited<ReturnType<typeof openShop>>>();

// #endregion setup

// #region provider
// main.tsx
import { createRoot } from "react-dom/client";

createRoot(document.getElementById("root") as HTMLElement).render(
  <CairnDBProvider database={shop}>
    <Products />
  </CairnDBProvider>,
);
// #endregion provider

// #region query
function Products() {
  const products = useQuery("products", { sort: [{ name: "asc" }] });
  const db = useDatabase();

  if (products.status === "loading") return <p>Loading…</p>;
  if (products.status === "error") return <p>{products.error.message}</p>;
  return (
    <ul>
      {products.data.map((product) => (
        <li key={product.id}>
          {product.name}: {String(product.stock)} in stock
          <button
            type="button"
            onClick={() => db?.collections.products.add(product.id, "stock", -1)}
          >
            Sell one
          </button>
        </li>
      ))}
    </ul>
  );
}

// #endregion query

// #region row
import type { CollectionRecord } from "@cairndb/react";
import { memo } from "react";

type Product = CollectionRecord<Awaited<typeof shop>, "products">;

// renders again only when its record changes
const ProductRow = memo(function ProductRow({ product }: { product: Product }) {
  return <li>{product.name}</li>;
});
// #endregion row

// #region record
function ProductName({ id }: { id: string }) {
  const product = useRecord("products", id);
  const lowStock = useCount("products", { where: { stock: { $lt: 5 } } });
  if (product.status !== "ready" || lowStock.status !== "ready") return null;
  return (
    <p>
      {product.data?.name ?? "No such product"} ({lowStock.data} products low on stock)
    </p>
  );
}
// #endregion record

// #region conflicts
function NameConflict({ id }: { id: string }) {
  const conflicts = useConflicts("products", id);
  const name = conflicts.status === "ready" ? conflicts.data?.fields.name : undefined;
  if (conflicts.status !== "ready" || !name) return null;
  return (
    <div>
      <p>Two names:</p>
      {name.versions.map((version) => (
        <button
          type="button"
          key={version.device + version.time}
          onClick={() => conflicts.data?.resolve("name", version.value)}
        >
          {String(version.value)}
        </button>
      ))}
    </div>
  );
}

// #endregion conflicts

// #region suspense
import { Suspense } from "react";

function ProductCount() {
  // with suspense, status is always "ready"
  const count = useCount("products", undefined, { suspense: true });
  return <p>{count.data} products</p>;
}

export function Counted() {
  return (
    <Suspense fallback={<p>Loading…</p>}>
      <ProductCount />
    </Suspense>
  );
}
// #endregion suspense

export { NameConflict, ProductName, ProductRow };
