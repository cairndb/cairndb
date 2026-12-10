// The custom merge rules the merge vectors use, as a module a database's Worker imports.
export const rules = {
  "test.max": ({ versions }) => {
    let best;
    for (const { value } of versions) {
      if (typeof value !== "number" && typeof value !== "bigint") continue;
      if (best === undefined || value > best) best = value;
    }
    if (best === undefined) throw new Error("test.max needs numbers");
    return typeof best === "bigint" ? Number(best) : best;
  },
  "test.fail": () => {
    throw new Error("test.fail always fails");
  },
  "test.none": () => null,
};
